//! Everything that talks to Explorer: listing order, recycle bin, clipboard, dialogs, registration.
use crate::decode::{self, es, Res};
use crate::geom::Orient;
use crate::loader::Item;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

/// Extensions offered to Windows, then camera RAW ones that are only browsed.
pub const TYPES: &[&str] = &[
    "jpg", "jpeg", "jpe", "jfif", "png", "apng", "gif", "webp", "bmp", "dib", "tif", "tiff", "avif", "heic", "heif", "hif",
    "ico", "jxr", "wdp", "dds",
];
const RAW: &[&str] = &["cr2", "cr3", "nef", "arw", "dng", "orf", "rw2", "raf", "pef", "srw"];

pub fn is_image(p: &Path) -> bool {
    let e = p.extension().unwrap_or_default().to_string_lossy().to_lowercase();
    TYPES.contains(&e.as_str()) || RAW.contains(&e.as_str())
}

pub fn list_dir(dir: &Path) -> Vec<Item> {
    let mut v: Vec<(HSTRING, Item)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| is_image(&e.path()))
        .filter_map(|e| {
            let m = e.metadata().ok().filter(|m| m.is_file())?;
            Some((HSTRING::from(e.file_name().as_os_str()), Item::new(&e.path(), &m)))
        })
        .collect();
    v.sort_by(|a, b| unsafe { StrCmpLogicalW(&a.0, &b.0).cmp(&0) });
    v.into_iter().map(|x| x.1).collect()
}

/// Order (and search filter) of an Explorer window showing `dir`, if there is one.
pub fn explorer_order(dir: &Path, items: Vec<Item>) -> Option<Vec<Item>> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let wins: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_ALL).ok()?;
        for i in 0..wins.Count().ok()? {
            let order = (|| -> Result<Vec<PathBuf>> {
                let sp: IServiceProvider = wins.Item(&VARIANT::from(i))?.cast()?;
                let br: IShellBrowser = sp.QueryService(&SID_STopLevelBrowser)?;
                let view: IFolderView = br.QueryActiveShellView()?.cast()?;
                let folder: IPersistFolder2 = view.GetFolder()?;
                let pidl = folder.GetCurFolder()?;
                let mut buf = [0u16; 1024];
                let ok = SHGetPathFromIDListEx(pidl, &mut buf, GPFIDL_FLAGS(0));
                CoTaskMemFree(Some(pidl as _));
                let path = PathBuf::from(String::from_utf16_lossy(&buf[..buf.iter().position(|c| *c == 0).unwrap_or(0)]));
                if !ok.as_bool() || !path.as_os_str().eq_ignore_ascii_case(dir.as_os_str()) {
                    return Err(Error::empty());
                }
                if view.ItemCount(SVGIO_ALLVIEW)? > 20_000 {
                    return Err(Error::empty());
                }
                let arr: IShellItemArray = view.Items(_SVGIO(SVGIO_ALLVIEW.0 | SVGIO_FLAG_VIEWORDER.0))?;
                (0..arr.GetCount()?)
                    .map(|i| {
                        let p = arr.GetItemAt(i)?.GetDisplayName(SIGDN_FILESYSPATH)?;
                        let s = p.to_string().unwrap_or_default();
                        CoTaskMemFree(Some(p.0 as _));
                        Ok(PathBuf::from(s))
                    })
                    .filter(|r: &Result<_>| r.is_ok())
                    .collect()
            })();
            if let Ok(o) = order {
                let mut by: HashMap<_, _> = items.into_iter().map(|i| (i.name().to_lowercase(), i)).collect();
                return Some(
                    o.iter().filter_map(|p| by.remove(&p.file_name()?.to_string_lossy().to_lowercase())).collect(),
                );
            }
        }
        None
    }
}

