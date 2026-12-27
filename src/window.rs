//! The Win32 window: message handling, frameless chrome, dialogs and menus.
use crate::app::*;
use crate::gfx::Gfx;
use crate::geom::{View, R};
use crate::loader::{Early, Loader, WM_LOADED};
use crate::shell;
use std::cell::RefCell;
use std::path::PathBuf;
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::*;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

thread_local!(static APP: RefCell<Option<App>> = const { RefCell::new(None) });

/// Windows can call back into the window procedure while the state is in use
/// (for example during SetWindowPos). Those calls get None and take the default path.
fn with<T>(f: impl FnOnce(&mut App) -> T) -> Option<T> {
    APP.with(|a| a.try_borrow_mut().ok().and_then(|mut a| a.as_mut().map(f)))
}

/// Used by the installer's last page.
pub fn set_default() {
    let t = match shell::make_default() {
        Ok(false) => return,
        Ok(true) => "In the Settings window that opens, choose AuraLens for .jpg, .png and the other image types you want.\n\nWindows only lets you make this choice yourself. Later updates of AuraLens keep it.".into(),
        Err(e) => e,
    };
    unsafe { MessageBoxW(None, &HSTRING::from(t), w!("Make AuraLens the default viewer"), MB_ICONINFORMATION | MB_SETFOREGROUND) };
}
pub fn fatal(s: &str) {
    unsafe { MessageBoxW(None, &HSTRING::from(s), w!("AuraLens"), MB_ICONERROR) };
}

fn settings_file() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("APPDATA")?).join("AuraLens").join("settings.txt"))
}
fn load_settings() -> Vec<i32> {
    let t = settings_file().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
    let v: Vec<i32> = t.split_whitespace().filter_map(|x| x.parse().ok()).collect();
    if v.len() == 7 { v } else { vec![] }
}
fn save_settings(a: &App) {
    let mut p = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
    match a.fullscreen {
        Some(f) => p = f,
        None => unsafe {
            let _ = GetWindowPlacement(a.hwnd, &mut p);
        },
    }
    let r = p.rcNormalPosition;
    let max = p.showCmd == SW_SHOWMAXIMIZED.0 as u32 || p.flags.contains(WPF_RESTORETOMAXIMIZED);
    let t = format!("{} {} {} {} {} {} {}", r.left, r.top, r.right, r.bottom, max as i32, a.show_strip as i32, a.show_info as i32);
    if let Some(f) = settings_file() {
        let _ = std::fs::create_dir_all(f.parent().unwrap());
        let _ = std::fs::write(f, t);
    }
}