pub fn watch_dir(dir: &Path, stop: &AtomicBool, mut changed: impl FnMut()) {
    unsafe {
        let what = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE;
        let Ok(h) = FindFirstChangeNotificationW(&HSTRING::from(dir), false, what) else { return };
        while !stop.load(SeqCst) {
            if WaitForSingleObject(h, 500) == WAIT_OBJECT_0 {
                // let bursts settle, so a file being written is read once
                while FindNextChangeNotification(h).is_ok() && WaitForSingleObject(h, 250) == WAIT_OBJECT_0 {
                    if stop.load(SeqCst) {
                        break;
                    }
                }
                changed();
            }
        }
        let _ = FindCloseChangeNotification(h);
    }
}

/// Moves a file to the Recycle Bin. Windows asks first when it can only delete for good.
pub fn recycle(hwnd: HWND, p: &Path) -> bool {
    let from: Vec<u16> = p.to_string_lossy().encode_utf16().chain([0, 0]).collect();
    let mut op = SHFILEOPSTRUCTW {
        hwnd,
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_WANTNUKEWARNING | FOF_SILENT).0 as u16,
        ..Default::default()
    };
    unsafe { SHFileOperationW(&mut op) == 0 && !op.fAnyOperationsAborted.as_bool() }
}

/// Renames without ever replacing another file.
pub fn rename(from: &Path, to: &Path) -> Res<()> {
    unsafe { MoveFileW(&HSTRING::from(from), &HSTRING::from(to)).map_err(|e| e.message()) }
}

pub fn show_in_folder(p: &Path) {
    unsafe {
        let pidl = ILCreateFromPathW(&HSTRING::from(p));
        if !pidl.is_null() {
            let _ = SHOpenFolderAndSelectItems(pidl, None, 0);
            ILFree(Some(pidl));
        }
    }
}
pub fn open_with(hwnd: HWND, p: &Path) {
    let f = HSTRING::from(p);
    let i = OPENASINFO { pcszFile: PCWSTR(f.as_ptr()), pcszClass: PCWSTR::null(), oaifInFlags: OAIF_EXEC };
    unsafe {
        let _ = SHOpenWithDialog(Some(hwnd), &i);
    }
}
pub fn open_dialog(hwnd: HWND) -> Option<PathBuf> {
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    unsafe {
        let d: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let spec = TYPES.iter().chain(RAW).map(|e| format!("*.{e}")).collect::<Vec<_>>().join(";");
        let spec = HSTRING::from(spec);
        d.SetFileTypes(&[
            COMDLG_FILTERSPEC { pszName: w!("Images"), pszSpec: PCWSTR(spec.as_ptr()) },
            COMDLG_FILTERSPEC { pszName: w!("All files"), pszSpec: w!("*.*") },
        ])
        .ok()?;
        d.Show(Some(hwnd)).ok()?;
        let p = d.GetResult().ok()?.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        s.map(Into::into)
    }
}