pub fn run(path: Option<PathBuf>, mut log: Log) -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        // decoding starts first and overlaps with window and GPU setup
        let (loader, rx, early) = Loader::new();
        let (dev_tx, dev_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || dev_tx.send(Gfx::device()));
        if let Some(p) = path.as_ref().and_then(|p| std::path::absolute(p).ok()) {
            if let Some(m) = std::fs::metadata(&p).ok().filter(|m| m.is_file()) {
                let k = crate::loader::Item::new(&p, &m).key;
                loader.want(vec![k.clone()], Some(k));
            }
        }
        dark_menus();
        let inst = GetModuleHandleW(None)?;
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            hInstance: inst.into(),
            hIcon: LoadIconW(Some(inst.into()), PCWSTR(1 as _)).unwrap_or_default(),
            hbrBackground: CreateSolidBrush(COLORREF(0x151313)),
            lpszClassName: w!("AuraLensWindow"),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_ACCEPTFILES,
            w!("AuraLensWindow"),
            w!("AuraLens"),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1280,
            820,
            None,
            None,
            Some(inst.into()),
            None,
        )?;
        let on = BOOL(1);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &on as *const _ as _, 4);
        let set = load_settings();
        if let [l, t, r, b, ..] = set[..] {
            let p = WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as u32,
                showCmd: SW_HIDE.0 as u32,
                rcNormalPosition: RECT { left: l, top: t, right: r, bottom: b },
                ..Default::default()
            };
            // Windows moves the window back on screen if that monitor is gone
            let _ = SetWindowPlacement(hwnd, &p);
        }
        // apply the frameless client area
        let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        log.line("window created");
        let _ = ShowWindow(hwnd, if set.get(4) == Some(&1) { SW_SHOWMAXIMIZED } else { SW_SHOWNORMAL });
        let _ = SetForegroundWindow(hwnd);
        let ui = GetDpiForWindow(hwnd) as f32 / 96.;
        let mut c = RECT::default();
        GetClientRect(hwnd, &mut c)?;
        let (strip, info) = if set.len() == 7 { (set[5] != 0, set[6] != 0) } else { (true, false) };
        let early_paint = |p: Option<&Early>| paint_early(hwnd, c.right, c.bottom, ui, strip, info, p);
        early_paint(None);
        log.line("window visible");
        // loading the graphics driver takes a while: show the picture with plain GDI meanwhile
        let mut shown = false;
        let dev = loop {
            if let Ok(d) = dev_rx.try_recv() {
                break d?;
            }
            if let Ok(e) = early.recv_timeout(std::time::Duration::from_millis(2)) {
                early_paint(Some(&e));
                if !std::mem::replace(&mut shown, true) {
                    log.line("picture visible");
                }
            } else {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        };
        loader.set_device(dev.0.clone());
        log.line("GPU device ready");
        let gfx = Gfx::new(hwnd, dev, (c.right as u32, c.bottom as u32), ui)?;
        loader.set_window(hwnd);
        let mut app = App::new(hwnd, gfx, loader, rx, log, ui);
        (app.show_strip, app.show_info) = (strip, info);
        if let Some(p) = path {
            app.open(&p);
        }
        app.messages();
        let _ = app.render();
        app.log.line("first frame drawn");
        APP.with(|a| *a.borrow_mut() = Some(app));
        with(|a| a.redraw());
        let mut m = MSG::default();
        while GetMessageW(&mut m, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&m);
            DispatchMessageW(&m);
        }
        Ok(())
    }
}

/// First look at the window, before the GPU is up. Matches the layout in app.rs.
fn paint_early(hwnd: HWND, w: i32, h: i32, ui: f32, strip: bool, info: bool, e: Option<&Early>) {
    let (top, bot, st) = App::chrome(ui);
    let below = h as f32 - bot - if strip { st } else { 0. };
    let right = w as f32 - if info { App::info_width(ui, w as f32) } else { 0. };
    let area = R::new(0., top, right, below);
    unsafe {
        let dc = GetDC(Some(hwnd));
        let fill = |r: R, c: u32| {
            let b = CreateSolidBrush(COLORREF((c & 0xff) << 16 | c & 0xff00 | c >> 16));
            FillRect(dc, &RECT { left: r.l as i32, top: r.t as i32, right: r.r as i32, bottom: r.b as i32 }, b);
            let _ = DeleteObject(b.into());
        };
        if let Some(e) = e {
            let k = View::fit_scale(area, e.w as f32, e.h as f32);
            let (dw, dh) = (e.w as f32 * k, e.h as f32 * k);
            let (cx, cy) = area.center();
            let bi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: e.px.w as i32,
                    biHeight: -(e.px.h as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    ..Default::default()
                },
                ..Default::default()
            };
            SetStretchBltMode(dc, HALFTONE);
            let (x, y) = ((cx - dw / 2.).round() as i32, (cy - dh / 2.).round() as i32);
            StretchDIBits(
                dc, x, y, dw.round() as i32, dh.round() as i32,
                0, 0, e.px.w as i32, e.px.h as i32,
                Some(e.px.data.as_ptr() as _), &bi, DIB_RGB_COLORS, SRCCOPY,
            );
        } else {
            fill(R::new(0., 0., w as f32, h as f32), BG);
            fill(R::new(0., 0., w as f32, top), BAR);
            fill(R::new(0., below, w as f32, h as f32), BAR);
        }
        let _ = GdiFlush();
        ReleaseDC(Some(hwnd), dc);
    }
}

/// Dark context menus have no public API; Explorer and most dark apps use these exports.
unsafe fn dark_menus() {
    if let Ok(h) = LoadLibraryExW(w!("uxtheme.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) {
        if let Some(f) = GetProcAddress(h, PCSTR(135 as _)) {
            let set: extern "system" fn(i32) -> i32 = std::mem::transmute(f);
            set(2);
        }
    }
}

fn post(hwnd: HWND, c: Cmd) {
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_COMMAND, WPARAM(c as usize + 1), LPARAM(0));
    }
}

fn exec(hwnd: HWND, c: Cmd) {
    let path = with(|a| a.path()).flatten();
    unsafe {
        match (c, path) {
            (Cmd::Close, _) => {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            (Cmd::Minimize, _) => {
                let _ = ShowWindow(hwnd, SW_MINIMIZE);
            }
            (Cmd::Maximize, _) => {
                if with(|a| a.fullscreen.is_some()) == Some(true) {
                    return fullscreen(hwnd);
                }
                let _ = ShowWindow(hwnd, if IsZoomed(hwnd).as_bool() { SW_RESTORE } else { SW_MAXIMIZE });
            }
            (Cmd::Fullscreen, _) => fullscreen(hwnd),
            (Cmd::Open, _) => {
                if let Some(p) = shell::open_dialog(hwnd) {
                    with(|a| a.open(&p));
                }
            }
            (Cmd::Delete, Some(p)) => {
                if shell::recycle(hwnd, &p) {
                    with(|a| a.removed(&p));
                } else if p.exists() {
                    with(|a| a.toast("The file was not deleted"));
                }
            }
            (Cmd::OpenWith, Some(p)) => shell::open_with(hwnd, &p),
            (Cmd::Folder, Some(p)) => shell::show_in_folder(&p),
            (Cmd::Defaults, _) => {
                let t = match shell::make_default() {
                    Ok(true) => "Pick AuraLens for each image type in the Settings window".into(),
                    Ok(false) => "AuraLens is already your default viewer".into(),
                    Err(e) => e,
                };
                with(|a| a.toast(t));
            }
            (Cmd::Menu, p) => menu(hwnd, p.is_some()),
            _ => drop(with(|a| a.run(c))),
        }
    }
}

fn menu(hwnd: HWND, has: bool) {
    let sections: [&[Cmd]; 5] = [
        &[Cmd::Open, Cmd::OpenWith, Cmd::Folder],
        &[Cmd::Copy, Cmd::CopyPath, Cmd::Rename, Cmd::Delete],
        &[Cmd::RotL, Cmd::RotR, Cmd::FlipH, Cmd::SaveRot, Cmd::Crop],
        &[Cmd::Fit, Cmd::Actual, Cmd::Slideshow, Cmd::Fullscreen, Cmd::Strip, Cmd::Info],
        &[Cmd::Defaults, Cmd::Help],
    ];
    unsafe {
        let Ok(m) = CreatePopupMenu() else { return };
        for (i, s) in sections.iter().enumerate() {
            if i > 0 {
                let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
            }
            for c in *s {
                let free = matches!(c, Cmd::Open | Cmd::Strip | Cmd::Info | Cmd::Fullscreen | Cmd::Defaults | Cmd::Help);
                let t = HSTRING::from(format!("{}\t{}", c.label(), c.keys()));
                let _ = AppendMenuW(m, if has || free { MF_STRING } else { MF_GRAYED }, *c as usize + 1, &t);
            }
        }
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        let r = TrackPopupMenu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON, p.x, p.y, None, hwnd, None);
        let _ = DestroyMenu(m);
        if let Some(c) = (r.0 as usize).checked_sub(1).and_then(|i| Cmd::ALL.get(i)) {
            post(hwnd, *c);
        }
    }
}