fn put(format: u32, data: &[u8]) -> Result<()> {
    unsafe {
        let m = GlobalAlloc(GMEM_MOVEABLE, data.len())?;
        let p = GlobalLock(m) as *mut u8;
        if p.is_null() {
            return Err(Error::from_thread());
        }
        std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
        let _ = GlobalUnlock(m);
        SetClipboardData(format, Some(HANDLE(m.0)))?;
        Ok(())
    }
}
fn with_clipboard(hwnd: HWND, f: impl FnOnce() -> Result<()>) -> Res<()> {
    unsafe {
        OpenClipboard(Some(hwnd)).map_err(es)?;
        let r = EmptyClipboard().and_then(|_| f());
        let _ = CloseClipboard();
        r.map_err(es)
    }
}
pub fn copy_text(hwnd: HWND, s: &str) -> Res<()> {
    let b: Vec<u8> = s.encode_utf16().chain([0]).flat_map(|c| c.to_le_bytes()).collect();
    with_clipboard(hwnd, || put(13, &b)) // CF_UNICODETEXT
}
/// Copies as a file (for Explorer) and as a picture (for everything else).
pub fn copy_image(hwnd: HWND, path: &Path, orient: Orient) -> Res<()> {
    let d = decode::full(path)?;
    let p = crate::save::upright(&d.levels[0], orient);
    let mut dib = Vec::with_capacity(40 + p.data.len());
    for v in [40u32, p.w, p.h, 1 | 32 << 16, 0, p.data.len() as u32, 0, 0, 0, 0] {
        dib.extend(v.to_le_bytes());
    }
    for row in p.data.chunks_exact(p.w as usize * 4).rev() {
        for c in row.chunks_exact(4) {
            let k = 255 - c[3]; // transparent parts become white
            dib.extend([c[0] + k.min(255 - c[0]), c[1] + k.min(255 - c[1]), c[2] + k.min(255 - c[2]), 255]);
        }
    }
    let mut drop = vec![0u8; 20];
    drop[0] = 20;
    drop[16] = 1;
    drop.extend(path.to_string_lossy().encode_utf16().chain([0, 0]).flat_map(|c| c.to_le_bytes()));
    with_clipboard(hwnd, || {
        put(15, &drop)?; // CF_HDROP
        if d.format == "PNG" && orient == d.orient {
            let f = unsafe { RegisterClipboardFormatW(w!("PNG")) };
            put(f, &std::fs::read(path).unwrap_or_default())?;
        }
        put(8, &dib) // CF_DIB
    })
}

fn set_reg(key: &str, name: &str, val: &str) -> Res<()> {
    let v: Vec<u16> = val.encode_utf16().chain([0]).collect();
    let r = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(key),
            &HSTRING::from(name),
            REG_SZ.0,
            Some(v.as_ptr() as _),
            v.len() as u32 * 2,
        )
    };
    r.ok().map_err(es)
}
const PROGID: &str = "AuraLens.Image";

fn get_reg(key: &str, name: &str) -> Option<String> {
    let (key, name) = (HSTRING::from(key), HSTRING::from(name));
    let mut b = [0u16; 1024];
    let mut n = size_of_val(&b) as u32;
    unsafe { RegGetValueW(HKEY_CURRENT_USER, &key, &name, RRF_RT_REG_SZ, None, Some(b.as_mut_ptr() as _), Some(&mut n)).ok().ok()? };
    Some(String::from_utf16_lossy(&b[..(n as usize / 2).saturating_sub(1)]))
}