fn fullscreen(hwnd: HWND) {
    unsafe {
        let style = WINDOW_STYLE(GetWindowLongPtrW(hwnd, GWL_STYLE) as u32);
        match with(|a| a.fullscreen.take()).flatten() {
            Some(p) => {
                SetWindowLongPtrW(hwnd, GWL_STYLE, (style | WS_OVERLAPPEDWINDOW).0 as isize);
                let _ = SetWindowPlacement(hwnd, &p);
                let f = SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED;
                let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, f);
            }
            None => {
                let mut p = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
                let _ = GetWindowPlacement(hwnd, &mut p);
                let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
                let _ = GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut mi);
                with(|a| a.fullscreen = Some(p));
                SetWindowLongPtrW(hwnd, GWL_STYLE, (style & !WS_OVERLAPPEDWINDOW).0 as isize);
                let r = mi.rcMonitor;
                let f = SWP_NOOWNERZORDER | SWP_FRAMECHANGED;
                let _ = SetWindowPos(hwnd, Some(HWND_TOP), r.left, r.top, r.right - r.left, r.bottom - r.top, f);
            }
        }
        with(|a| {
            a.fullscreen_changed();
            a.redraw()
        });
    }
}

fn paint(hwnd: HWND) {
    unsafe {
        let _ = ValidateRect(Some(hwnd), None);
    }
    with(|a| match a.render() {
        Ok(true) => a.redraw(),
        Ok(false) => {}
        Err(_) => a.device_lost(),
    });
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let xy = || ((lp.0 as i16) as f32, ((lp.0 >> 16) as i16) as f32);
    let client = |x: i32, y: i32| {
        let mut p = POINT { x, y };
        unsafe {
            let _ = ScreenToClient(hwnd, &mut p);
        }
        (p.x as f32, p.y as f32)
    };
    let go = |c: Option<Option<Cmd>>| {
        if let Some(Some(c)) = c {
            exec(hwnd, c);
        }
        LRESULT(0)
    };
    unsafe {
        match msg {
            WM_PAINT => {
                paint(hwnd);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_SIZE => {
                if wp.0 as u32 == SIZE_MINIMIZED {
                    with(|a| a.trim(0)); // give the memory back while out of sight
                } else {
                    paint(hwnd);
                }
                LRESULT(0)
            }
            WM_LOADED => {
                let close = with(|a| {
                    a.messages();
                    a.closing && a.saving == 0
                });
                if close == Some(true) {
                    let _ = DestroyWindow(hwnd);
                }
                LRESULT(0)
            }
            WM_TIMER => {
                with(|a| a.tick(wp.0));
                LRESULT(0)
            }
            WM_COMMAND => go(Some((wp.0 & 0xffff).checked_sub(1).and_then(|i| Cmd::ALL.get(i)).copied())),
            WM_KEYDOWN => go(with(|a| a.key(VIRTUAL_KEY(wp.0 as u16)))),
            WM_CHAR => {
                with(|a| a.char(wp.0 as u16));
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                let (x, y) = xy();
                with(|a| a.mouse_move(x, y));
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                with(|a| a.mouse_leave());
                LRESULT(0)
            }
            WM_SETCURSOR if (lp.0 & 0xffff) as u32 == HTCLIENT => {
                with(|a| a.set_cursor());
                LRESULT(1)
            }
            WM_LBUTTONDOWN => go(with(|a| a.mouse_down(xy().0, xy().1))),
            WM_LBUTTONDBLCLK => go(with(|a| a.double_click(xy().0, xy().1))),
            WM_LBUTTONUP | WM_CAPTURECHANGED => {
                with(|a| a.mouse_up());
                LRESULT(0)
            }
            WM_RBUTTONUP => go(Some(Some(Cmd::Menu))),
            WM_XBUTTONDOWN => go(Some(Some(if wp.0 >> 16 == 1 { Cmd::Prev } else { Cmd::Next }))),
            WM_MOUSEWHEEL => {
                let (x, y) = xy();
                let (x, y) = client(x as i32, y as i32);
                with(|a| a.wheel((wp.0 >> 16) as i16 as f32 / 120., x, y));
                LRESULT(0)
            }
            WM_DROPFILES => {
                let h = HDROP(wp.0 as _);
                let mut b = vec![0u16; DragQueryFileW(h, 0, None) as usize + 1];
                let n = DragQueryFileW(h, 0, Some(&mut b)) as usize;
                DragFinish(h);
                with(|a| a.open(&PathBuf::from(String::from_utf16_lossy(&b[..n]))));
                LRESULT(0)
            }
            WM_DPICHANGED => {
                let r = *(lp.0 as *const RECT);
                with(|a| {
                    a.ui = (wp.0 & 0xffff) as f32 / 96.;
                    let _ = a.gfx.set_ui_scale(a.ui);
                    a.rebuild_panel();
                });
                let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
                LRESULT(0)
            }
            WM_GETMINMAXINFO => {
                (*(lp.0 as *mut MINMAXINFO)).ptMinTrackSize = POINT { x: 520, y: 360 };
                LRESULT(0)
            }
            // frameless: keep the invisible resize borders, drop the title bar
            WM_NCCALCSIZE if wp.0 != 0 && GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 & WS_CAPTION.0 == WS_CAPTION.0 => {
                let r = lp.0 as *mut RECT;
                let top = (*r).top;
                DefWindowProcW(hwnd, msg, wp, lp);
                (*r).top = top;
                if IsZoomed(hwnd).as_bool() {
                    let d = GetDpiForWindow(hwnd);
                    (*r).top += GetSystemMetricsForDpi(SM_CYSIZEFRAME, d) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, d);
                }
                LRESULT(0)
            }
            WM_NCHITTEST => {
                let def = DefWindowProcW(hwnd, msg, wp, lp);
                if def.0 != HTCLIENT as isize {
                    return def;
                }
                let (x, y) = xy();
                let (x, y) = client(x as i32, y as i32);
                let hit = with(|a| {
                    if a.hit_max(x, y) {
                        HTMAXBUTTON // lets Windows 11 show its snap layouts
                    } else if y < 5. * a.ui && a.fullscreen.is_none() && !IsZoomed(hwnd).as_bool() {
                        HTTOP
                    } else if a.hit_caption(x, y) {
                        HTCAPTION
                    } else {
                        HTCLIENT
                    }
                });
                LRESULT(hit.unwrap_or(HTCLIENT) as isize)
            }
            WM_NCMOUSEMOVE | WM_NCMOUSELEAVE => {
                with(|a| {
                    let hot = msg == WM_NCMOUSEMOVE && wp.0 as u32 == HTMAXBUTTON;
                    if hot != a.hot_max {
                        a.hot_max = hot;
                        a.redraw();
                    }
                });
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            WM_NCLBUTTONDOWN if wp.0 as u32 == HTMAXBUTTON => LRESULT(0),
            WM_NCLBUTTONUP if wp.0 as u32 == HTMAXBUTTON => go(Some(Some(Cmd::Maximize))),
            WM_CLOSE => {
                let wait = with(|a| {
                    save_settings(a);
                    a.closing = true;
                    a.saving > 0
                });
                match wait {
                    Some(true) => {
                        let _ = ShowWindow(hwnd, SW_HIDE); // finish writing the file first
                    }
                    _ => drop(DestroyWindow(hwnd)),
                }
                LRESULT(0)
            }
            // the installer or Windows itself is closing us, and won't wait for WM_CLOSE
            WM_ENDSESSION if wp.0 != 0 => {
                with(|a| save_settings(a));
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}