/// Lists AuraLens in "Open with" and Default apps for this user. `root` is "Software".
/// installer/AuraLens.wxs writes the same keys, so there is only ever one AuraLens and
/// an update keeps being the default viewer. Change both together.
pub fn register(root: &str, exe: &Path) -> Res<()> {
    let exe = exe.to_string_lossy();
    let open = format!("\"{exe}\" \"%1\"");
    let id = format!(r"{root}\Classes\{PROGID}");
    set_reg(&id, "", "Image")?;
    set_reg(&format!(r"{id}\Application"), "ApplicationName", "AuraLens")?;
    set_reg(&format!(r"{id}\DefaultIcon"), "", &format!("\"{exe}\",0"))?;
    set_reg(&format!(r"{id}\shell\open\command"), "", &open)?;
    // the entry Windows makes when someone browses to the exe in "Open with"
    let app = format!(r"{root}\Classes\Applications\AuraLens.exe");
    set_reg(&app, "FriendlyAppName", "AuraLens")?;
    set_reg(&format!(r"{app}\shell\open\command"), "", &open)?;
    let cap = format!(r"{root}\AuraLens\Capabilities");
    set_reg(&cap, "ApplicationName", "AuraLens")?;
    set_reg(&cap, "ApplicationDescription", "Fast image viewer")?;
    for t in TYPES.iter().chain(RAW) {
        set_reg(&format!(r"{cap}\FileAssociations"), &format!(".{t}"), PROGID)?;
        set_reg(&format!(r"{root}\Classes\.{t}\OpenWithProgids"), PROGID, "")?;
    }
    set_reg(&format!(r"{root}\RegisteredApplications"), "AuraLens", &cap)?;
    refresh();
    Ok(())
}
pub fn refresh() {
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
}
/// The copy to register: an installed AuraLens goes before a portable one.
fn preferred_exe() -> Res<PathBuf> {
    let installed = get_reg(r"Software\AuraLens", "InstallDir").map(|d| Path::new(&d).join("AuraLens.exe")).filter(|p| p.is_file());
    installed.map_or_else(|| std::env::current_exe().map_err(es), Ok)
}
/// Common types that open in something else right now.
fn not_default() -> Vec<&'static str> {
    let opens = |t: &str| unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let r: IApplicationAssociationRegistration =
            CoCreateInstance(&ApplicationAssociationRegistration, None, CLSCTX_INPROC_SERVER).ok()?;
        let p = r.QueryCurrentDefault(&HSTRING::from(format!(".{t}")), AT_FILEEXTENSION, AL_EFFECTIVE).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        s
    };
    let ours = |id: String| id.eq_ignore_ascii_case(PROGID) || id.eq_ignore_ascii_case(r"Applications\AuraLens.exe");
    ["jpg", "jpeg", "png", "webp", "gif", "bmp"].into_iter().filter(|t| !opens(t).is_some_and(ours)).collect()
}
/// Registers, then opens Windows' own page for the choice; apps can't make it themselves.
/// False when AuraLens is the default already, and nothing is left to choose.
pub fn make_default() -> Res<bool> {
    register("Software", &preferred_exe()?)?;
    let ask = !not_default().is_empty();
    if ask {
        open_default_apps();
    }
    Ok(ask)
}
fn open_default_apps() {
    unsafe {
        ShellExecuteW(
            None,
            None,
            w!("ms-settings:defaultapps?registeredAppUser=AuraLens"),
            None,
            None,
            SW_SHOWNORMAL,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn registers_below_a_scratch_key() {
        let root = r"Software\AuraLensTest";
        register(root, Path::new(r"C:\x y\AuraLens.exe")).unwrap();
        let mut b = [0u16; 128];
        let mut n = 256;
        let key = HSTRING::from(format!(r"{root}\Classes\AuraLens.Image\shell\open\command"));
        unsafe {
            RegGetValueW(HKEY_CURRENT_USER, &key, None, RRF_RT_REG_SZ, None, Some(b.as_mut_ptr() as _), Some(&mut n)).ok().unwrap();
            RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(root)).ok().unwrap();
        }
        assert_eq!(String::from_utf16_lossy(&b[..n as usize / 2 - 1]), "\"C:\\x y\\AuraLens.exe\" \"%1\"");
    }
    /// The installer has its own copy of the list of file types.
    #[test]
    fn installer_registers_the_same_types() {
        let w = include_str!("../installer/AuraLens.wxs");
        let list = w.split("define Types = \"").nth(1).unwrap().split('"').next().unwrap();
        assert_eq!(list.split(';').collect::<Vec<_>>(), TYPES.iter().chain(RAW).copied().collect::<Vec<_>>());
    }
    #[test]
    fn natural_order_and_safe_rename() {
        let d = std::env::temp_dir().join(format!("auralens-list-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        for n in ["img10.png", "img2.PNG", "notes.txt"] {
            std::fs::write(d.join(n), n).unwrap();
        }
        assert_eq!(list_dir(&d).iter().map(Item::name).collect::<Vec<_>>(), ["img2.PNG", "img10.png"]);
        assert!(rename(&d.join("img2.PNG"), &d.join("img10.png")).is_err());
        rename(&d.join("img2.PNG"), &d.join("IMG2.png")).unwrap();
        assert_eq!(std::fs::read_to_string(d.join("img10.png")).unwrap(), "img10.png");
        std::fs::remove_dir_all(d).unwrap();
    }
}
