//! Viewer state, input and drawing. Nothing in here opens dialogs or menus: those run
//! a nested message loop and live in window.rs.
use crate::decode::Pixels;
use crate::geom::{Orient, View, R};
use crate::gfx::*;
use crate::loader::*;
use crate::meta::Meta;
use crate::{save, shell};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap1;
use windows::Win32::Graphics::DirectWrite::IDWriteTextLayout;
use windows::Win32::Graphics::Gdi::InvalidateRect;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub const T_SLIDE: usize = 1;
pub const T_ANIM: usize = 2;
pub const T_IDLE: usize = 3;
const CACHE_BYTES: usize = 768 << 20;
const SLIDE_MS: u32 = 4000;
pub const BG: u32 = 0x131315;
pub const BAR: u32 = 0x1c1c20;
const FG: u32 = 0xe8e8ec;
const DIM: u32 = 0x9a9aa4;
const ACCENT: u32 = 0x8f7bff;

pub struct Log {
    pub start: Instant,
    pub file: Option<std::fs::File>,
}
impl Log {
    pub fn line(&mut self, s: &str) {
        if let Some(f) = &mut self.file {
            let _ = writeln!(f, "{:8.1} ms  {s}", self.start.elapsed().as_secs_f64() * 1000.);
        }
    }
}

macro_rules! commands {
    ($($id:ident $label:literal $keys:literal),* $(,)?) => {
        #[derive(Clone, Copy, PartialEq, Debug)]
        pub enum Cmd { $($id),* }
        impl Cmd {
            pub const ALL: &'static [Cmd] = &[$(Cmd::$id),*];
            pub fn label(self) -> &'static str { match self { $(Cmd::$id => $label),* } }
            pub fn keys(self) -> &'static str { match self { $(Cmd::$id => $keys),* } }
        }
    };
}
commands! {
    Prev "Previous" "\u{2190}", Next "Next" "\u{2192} / Space", First "First" "Home", Last "Last" "End",
    ZoomIn "Zoom in" "+", ZoomOut "Zoom out" "-", Fit "Fit to window" "0", Actual "Actual size" "1",
    RotL "Rotate left" "Shift+R", RotR "Rotate right" "R", FlipH "Flip" "H", SaveRot "Save rotation" "Ctrl+S",
    Crop "Crop" "C", Slideshow "Slideshow" "S / F5", Fullscreen "Full screen" "F / F11",
    Strip "Filmstrip" "T", Info "Info" "I", Copy "Copy" "Ctrl+C", CopyPath "Copy path" "Ctrl+Shift+C",
    Rename "Rename" "F2", Delete "Delete" "Del", Folder "Show in folder" "Ctrl+E", OpenWith "Open with..." "",
    Open "Open..." "Ctrl+O", Help "Keyboard shortcuts" "F1", Defaults "Set as default viewer..." "",
    Close "Close" "Esc", Menu "More" "", Minimize "Minimize" "", Maximize "Maximize" "",
    CropFree "Free" "", CropOrig "Original" "", CropSquare "1:1" "", Crop43 "4:3" "", Crop169 "16:9" "",
    CropSave "Save copy" "Enter", CropCancel "Cancel" "Esc",
}

struct Btn {
    r: R,
    cmd: Cmd,
    icon: char,
    on: bool,
    enabled: bool,
}

#[derive(Default)]
struct Slot {
    full: Option<Rc<Image>>,
    preview: Option<Rc<Image>>,
    err: Option<String>,
}

struct CropState {
    r: R, // upright image pixels
    aspect: Option<f32>,
    choice: Cmd,
}
struct Edit {
    text: Vec<char>,
    caret: usize,
    sel: usize,
    ext: String,
}
impl Edit {
    fn range(&self) -> (usize, usize) {
        (self.caret.min(self.sel), self.caret.max(self.sel))
    }
    fn insert(&mut self, s: &str) {
        let (a, b) = self.range();
        let c: Vec<char> = s.chars().filter(|c| !c.is_control() && !r#"<>:"/\|?*"#.contains(*c)).collect();
        self.caret = a + c.len();
        self.text.splice(a..b, c);
        self.sel = self.caret;
    }
}

#[derive(Clone, Copy)]
enum Drag {
    Pan(f32, f32),
    Scroll(f32, f32),
    Crop(u8, f32, f32, R),
}
const L: u8 = 1;
const T: u8 = 2;
const RT: u8 = 4;
const B: u8 = 8;
const MOVE: u8 = 16;

/// One entry of the info panel, laid out for the current width.
enum Row {
    Head(String, bool),
    Item { sec: usize, row: usize, label: Option<IDWriteTextLayout>, value: Option<IDWriteTextLayout> },
    Hist,
}
/// The info panel's content. Rebuilt when the image, width or folding changes.
#[derive(Default)]
struct Panel {
    meta: Option<(Key, Meta)>,
    asked: Option<Key>,
    rows: Vec<(f32, f32, Row)>, // top, height
    height: f32,
    built: Option<(Key, u32, bool)>,
    scroll: f32,
    folded: HashMap<String, bool>,
}

struct Layout {
    all: R,
    top: R,
    bottom: R,
    strip: R,
    info: R,
    area: R,
}

pub struct App {
    pub hwnd: HWND,
    pub gfx: Gfx,
    pub loader: Loader,
    rx: Receiver<Msg>,
    pub log: Log,
    pub ui: f32,
    dir: PathBuf,
    watch: Option<Watch>,
    files: Vec<Item>,
    idx: usize,
    step_dir: isize,
    cache: HashMap<Key, Slot>,
    thumbs: HashMap<Key, Option<ID2D1Bitmap1>>,
    thumb_range: (usize, usize),
    strip_pos: f32,
    view: View,
    view_for: Option<PathBuf>,
    area: R,
    over: Option<Orient>, // rotation chosen by the user, replacing the stored one
    over_saved: bool,
    anim: Option<(Anim, Key)>,
    anim_frame: Option<Level>,
    anim_next: Option<(Pixels, u32)>,
    anim_due: Instant,
    mouse: (f32, f32),
    mouse_in: bool,
    pub hot_max: bool,
    drag: Option<Drag>,
    crop: Option<CropState>,
    edit: Option<Edit>,
    help: bool,
    panel: Panel,
    bars: (bool, bool),
    pub show_info: bool,
    pub show_strip: bool,
    slideshow: bool,
    pub fullscreen: Option<WINDOWPLACEMENT>,
    last_move: Instant,
    cursor_hidden: bool,
    toast: Option<(String, Instant)>,
    last_frame: Instant,
    pub saving: usize,
    pub closing: bool,
    logged: (bool, bool),
}

pub fn size_text(n: u64) -> String {
    match n {
        0..=1023 => format!("{n} B"),
        1024..=1048575 => format!("{:.0} KB", n as f64 / 1024.),
        _ => format!("{:.1} MB", n as f64 / 1048576.),
    }
}
pub fn date_text(ms: u64) -> String {
    use windows::Win32::System::Time::*;
    let t = (ms + 11_644_473_600_000) * 10_000;
    let ft = FILETIME { dwLowDateTime: t as u32, dwHighDateTime: (t >> 32) as u32 };
    let (mut u, mut l) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    unsafe {
        let _ = FileTimeToSystemTime(&ft, &mut u);
        let _ = SystemTimeToTzSpecificLocalTime(None, &u, &mut l);
    }
    format!("{:04}-{:02}-{:02}  {:02}:{:02}", l.wYear, l.wMonth, l.wDay, l.wHour, l.wMinute)
}
fn down(k: VIRTUAL_KEY) -> bool {
    unsafe { GetKeyState(k.0 as i32) < 0 }
}

impl App {
    pub fn new(hwnd: HWND, gfx: Gfx, loader: Loader, rx: Receiver<Msg>, log: Log, ui: f32) -> Self {
        let now = Instant::now();
        Self {
            hwnd, gfx, loader, rx, log, ui,
            dir: PathBuf::new(),
            watch: None,
            files: vec![],
            idx: 0,
            step_dir: 1,
            cache: HashMap::new(),
            thumbs: HashMap::new(),
            thumb_range: (0, 0),
            strip_pos: 0.,
            view: View::default(),
            view_for: None,
            area: R::default(),
            over: None,
            over_saved: false,
            anim: None,
            anim_frame: None,
            anim_next: None,
            anim_due: now,
            mouse: (-1., -1.),
            mouse_in: false,
            hot_max: false,
            drag: None,
            crop: None,
            edit: None,
            help: false,
            panel: Panel::default(),
            bars: (false, false),
            show_info: false,
            show_strip: true,
            slideshow: false,
            fullscreen: None,
            last_move: now,
            cursor_hidden: false,
            toast: None,
            last_frame: now,
            saving: 0,
            closing: false,
            logged: (false, false),
        }
    }
    pub fn redraw(&self) {
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }
    fn timer(&self, id: usize, ms: u32) {
        unsafe { SetTimer(Some(self.hwnd), id, ms, None) };
    }
    fn stop_timer(&self, id: usize) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), id);
        }
    }
    pub fn toast(&mut self, s: impl Into<String>) {
        self.toast = Some((s.into(), Instant::now()));
        self.timer(T_IDLE, 200);
        self.redraw();
    }

    // ---- files -------------------------------------------------------------

    pub fn item(&self) -> Option<&Item> {
        self.files.get(self.idx)
    }
    pub fn path(&self) -> Option<PathBuf> {
        self.item().map(|i| i.key.path.to_path_buf())
    }
    pub fn title(&self) -> String {
        self.item().map_or("AuraLens".into(), |i| format!("{} - AuraLens", i.name()))
    }
    fn slot(&self) -> Option<&Slot> {
        self.cache.get(&self.item()?.key)
    }
    fn image(&self) -> Option<Rc<Image>> {
        let s = self.slot()?;
        s.full.clone().or_else(|| s.preview.clone())
    }
    fn orient(&self, im: &Image) -> Orient {
        self.over.unwrap_or(im.orient)
    }
    /// Upright size of the current image.
    fn dims(&self) -> Option<(f32, f32)> {
        let im = self.image()?;
        let (w, h) = self.orient(&im).size(im.w, im.h);
        Some((w as f32, h as f32))
    }

    pub fn open(&mut self, path: &Path) {
        let path = std::path::absolute(path).unwrap_or(path.into());
        let Ok(m) = std::fs::metadata(&path) else {
            self.toast(format!("Can't find {}", path.display()));
            return;
        };
        if m.is_dir() {
            self.files = shell::list_dir(&path);
            self.dir = path;
            if self.files.is_empty() {
                self.toast("No images in this folder");
            }
        } else {
            self.files = vec![Item::new(&path, &m)];
            self.dir = path.parent().unwrap_or(&path).into();
        }
        self.idx = 0;
        self.strip_pos = 0.;
        let l = self.loader.clone();
        self.watch = Some(l.watch(self.dir.clone()));
        self.changed();
        l.list(self.dir.clone(), true);
    }
    fn go(&mut self, i: usize) {
        if i < self.files.len() && i != self.idx {
            self.step_dir = if i > self.idx { 1 } else { -1 };
            self.idx = i;
            self.changed();
        }
    }
    /// The current image is a different one now.
    fn changed(&mut self) {
        self.thumb_range = (0, 0);
        self.over = None;
        self.over_saved = false;
        self.crop = None;
        self.edit = None;
        self.drag = None;
        self.stop_anim();
        self.want();
        self.view_for = None;
        if self.slideshow {
            self.timer(T_SLIDE, SLIDE_MS);
        }
        let t = windows::core::HSTRING::from(self.title());
        unsafe {
            let _ = SetWindowTextW(self.hwnd, &t);
        }
        self.start_anim();
        self.redraw();
    }
    fn want(&mut self) {
        let mut full = vec![];
        for d in [0, self.step_dir, -self.step_dir, 2 * self.step_dir] {
            if let Some(i) = self.idx.checked_add_signed(d).and_then(|i| self.files.get(i)) {
                if self.cache.get(&i.key).is_none_or(|s| s.full.is_none() && s.err.is_none()) && !full.contains(&i.key) {
                    full.push(i.key.clone());
                }
            }
        }
        let cur = self.item().map(|i| i.key.clone());
        let preview = cur.filter(|k| full.first() == Some(k) && self.cache.get(k).is_none_or(|s| s.preview.is_none()));
        self.loader.want(full, preview);
    }
    pub fn trim(&mut self, budget: usize) {
        let pos: HashMap<&Key, usize> = self.files.iter().enumerate().map(|(i, f)| (&f.key, i)).collect();
        let size = |s: &Slot| s.full.iter().chain(&s.preview).map(|i| i.bytes).sum::<usize>();
        let mut v: Vec<(usize, Key, usize)> = self
            .cache
            .iter()
            .map(|(k, s)| (pos.get(k).map_or(usize::MAX, |i| i.abs_diff(self.idx)), k.clone(), size(s)))
            .collect();
        v.sort_by_key(|x| x.0);
        let mut sum = 0;
        for (dist, k, n) in v {
            sum += n;
            if dist > 0 && (sum > budget || dist == usize::MAX) {
                self.cache.remove(&k);
            }
        }
    }

    pub fn messages(&mut self) {
        while let Ok(m) = self.rx.try_recv() {
            let cur = self.item().map(|i| i.key.clone());
            match m {
                Msg::Full(k, gen, r) if gen == self.gfx.dev.gen => {
                    let is_cur = cur.as_ref() == Some(&k);
                    if is_cur && !self.logged.1 {
                        self.logged.1 = true;
                        self.log.line("full image ready");
                    }
                    let s = self.cache.entry(k).or_default();
                    match r {
                        Ok(i) => {
                            s.full = Some(Rc::new(i));
                            s.preview = None;
                        }
                        Err(e) => s.err = Some(e),
                    }
                    if is_cur {
                        if std::mem::take(&mut self.over_saved) {
                            self.over = None;
                        }
                        self.start_anim();
                        self.redraw();
                    }
                    self.trim(CACHE_BYTES);
                }
                Msg::Preview(k, gen, i) if gen == self.gfx.dev.gen => {
                    let s = self.cache.entry(k.clone()).or_default();
                    if s.full.is_none() {
                        s.preview = Some(Rc::new(i));
                        if cur == Some(k) {
                            if !self.logged.0 {
                                self.logged.0 = true;
                                self.log.line("preview ready");
                            }
                            self.redraw();
                        }
                    }
                }
                Msg::Full(..) | Msg::Preview(..) => {}
                Msg::Thumb(k, p) => {
                    let b = p.and_then(|p| self.gfx.bitmap(&p));
                    self.thumbs.insert(k, b);
                    self.redraw();
                }
                Msg::Meta(k, m) => {
                    if cur.as_ref() == Some(&k) {
                        if self.panel.meta.as_ref().is_none_or(|p| p.0.path != k.path) {
                            self.panel.scroll = 0.;
                        }
                        self.panel.meta = Some((k, m));
                        self.panel.built = None;
                        self.redraw();
                    }
                }
                Msg::Listing(d, items) if d == self.dir => self.listed(items),
                Msg::FolderChanged(d) if d == self.dir => self.loader.list(d, false),
                Msg::Listing(..) | Msg::FolderChanged(..) => {}
                Msg::Saved(r, what) => {
                    self.saving -= 1;
                    match r {
                        Ok(p) => {
                            let name = p.file_name().unwrap_or_default().to_string_lossy().to_string();
                            self.toast(format!("{what} {name}"));
                            self.loader.list(self.dir.clone(), false);
                        }
                        Err(e) => {
                            self.over_saved = false;
                            self.toast(e);
                        }
                    }
                }
            }
        }
    }
    fn listed(&mut self, mut items: Vec<Item>) {
        let Some(old) = self.item().cloned() else {
            self.files = items;
            self.idx = 0;
            return self.changed();
        };
        let found = items.iter().position(|i| i.key.path == old.key.path);
        let at = match (found, std::fs::metadata(&old.key.path)) {
            (Some(i), _) => i,
            (None, Ok(m)) => {
                // hidden by a search filter, or an unusual extension
                let i = self.idx.min(items.len());
                items.insert(i, Item::new(&old.key.path, &m));
                i
            }
            (None, Err(_)) => {
                self.files = items;
                self.idx = self.idx.min(self.files.len().saturating_sub(1));
                return self.changed();
            }
        };
        if self.files == items {
            return;
        }
        self.files = items;
        self.thumb_range = (0, 0); // ask again: files may be new or rewritten
        self.idx = at;
        self.strip_pos = at as f32;
        let key = self.files[at].key.clone();
        if key != old.key {
            // rewritten on disk: keep showing the old pixels until the new ones arrive
            if let Some(s) = self.cache.remove(&old.key) {
                let e = self.cache.entry(key).or_default();
                if e.full.is_none() {
                    e.preview = s.full.or(s.preview);
                }
            }
            self.stop_anim();
        }
        self.trim(CACHE_BYTES);
        self.want();
        self.redraw();
    }

    // ---- animation ---------------------------------------------------------

    fn stop_anim(&mut self) {
        self.anim = None;
        self.anim_frame = None;
        self.anim_next = None;
        self.stop_timer(T_ANIM);
    }
    fn start_anim(&mut self) {
        let Some(k) = self.item().map(|i| i.key.clone()) else { return };
        if self.anim.as_ref().is_some_and(|a| a.1 == k) || !self.slot().and_then(|s| s.full.as_ref()).is_some_and(|i| i.animated) {
            return;
        }
        self.anim = Some((Anim::start(k.path.clone()), k));
        self.anim_due = Instant::now();
        self.timer(T_ANIM, 10);
    }
    fn anim_tick(&mut self) {
        let now = Instant::now();
        if self.anim_next.is_none() {
            self.anim_next = self.anim.as_ref().and_then(|a| a.0.next());
        }
        if now >= self.anim_due {
            if let Some((p, ms)) = self.anim_next.take() {
                self.anim_frame = self.gfx.dev.level(&p).ok();
                self.anim_due = (self.anim_due + Duration::from_millis(ms as u64)).max(now - Duration::from_millis(50));
                self.redraw();
            }
        }
        let wait = self.anim_due.saturating_duration_since(Instant::now()).as_millis() as u32;
        self.timer(T_ANIM, wait.clamp(10, 5000));
    }

    // ---- layout ------------------------------------------------------------

    fn client(&self) -> (u32, u32) {
        let mut r = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut r);
        }
        (r.right as u32, r.bottom as u32)
    }
    /// Whether the top and bottom bars show. In full screen each one only does while
    /// the mouse is at its edge.
    fn bars(&self) -> (bool, bool) {
        if self.fullscreen.is_none() || self.crop.is_some() {
            return (true, true);
        }
        (self.bars.0 || self.edit.is_some(), self.bars.1)
    }
    pub fn rebuild_panel(&mut self) {
        self.panel.built = None;
    }
    pub fn fullscreen_changed(&mut self) {
        self.last_move = Instant::now();
        self.update_bars();
        self.timer(T_IDLE, 200);
    }
    fn update_bars(&mut self) {
        let (l, y) = (self.layout(), self.mouse.1);
        let inside = self.mouse_in && self.drag.is_none();
        // once open, the bottom bar includes the filmstrip above it
        let from = if self.bars.1 { l.strip.t } else { l.bottom.t };
        self.bars = (inside && y < l.top.b, inside && y >= from);
    }
    pub fn info_width(ui: f32, w: f32) -> f32 {
        (350. * ui).min(w * 0.6)
    }
    pub fn chrome(ui: f32) -> (f32, f32, f32) {
        (40. * ui, 48. * ui, 76. * ui)
    }
    fn layout(&self) -> Layout {
        let (w, h) = self.client();
        let (w, h, s) = (w as f32, h as f32, self.ui);
        let (top, bot, strip) = Self::chrome(s);
        let strip = if self.show_strip && self.files.len() > 1 && self.crop.is_none() { strip } else { 0. };
        let info = if self.show_info && self.crop.is_none() { Self::info_width(s, w) } else { 0. };
        let full = self.fullscreen.is_some() && self.crop.is_none();
        let area = if full { R::new(0., 0., w - info, h) } else { R::new(0., top, w - info, h - bot - strip) };
        Layout {
            all: R::new(0., 0., w, h),
            top: R::new(0., 0., w, top),
            bottom: R::new(0., h - bot, w, h),
            strip: R::new(0., h - bot - strip, w - info, h - bot),
            info: if full { R::new(w - info, 0., w, h) } else { R::new(w - info, top, w, h - bot) },
            area: R::new(area.l, area.t, area.r.max(area.l + 1.), area.b.max(area.t + 1.)),
        }
    }
    fn buttons(&self, l: &Layout) -> Vec<Btn> {
        let s = self.ui;
        let mut v = vec![];
        let (top, bottom) = self.bars();
        let has = !self.files.is_empty();
        let mut x = l.top.r;
        let max = if unsafe { IsZoomed(self.hwnd).as_bool() } { '\u{E923}' } else { '\u{E922}' };
        for (cmd, icon) in [(Cmd::Close, '\u{E8BB}'), (Cmd::Maximize, max), (Cmd::Minimize, '\u{E921}')] {
            if !top {
                break;
            }
            v.push(Btn { r: R::new(x - 46. * s, 0., x, l.top.b), cmd, icon, on: false, enabled: true });
            x -= 46. * s;
        }
        if !bottom {
            return v;
        }
        let bw = 40. * s;
        let row = |x: f32| R::new(x, l.bottom.t + 6. * s, x + bw, l.bottom.b - 6. * s);
        if let Some(c) = &self.crop {
            let items = [Cmd::CropFree, Cmd::CropOrig, Cmd::CropSquare, Cmd::Crop43, Cmd::Crop169, Cmd::CropCancel, Cmd::CropSave];
            let w = 78. * s;
            let mut x = l.bottom.center().0 - (items.len() as f32 * w + 24. * s) / 2.;
            for cmd in items {
                if cmd == Cmd::CropCancel {
                    x += 24. * s;
                }
                let on = c.choice == cmd || cmd == Cmd::CropSave;
                v.push(Btn { r: R { r: x + w - 4. * s, ..row(x) }, cmd, icon: '\0', on, enabled: true });
                x += w;
            }
            return v;
        }
        let rot = self.over.is_some() && !self.over_saved;
        let groups: [&[(Cmd, char, bool, bool)]; 5] = [
            &[(Cmd::Prev, '\u{E76B}', false, self.idx > 0), (Cmd::Next, '\u{E76C}', false, self.idx + 1 < self.files.len())],
            &[
                (Cmd::ZoomOut, '\u{E71F}', false, has),
                (Cmd::ZoomIn, '\u{E8A3}', false, has),
                (Cmd::Fit, '\u{E9A6}', self.view.fit && has, has),
                (Cmd::Actual, '1', has && !self.view.fit && self.view.target == 1., has),
            ],
            &[
                (Cmd::RotL, '\u{E7AD}', false, has),
                (Cmd::RotR, '\u{E7AD}', false, has),
                (Cmd::Crop, '\u{E7A8}', false, has),
                (Cmd::SaveRot, '\u{E74E}', rot, rot),
            ],
            &[(Cmd::Copy, '\u{E8C8}', false, has), (Cmd::Delete, '\u{E74D}', false, has)],
            &[
                (Cmd::Slideshow, if self.slideshow { '\u{E769}' } else { '\u{E768}' }, self.slideshow, self.files.len() > 1),
                (Cmd::Strip, '\u{E8B9}', self.show_strip, true),
                (Cmd::Info, '\u{E946}', self.show_info, true),
                (Cmd::Fullscreen, if self.fullscreen.is_some() { '\u{E73F}' } else { '\u{E740}' }, false, true),
                (Cmd::Menu, '\u{E712}', false, true),
            ],
        ];
        let gap = 14. * s;
        let n: usize = groups.iter().map(|g| g.len()).sum();
        let mut x = (l.bottom.center().0 - (n as f32 * bw + 4. * gap) / 2.).max(4. * s);
        for g in groups {
            for &(cmd, icon, on, enabled) in g {
                v.push(Btn { r: row(x), cmd, icon, on, enabled });
                x += bw;
            }
            x += gap;
        }
        v
    }
    pub fn hit_max(&self, x: f32, y: f32) -> bool {
        self.fullscreen.is_none() && self.buttons(&self.layout()).iter().any(|b| b.cmd == Cmd::Maximize && b.r.has(x, y))
    }
    pub fn hit_caption(&self, x: f32, y: f32) -> bool {
        let l = self.layout();
        self.fullscreen.is_none() && l.top.has(x, y) && !self.buttons(&l).iter().any(|b| b.r.has(x, y))
    }
    fn strip_hit(&self, x: f32, y: f32) -> Option<usize> {
        let l = self.layout();
        if !self.bars().1 || !l.strip.has(x, y) {
            return None;
        }
        let i = ((x - l.strip.center().0) / (68. * self.ui) + self.strip_pos).round();
        (i >= 0. && (i as usize) < self.files.len()).then_some(i as usize)
    }

    // ---- input -------------------------------------------------------------

    pub fn mouse_move(&mut self, x: f32, y: f32) {
        if (x, y) == self.mouse {
            return;
        }
        self.mouse = (x, y);
        self.last_move = Instant::now();
        self.hot_max = false;
        if !self.mouse_in {
            self.mouse_in = true;
            let mut t = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: self.hwnd,
                dwHoverTime: 0,
            };
            unsafe {
                let _ = TrackMouseEvent(&mut t);
            }
        }
        if self.fullscreen.is_some() {
            self.timer(T_IDLE, 200);
        }
        self.update_bars();
        self.cursor_hidden = false;
        self.set_cursor();
        match self.drag {
            Some(Drag::Pan(px, py)) => {
                if let Some((w, h)) = self.dims() {
                    self.view.ox += x - px;
                    self.view.oy += y - py;
                    self.view.clamp(self.area, w, h);
                }
                self.drag = Some(Drag::Pan(x, y));
            }
            Some(Drag::Scroll(sy, s0)) => {
                let v = self.panel_view(&self.layout());
                self.scroll_to(s0 + (y - sy) * self.panel.height / v.h().max(1.));
            }
            Some(Drag::Crop(m, sx, sy, r0)) => self.crop_drag(m, x - sx, y - sy, r0),
            None => {}
        }
        self.redraw();
    }
    pub fn mouse_leave(&mut self) {
        self.mouse_in = false;
        self.mouse = (-1., -1.);
        self.update_bars();
        self.redraw();
    }
    pub fn set_cursor(&self) {
        let (x, y) = self.mouse;
        let id = if self.cursor_hidden {
            None
        } else if let (Some(_), Some(m)) = (&self.crop, self.crop_hit(x, y)) {
            Some(match m {
                MOVE => IDC_SIZEALL,
                m if m == L | T || m == RT | B => IDC_SIZENWSE,
                m if m == RT | T || m == L | B => IDC_SIZENESW,
                L | RT => IDC_SIZEWE,
                _ => IDC_SIZENS,
            })
        } else if matches!(self.drag, Some(Drag::Pan(..))) {
            Some(IDC_SIZEALL)
        } else {
            Some(IDC_ARROW)
        };
        unsafe { SetCursor(id.and_then(|i| LoadCursorW(None, i).ok())) };
    }
    pub fn mouse_down(&mut self, x: f32, y: f32) -> Option<Cmd> {
        self.mouse = (x, y);
        if self.help {
            self.help = false;
            self.redraw();
            return None;
        }
        let l = self.layout();
        if let Some(b) = self.buttons(&l).into_iter().find(|b| b.r.has(x, y)) {
            return b.enabled.then_some(b.cmd);
        }
        if self.edit.take().is_some() {
            self.redraw();
            return None;
        }
        if let Some(i) = self.strip_hit(x, y) {
            self.go(i);
            return None;
        }
        if l.info.has(x, y) {
            self.panel_click(&l, x, y);
            return None;
        }
        if self.crop.is_some() {
            if let (Some(m), Some(c)) = (self.crop_hit(x, y), &self.crop) {
                self.drag = Some(Drag::Crop(m, x, y, c.r));
                unsafe { SetCapture(self.hwnd) };
            }
        } else if self.area.has(x, y) {
            if down(VK_MENU) {
                if let Some((_, _, c)) = self.picked() {
                    let hex = format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2]);
                    let r = shell::copy_text(self.hwnd, &hex);
                    self.toast(r.map_or_else(|e| e, |_| format!("Copied {hex}")));
                }
                return None;
            }
            self.drag = Some(Drag::Pan(x, y));
            unsafe { SetCapture(self.hwnd) };
        }
        None
    }
    pub fn mouse_up(&mut self) {
        if self.drag.take().is_some() {
            unsafe {
                let _ = ReleaseCapture();
            }
            self.set_cursor();
            self.redraw();
        }
    }
    pub fn double_click(&mut self, x: f32, y: f32) -> Option<Cmd> {
        let l = self.layout();
        if self.buttons(&l).iter().any(|b| b.r.has(x, y)) || self.strip_hit(x, y).is_some() || self.crop.is_some() {
            return self.mouse_down(x, y);
        }
        if !self.area.has(x, y) {
            return self.mouse_down(x, y);
        }
        Some(Cmd::Fullscreen)
    }
    pub fn wheel(&mut self, delta: f32, x: f32, y: f32) {
        let l = self.layout();
        if l.info.has(x, y) && !(self.bars().1 && l.bottom.has(x, y)) {
            self.scroll_to(self.panel.scroll - delta * 90. * self.ui);
        } else if self.bars().1 && (l.strip.has(x, y) || l.bottom.has(x, y)) {
            self.go(self.idx.saturating_add_signed(if delta > 0. { -1 } else { 1 }));
        } else if self.crop.is_none() {
            self.zoom(1.25f32.powf(delta), x, y);
        }
    }
    fn zoom(&mut self, f: f32, x: f32, y: f32) {
        if let Some((w, h)) = self.dims() {
            self.view.zoom_by(f, x, y, self.area, w, h);
            self.redraw();
        }
    }
    pub fn char(&mut self, c: u16) {
        if let (Some(e), Some(c)) = (&mut self.edit, char::from_u32(c as u32)) {
            if !c.is_control() {
                e.insert(&c.to_string());
                self.redraw();
            }
        }
    }
    pub fn key(&mut self, k: VIRTUAL_KEY) -> Option<Cmd> {
        let (ctrl, shift) = (down(VK_CONTROL), down(VK_SHIFT));
        if self.edit.is_some() {
            self.edit_key(k, ctrl, shift);
            return None;
        }
        if self.help {
            self.help = false;
            self.redraw();
            return None;
        }
        if self.crop.is_some() {
            return match k {
                VK_RETURN => Some(Cmd::CropSave),
                VK_ESCAPE | VK_C => Some(Cmd::CropCancel),
                _ => None,
            };
        }
        Some(match (k, ctrl) {
            (VK_ESCAPE, _) if self.slideshow => Cmd::Slideshow,
            (VK_ESCAPE, _) if self.fullscreen.is_some() => Cmd::Fullscreen,
            (VK_ESCAPE, _) | (VK_W, true) => Cmd::Close,
            (VK_LEFT | VK_UP | VK_PRIOR | VK_BACK, _) => Cmd::Prev,
            (VK_RIGHT | VK_DOWN | VK_NEXT | VK_SPACE, _) => Cmd::Next,
            (VK_HOME, _) => Cmd::First,
            (VK_END, _) => Cmd::Last,
            (VK_OEM_PLUS | VK_ADD, _) => Cmd::ZoomIn,
            (VK_OEM_MINUS | VK_SUBTRACT, _) => Cmd::ZoomOut,
            (VK_0 | VK_NUMPAD0, _) => Cmd::Fit,
            (VK_1 | VK_NUMPAD1, _) => Cmd::Actual,
            (VK_R, false) => if shift { Cmd::RotL } else { Cmd::RotR },
            (VK_H, false) => Cmd::FlipH,
            (VK_S, true) => Cmd::SaveRot,
            (VK_S, false) | (VK_F5, _) => Cmd::Slideshow,
            (VK_C, true) => if shift { Cmd::CopyPath } else { Cmd::Copy },
            (VK_C, false) => Cmd::Crop,
            (VK_F | VK_F11 | VK_RETURN, _) => Cmd::Fullscreen,
            (VK_T, false) => Cmd::Strip,
            (VK_I, false) => Cmd::Info,
            (VK_F2, _) => Cmd::Rename,
            (VK_DELETE, _) => Cmd::Delete,
            (VK_E, true) => Cmd::Folder,
            (VK_O, true) => Cmd::Open,
            (VK_F1, _) => Cmd::Help,
            (VK_APPS, _) => Cmd::Menu,
            _ => return None,
        })
    }
    fn edit_key(&mut self, k: VIRTUAL_KEY, ctrl: bool, shift: bool) {
        let Some(e) = &mut self.edit else { return };
        let (a, b) = e.range();
        let n = e.text.len();
        let mut to = None;
        match k {
            VK_ESCAPE => self.edit = None,
            VK_RETURN => self.finish_rename(),
            VK_LEFT => to = Some(if a != b && !shift { a } else { e.caret.saturating_sub(1) }),
            VK_RIGHT => to = Some(if a != b && !shift { b } else { (e.caret + 1).min(n) }),
            VK_HOME => to = Some(0),
            VK_END => to = Some(n),
            VK_BACK | VK_DELETE => {
                if a == b {
                    e.sel = if k == VK_BACK { a.saturating_sub(1) } else { (a + 1).min(n) };
                }
                e.insert("");
            }
            VK_A if ctrl => (e.sel, e.caret) = (0, n),
            VK_V if ctrl => {
                if let Some(t) = clipboard_text(self.hwnd) {
                    e.insert(&t);
                }
            }
            VK_C | VK_X if ctrl => {
                let t: String = e.text[a..b].iter().collect();
                if !t.is_empty() && shell::copy_text(self.hwnd, &t).is_ok() && k == VK_X {
                    e.insert("");
                }
            }
            _ => {}
        }
        if let (Some(c), Some(e)) = (to, &mut self.edit) {
            e.caret = c;
            if !shift {
                e.sel = c;
            }
        }
        self.redraw();
    }
    fn finish_rename(&mut self) {
        let (Some(e), Some(p)) = (self.edit.take(), self.path()) else { return };
        let stem: String = e.text.iter().collect();
        let stem = stem.trim();
        if stem.is_empty() {
            return;
        }
        let to = p.with_file_name(format!("{stem}{}", e.ext));
        if to == p {
            return;
        }
        match shell::rename(&p, &to) {
            Ok(()) => {
                let old = self.files[self.idx].key.clone();
                self.files[self.idx].key.path = to.as_path().into();
                let new = self.files[self.idx].key.clone();
                if let Some(s) = self.cache.remove(&old) {
                    self.cache.insert(new.clone(), s);
                }
                if let Some(t) = self.thumbs.remove(&old) {
                    self.thumbs.insert(new, t);
                }
                self.view_for = Some(to);
                self.want();
                let t = windows::core::HSTRING::from(self.title());
                unsafe {
                    let _ = SetWindowTextW(self.hwnd, &t);
                }
                self.toast("Renamed");
            }
            Err(m) => self.toast(m),
        }
    }

    pub fn removed(&mut self, p: &Path) {
        if let Some(i) = self.files.iter().position(|f| &*f.key.path == p) {
            let f = self.files.remove(i);
            self.cache.remove(&f.key);
            if i < self.idx || self.idx >= self.files.len() {
                self.idx = self.idx.saturating_sub(1);
            }
            self.changed();
            self.toast(format!("Moved {} to the Recycle Bin", f.name()));
        }
    }

    /// Runs a command that needs no dialog.
    pub fn run(&mut self, c: Cmd) {
        let (cx, cy) = self.area.center();
        match c {
            Cmd::Prev => self.go(self.idx.wrapping_sub(1)),
            Cmd::Next => self.go(self.idx + 1),
            Cmd::First => self.go(0),
            Cmd::Last => self.go(self.files.len().wrapping_sub(1)),
            Cmd::ZoomIn => self.zoom(1.5, cx, cy),
            Cmd::ZoomOut => self.zoom(1. / 1.5, cx, cy),
            Cmd::Fit => {
                if let Some((w, h)) = self.dims() {
                    self.view.set_fit(self.area, w, h, true);
                }
            }
            Cmd::Actual => {
                self.view.fit = false;
                self.view.zoom_to(1., cx, cy);
            }
            Cmd::RotL => self.turn(|o| o.rotated(3)),
            Cmd::RotR => self.turn(|o| o.rotated(1)),
            Cmd::FlipH => self.turn(Orient::mirrored),
            Cmd::SaveRot => {
                if let (Some(p), Some(o), false) = (self.path(), self.over, self.over_saved) {
                    self.over_saved = true;
                    self.saving += 1;
                    self.loader.save("Saved", move || save::save_rotation(&p, o));
                }
            }
            Cmd::Crop => {
                if self.slot().is_some_and(|s| s.full.is_some()) {
                    let (w, h) = self.dims().unwrap();
                    self.stop_slideshow();
                    self.crop = Some(CropState { r: R::new(0., 0., w, h), aspect: None, choice: Cmd::CropFree });
                    self.area = self.layout().area;
                    self.view.set_fit(self.area, w, h, true);
                }
            }
            Cmd::CropFree | Cmd::CropOrig | Cmd::CropSquare | Cmd::Crop43 | Cmd::Crop169 => {
                if let (Some((w, h)), Some(c0)) = (self.dims(), &mut self.crop) {
                    let turn = |a: f32| if h > w { 1. / a } else { a };
                    c0.choice = c;
                    c0.aspect = match c {
                        Cmd::CropOrig => Some(w / h),
                        Cmd::CropSquare => Some(1.),
                        Cmd::Crop43 => Some(turn(4. / 3.)),
                        Cmd::Crop169 => Some(turn(16. / 9.)),
                        _ => None,
                    };
                    if let Some(a) = c0.aspect {
                        let (cw, ch) = (w.min(h * a), h.min(w / a));
                        c0.r = R::new((w - cw) / 2., (h - ch) / 2., (w + cw) / 2., (h + ch) / 2.);
                    }
                }
            }
            Cmd::CropCancel => {
                self.crop = None;
                self.refit();
            }
            Cmd::CropSave => self.crop_save(),
            Cmd::Slideshow => {
                if self.slideshow {
                    self.stop_slideshow();
                } else if self.files.len() > 1 {
                    self.slideshow = true;
                    self.timer(T_SLIDE, SLIDE_MS);
                    self.toast("Slideshow started");
                }
            }
            Cmd::Strip => self.show_strip = !self.show_strip,
            Cmd::Info => self.show_info = !self.show_info,
            Cmd::Copy => {
                if let (Some(p), Some(im)) = (self.path(), self.image()) {
                    let r = shell::copy_image(self.hwnd, &p, self.orient(&im));
                    self.toast(r.map_or_else(|e| e, |_| "Copied".into()));
                }
            }
            Cmd::CopyPath => {
                if let Some(p) = self.path() {
                    let r = shell::copy_text(self.hwnd, &p.to_string_lossy());
                    self.toast(r.map_or_else(|e| e, |_| "Path copied".into()));
                }
            }
            Cmd::Rename => {
                if let Some(p) = self.path() {
                    let text: Vec<char> = p.file_stem().unwrap_or_default().to_string_lossy().chars().collect();
                    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
                    self.edit = Some(Edit { caret: text.len(), sel: 0, text, ext });
                }
            }
            Cmd::Help => self.help = !self.help,
            _ => {}
        }
        self.redraw();
    }
    fn stop_slideshow(&mut self) {
        if std::mem::take(&mut self.slideshow) {
            self.stop_timer(T_SLIDE);
            self.toast("Slideshow stopped");
        }
    }
    fn refit(&mut self) {
        self.area = self.layout().area;
        if let Some((w, h)) = self.dims() {
            self.view.set_fit(self.area, w, h, false);
        }
    }
    fn turn(&mut self, f: impl Fn(Orient) -> Orient) {
        let Some(im) = self.image() else { return };
        if self.over_saved {
            return; // still being written
        }
        let o = f(self.orient(&im));
        self.over = (o != im.orient).then_some(o);
        self.refit();
        if self.over.is_some() {
            self.toast("Ctrl+S saves the rotation");
        }
    }
    pub fn tick(&mut self, id: usize) {
        match id {
            T_ANIM => self.anim_tick(),
            T_SLIDE => {
                if self.slot().is_some_and(|s| s.full.is_some() || s.err.is_some()) {
                    self.go(if self.idx + 1 < self.files.len() { self.idx + 1 } else { 0 });
                }
            }
            _ => {
                if self.toast.as_ref().is_some_and(|t| t.1.elapsed() > Duration::from_millis(2200)) {
                    self.toast = None;
                }
                let still = self.last_move.elapsed() > Duration::from_millis(1800);
                let idle = self.fullscreen.is_some() && still && self.bars() == (false, false) && self.drag.is_none();
                if idle && !self.cursor_hidden && self.mouse_in {
                    self.cursor_hidden = true;
                    self.set_cursor();
                }
                if self.toast.is_none() && (idle || self.fullscreen.is_none()) {
                    self.stop_timer(T_IDLE);
                }
                self.redraw();
            }
        }
    }

    // ---- crop --------------------------------------------------------------

    fn crop_screen(&self) -> Option<R> {
        let (c, v) = (self.crop.as_ref()?, &self.view);
        let f = |x: f32, o: f32| x * v.scale + o;
        Some(R::new(f(c.r.l, v.ox), f(c.r.t, v.oy), f(c.r.r, v.ox), f(c.r.b, v.oy)))
    }
    fn crop_hit(&self, x: f32, y: f32) -> Option<u8> {
        if let Some(Drag::Crop(m, ..)) = self.drag {
            return Some(m);
        }
        let (r, g) = (self.crop_screen()?, 12. * self.ui);
        if !r.inset(-g).has(x, y) {
            return None;
        }
        let mut m = 0;
        m |= if (x - r.l).abs() < g { L } else if (x - r.r).abs() < g { RT } else { 0 };
        m |= if (y - r.t).abs() < g { T } else if (y - r.b).abs() < g { B } else { 0 };
        Some(if m == 0 { MOVE } else { m })
    }
    fn crop_drag(&mut self, m: u8, dx: f32, dy: f32, r0: R) {
        let Some((w, h)) = self.dims() else { return };
        let k = self.view.scale;
        if let Some(c) = &mut self.crop {
            c.r = crop_resize(r0, m, dx / k, dy / k, c.aspect, w, h);
        }
    }
    fn crop_px(&self) -> Option<[i32; 4]> {
        let (w, h) = self.dims()?;
        let r = self.crop.as_ref()?.r;
        let (l, t) = (r.l.round().clamp(0., w - 1.), r.t.round().clamp(0., h - 1.));
        Some([l as i32, t as i32, (r.r.round().min(w) - l).max(1.) as i32, (r.b.round().min(h) - t).max(1.) as i32])
    }
    fn crop_save(&mut self) {
        let (Some([x, y, w, h]), Some(im), Some(p)) = (self.crop_px(), self.image(), self.path()) else { return };
        let o = self.orient(&im);
        let (a, b) = (
            o.to_raw(x as f32, y as f32, im.w as f32, im.h as f32),
            o.to_raw((x + w) as f32, (y + h) as f32, im.w as f32, im.h as f32),
        );
        let (l, t) = (a.0.min(b.0), a.1.min(b.1));
        let rect = [l as i32, t as i32, (a.0 - b.0).abs() as i32, (a.1 - b.1).abs() as i32];
        self.saving += 1;
        self.loader.save("Saved", move || save::save_crop(&p, rect, o));
        self.crop = None;
        self.refit();
    }

    // ---- drawing -----------------------------------------------------------

    /// Image position (upright) and colour under the mouse.
    fn picked(&self) -> Option<(u32, u32, [u8; 4])> {
        let (x, y) = self.mouse;
        let s = self.slot()?;
        let im = s.full.as_ref()?;
        if !self.area.has(x, y) || self.anim_frame.is_some() {
            return None;
        }
        let (w, h) = self.dims()?;
        let (ix, iy) = ((x + 0.5 - self.view.ox) / self.view.scale, (y + 0.5 - self.view.oy) / self.view.scale);
        if ix < 0. || iy < 0. || ix >= w || iy >= h {
            return None;
        }
        let (rx, ry) = self.orient(im).to_raw(ix.floor() + 0.5, iy.floor() + 0.5, im.w as f32, im.h as f32);
        Some((ix as u32, iy as u32, self.gfx.pixel(im, rx, ry)?))
    }

    /// Draws a frame. Returns true when another one should follow right away.
    pub fn render(&mut self) -> windows::core::Result<bool> {
        let size = self.client();
        if size.0 == 0 || size.1 == 0 || unsafe { IsIconic(self.hwnd).as_bool() } {
            return Ok(false);
        }
        let dt = self.last_frame.elapsed().as_secs_f32();
        self.last_frame = Instant::now();
        let dt = if dt > 0.05 { 1. / 60. } else { dt };
        let s = self.ui;
        let l = self.layout();
        let im = self.image();
        let mut again = false;

        // view: fit new images, follow window size, advance zoom
        if let (Some(_), Some((w, h)), Some(p)) = (&im, self.dims(), self.path()) {
            let new = self.view_for.as_ref() != Some(&p);
            if new {
                self.view_for = Some(p);
                self.area = l.area;
                self.view.set_fit(l.area, w, h, false);
            } else if self.area != l.area {
                let (a, b) = (self.area.center(), l.area.center());
                self.view.ox += b.0 - a.0;
                self.view.oy += b.1 - a.1;
                self.area = l.area;
                if self.view.fit {
                    self.view.set_fit(l.area, w, h, false);
                }
            }
            self.view.step(dt, self.area, w, h);
            again |= self.view.moving();
        } else {
            self.area = l.area;
        }
        let picked = if self.show_info { self.picked() } else { None };
        self.build_panel(&l, im.is_some());

        self.gfx.begin(size, if self.fullscreen.is_some() { 0 } else { BG })?;
        let g = &self.gfx;
        if let Some(im) = &im {
            let o = self.orient(im);
            let (v, settled) = (self.view, !self.view.moving() && self.drag.is_none());
            match &self.anim_frame {
                Some(f) => g.frame_image(im, f, o, v.scale, v.ox, v.oy, self.area, settled)?,
                None => g.image(im, o, v.scale, v.ox, v.oy, self.area, settled)?,
            }
        } else if self.files.is_empty() {
            let (cx, cy) = l.area.center();
            let r = |dy: f32| R::new(cx - 300. * s, cy + (dy - 16.) * s, cx + 300. * s, cy + (dy + 16.) * s);
            g.text("Drop an image here", Font::Big, r(-14.), Align::Center, rgb(FG));
            g.text("or press Ctrl+O to open one", Font::Text, r(18.), Align::Center, rgb(DIM));
        } else if let Some(e) = self.slot().and_then(|s| s.err.as_ref()) {
            let (cx, cy) = l.area.center();
            let r = |dy: f32| R::new(l.area.l, cy + (dy - 16.) * s, l.area.r.max(cx), cy + (dy + 16.) * s);
            g.text("Can't show this image", Font::Big, r(-14.), Align::Center, rgb(FG));
            g.text(e, Font::Text, r(18.), Align::Center, rgb(DIM));
        }
        self.draw_crop(&l);

        let (top, bottom) = self.bars();
        self.draw_info(&l, im.as_deref(), picked);
        let g = &self.gfx;
        let barc = if self.fullscreen.is_some() { rgba(BAR, 0.88) } else { rgb(BAR) };
        if top {
            g.fill(l.top, barc);
            self.draw_title(&l);
        }
        if bottom {
            g.fill(l.bottom, barc);
        }
        let mut thumbs = None;
        if bottom && l.strip.h() > 0. {
            g.fill(l.strip, barc);
            let goal = self.idx as f32;
            let d = goal - self.strip_pos;
            self.strip_pos = if d.abs() < 0.01 || d.abs() > 30. { goal } else { self.strip_pos + d * (1. - (-dt * 16.).exp()) };
            again |= self.strip_pos != goal;
            thumbs = Some(self.draw_strip(&l));
        }
        self.draw_buttons(&l);
        self.draw_overlays(&l);
        self.gfx.end()?;

        if let Some(r) = thumbs {
            self.request_thumbs(r);
        }
        Ok(again)
    }
    fn request_thumbs(&mut self, (a, b): (usize, usize)) {
        if self.thumb_range == (a, b) && self.thumbs.len() > 1 {
            return;
        }
        self.thumb_range = (a, b);
        let mut v: Vec<usize> = (a..b).collect();
        v.sort_by_key(|i| i.abs_diff(self.idx));
        let want = v.into_iter().map(|i| &self.files[i].key).filter(|k| !self.thumbs.contains_key(*k)).cloned().collect();
        self.loader.want_thumbs(want);
        if self.thumbs.len() > 1500 {
            let keep: std::collections::HashSet<&Key> = self.files[a..b].iter().map(|f| &f.key).collect();
            self.thumbs.retain(|k, _| keep.contains(k));
        }
    }
    fn draw_title(&self, l: &Layout) {
        let (g, s) = (&self.gfx, self.ui);
        let right = l.top.r - 146. * s;
        let mut x = 14. * s;
        let row = |x: f32, r: f32| R::new(x, l.top.t, r.max(x), l.top.b);
        if let Some(e) = &self.edit {
            let bx = R::new(8. * s, 6. * s, (right - 60. * s).min(620. * s), l.top.b - 6. * s);
            g.round(bx, 4. * s, rgb(0x0e0e10));
            g.frame(bx, 4. * s, 1.5 * s, rgb(ACCENT));
            let w = |n: usize| g.text_width(&e.text[..n].iter().collect::<String>(), Font::Text);
            let inner = bx.inset(4. * s);
            let shift = (w(e.caret) + 24. * s - inner.w()).max(0.);
            let x0 = inner.l + 2. * s - shift;
            g.clip(inner);
            let (a, b) = e.range();
            g.fill(R::new(x0 + w(a), inner.t + s, x0 + w(b), inner.b - s), rgba(ACCENT, 0.45));
            let t: String = e.text.iter().collect();
            g.text(&t, Font::Text, R::new(x0, bx.t, x0 + 1e4, bx.b), Align::Left, rgb(FG));
            g.text(&e.ext, Font::Text, R::new(x0 + w(e.text.len()), bx.t, x0 + 1e4, bx.b), Align::Left, rgb(DIM));
            g.fill(R::new(x0 + w(e.caret), inner.t + s, x0 + w(e.caret) + 1.5 * s, inner.b - s), rgb(FG));
            g.unclip();
            return;
        }
        let Some(i) = self.item() else {
            return g.text("AuraLens", Font::Text, row(x, right), Align::Left, rgb(DIM));
        };
        let mut d = format!("{} / {}", self.idx + 1, self.files.len());
        if let (Some((w, h)), Some(im)) = (self.dims(), self.image()) {
            d += &format!("    {w} \u{00D7} {h}    {}    {}", size_text(i.size), im.format);
            d += &format!("    {:.0}%", self.view.target * 100.);
        }
        let name = i.name();
        let dw = g.text_width(&d, Font::Small);
        let nw = g.text_width(&name, Font::Text).min((right - x - dw - 24. * s).max(80. * s)) + 2.;
        g.text(&name, Font::Text, row(x, x + nw), Align::Left, rgb(FG));
        x += nw + 20. * s;
        g.text(&d, Font::Small, row(x, right), Align::Left, rgb(DIM));
    }
    fn draw_strip(&self, l: &Layout) -> (usize, usize) {
        let (g, s) = (&self.gfx, self.ui);
        let step = 68. * s;
        let (cx, cy) = l.strip.center();
        let half = (l.strip.w() / 2. / step).ceil() as usize + 1;
        let c = self.strip_pos.round() as usize;
        let (a, b) = (c.saturating_sub(half), (c + half + 1).min(self.files.len()));
        g.clip(l.strip);
        for i in a..b {
            let x = cx + (i as f32 - self.strip_pos) * step;
            let r = R::new(x - 31. * s, cy - 31. * s, x + 31. * s, cy + 31. * s);
            match self.thumbs.get(&self.files[i].key) {
                Some(Some(t)) => g.cover(t, r),
                _ => g.fill(r, rgb(0x2a2a2f)),
            }
            if i == self.idx {
                g.frame(r, 2. * s, 2.5 * s, rgb(ACCENT));
            } else if r.has(self.mouse.0, self.mouse.1) {
                g.frame(r, 2. * s, 1.5 * s, rgba(0xffffff, 0.6));
            }
        }
        g.unclip();
        (a, b)
    }
    fn draw_buttons(&self, l: &Layout) {
        let (g, s, (mx, my)) = (&self.gfx, self.ui, self.mouse);
        let mut tip = None;
        for b in self.buttons(l) {
            let hot = b.r.has(mx, my) && self.drag.is_none() || (b.cmd == Cmd::Maximize && self.hot_max);
            let caption = matches!(b.cmd, Cmd::Close | Cmd::Maximize | Cmd::Minimize);
            let fg = if !b.enabled {
                rgba(FG, 0.25)
            } else if b.on && b.icon != '\0' {
                rgb(0xb5a8ff)
            } else {
                rgb(FG)
            };
            if hot && b.enabled {
                if b.cmd == Cmd::Close {
                    g.fill(b.r, rgb(0xc42b1c));
                } else if caption {
                    g.fill(b.r, rgba(0xffffff, 0.1));
                } else {
                    g.round(b.r, 5. * s, rgba(0xffffff, 0.1));
                    tip = Some((b.r, b.cmd));
                }
            }
            if b.icon == '\0' {
                g.round(b.r, 5. * s, if b.on { rgba(ACCENT, 0.75) } else { rgba(0xffffff, 0.07) });
                g.text(b.cmd.label(), Font::Small, b.r, Align::Center, fg);
                tip = None;
            } else if b.cmd == Cmd::Actual {
                g.text("1:1", Font::Text, b.r, Align::Center, fg);
            } else {
                let f = if caption { Font::IconSmall } else { Font::Icon };
                let draw = || g.text(&b.icon.to_string(), f, b.r, Align::Center, fg);
                if b.cmd == Cmd::RotL { g.mirrored(b.r, draw) } else { draw() }
            }
        }
        if let Some((r, c)) = tip {
            let t = if c.keys().is_empty() { c.label().into() } else { format!("{}   {}", c.label(), c.keys()) };
            let w = g.text_width(&t, Font::Small) + 20. * s;
            let x = (r.center().0 - w / 2.).clamp(4. * s, (l.all.r - w - 4. * s).max(4. * s));
            let b = R::new(x, r.t - 36. * s, x + w, r.t - 10. * s);
            g.round(b, 5. * s, rgb(0x2d2d33));
            g.text(&t, Font::Small, b, Align::Center, rgb(FG));
        }
    }
    // ---- info panel --------------------------------------------------------

    /// The scrolling part, between the header and the colour readout.
    fn panel_view(&self, l: &Layout) -> R {
        let s = self.ui;
        R::new(l.info.l, l.info.t + 38. * s, l.info.r, (l.info.b - 46. * s).max(l.info.t + 38. * s))
    }
    fn scroll_to(&mut self, y: f32) {
        let v = self.panel_view(&self.layout());
        self.panel.scroll = y.min(self.panel.height - v.h()).max(0.);
        self.redraw();
    }
    fn build_panel(&mut self, l: &Layout, has_image: bool) {
        let Some(key) = self.item().map(|i| i.key.clone()).filter(|_| l.info.w() > 0.) else { return };
        if self.panel.asked.as_ref() != Some(&key) {
            self.panel.asked = Some(key.clone());
            self.loader.want_meta(key.clone());
        }
        let Some((mk, m)) = &self.panel.meta else { return };
        let id = (mk.clone(), l.info.w() as u32, has_image);
        if *mk != key || self.panel.built.as_ref() == Some(&id) {
            return;
        }
        let (g, s) = (&self.gfx, self.ui);
        let (lw, vw) = (92. * s, l.info.w() - 132. * s);
        let mut rows = vec![];
        let mut y = 0.;
        for (sec, x) in m.ai.iter().chain([&m.file]).chain(&m.rest).enumerate() {
            let closed = *self.panel.folded.get(&x.title).unwrap_or(&x.closed);
            rows.push((y, 30. * s, Row::Head(x.title.clone(), closed)));
            y += 32. * s;
            if closed {
                continue;
            }
            for (row, (k, v)) in x.rows.iter().enumerate() {
                // very long values (workflows) are shown in part; a click copies all of it
                let n = v.chars().count();
                let limit = if x.closed { 600 } else { 6000 };
                let shown = if n > limit {
                    format!("{}\u{2026}\n({n} characters, click copies all)", v.chars().take(limit).collect::<String>())
                } else {
                    v.clone()
                };
                let (a, b) = (g.block(k, Font::Small, lw), g.block(&shown, Font::Small, vw));
                let h = a.as_ref().map_or(0., |a| a.1).max(b.as_ref().map_or(0., |b| b.1)) + 7. * s;
                rows.push((y, h, Row::Item { sec, row, label: a.map(|a| a.0), value: b.map(|b| b.0) }));
                y += h;
            }
            y += 8. * s;
            if std::ptr::eq(x, &m.file) && has_image {
                rows.push((y, 100. * s, Row::Hist));
                y += 112. * s;
            }
        }
        self.panel.rows = rows;
        self.panel.height = y;
        self.panel.built = Some(id);
        let v = self.panel_view(l);
        self.panel.scroll = self.panel.scroll.min(y - v.h()).max(0.);
    }
    fn copy_all(l: &Layout, s: f32) -> R {
        R::new(l.info.r - 88. * s, l.info.t + 7. * s, l.info.r - 14. * s, l.info.t + 31. * s)
    }
    fn panel_click(&mut self, l: &Layout, x: f32, y: f32) {
        let v = self.panel_view(l);
        let Some((_, m)) = &self.panel.meta else { return };
        let mut copy = None;
        if Self::copy_all(l, self.ui).has(x, y) {
            copy = Some(("all".to_string(), m.text()));
        } else if v.has(x, y) {
            if x > v.r - 14. * self.ui && self.panel.height > v.h() {
                self.drag = Some(Drag::Scroll(y, self.panel.scroll));
                unsafe { SetCapture(self.hwnd) };
                return;
            }
            let at = y - v.t + self.panel.scroll;
            match self.panel.rows.iter().find(|r| at >= r.0 && at < r.0 + r.1).map(|r| &r.2) {
                Some(Row::Head(t, closed)) => {
                    self.panel.folded.insert(t.clone(), !closed);
                    self.panel.built = None;
                }
                Some(Row::Item { sec, row, .. }) => {
                    copy = m.ai.iter().chain([&m.file]).chain(&m.rest).nth(*sec).and_then(|s| s.rows.get(*row)).cloned();
                }
                _ => {}
            }
        }
        if let Some((k, t)) = copy {
            let r = shell::copy_text(self.hwnd, &t.replace("\r\n", "\n").replace('\n', "\r\n"));
            self.toast(r.map_or_else(|e| e, |_| format!("Copied {k}")));
        }
        self.redraw();
    }
    fn draw_info(&self, l: &Layout, im: Option<&Image>, picked: Option<(u32, u32, [u8; 4])>) {
        if l.info.w() <= 0. {
            return;
        }
        let (g, s, (mx, my)) = (&self.gfx, self.ui, self.mouse);
        g.fill(l.info, rgb(0x18181b));
        let Some(item) = self.item() else { return };
        let (x0, x1) = (l.info.l + 16. * s, l.info.r - 16. * s);
        g.text("Info", Font::Text, R::new(x0, l.info.t, x1, l.info.t + 38. * s), Align::Left, rgb(FG));
        let v = self.panel_view(l);
        if self.panel.meta.as_ref().is_some_and(|m| m.0 == item.key) {
            let b = Self::copy_all(l, s);
            g.round(b, 5. * s, rgba(0xffffff, if b.has(mx, my) { 0.16 } else { 0.07 }));
            g.text("Copy all", Font::Small, b, Align::Center, rgb(FG));
            g.clip(v);
            for (top, h, row) in &self.panel.rows {
                let y = v.t + top - self.panel.scroll;
                if y > v.b || y + h < v.t {
                    continue;
                }
                let r = R::new(l.info.l + 8. * s, y, l.info.r - 14. * s, y + h);
                let hot = r.has(mx, my) && v.has(mx, my) && self.drag.is_none();
                match row {
                    Row::Head(t, closed) => {
                        g.round(r, 4. * s, rgba(0xffffff, if hot { 0.1 } else { 0.045 }));
                        g.text(t, Font::Text, R { l: x0, ..r }, Align::Left, rgb(0xb5a8ff));
                        let c = R::new(r.r - 26. * s, r.t, r.r, r.b);
                        g.text(if *closed { "\u{E76C}" } else { "\u{E70D}" }, Font::IconSmall, c, Align::Center, rgb(DIM));
                    }
                    Row::Item { label, value, .. } => {
                        if hot {
                            g.round(r, 4. * s, rgba(0xffffff, 0.06));
                        }
                        if let Some(t) = label {
                            g.draw_block(t, x0, y + 3. * s, rgb(DIM));
                        }
                        if let Some(t) = value {
                            g.draw_block(t, x0 + 98. * s, y + 3. * s, rgb(FG));
                        }
                    }
                    Row::Hist => {
                        if let Some(im) = im {
                            self.draw_hist(im, R::new(x0, y, x1 - 4. * s, y + h));
                        }
                    }
                }
            }
            g.unclip();
            if self.panel.height > v.h() {
                let k = v.h() / self.panel.height;
                let (t, h) = (v.t + self.panel.scroll * k, (v.h() * k).max(20. * s));
                let on = matches!(self.drag, Some(Drag::Scroll(..))) || (mx > v.r - 14. * s && v.has(mx, my));
                g.round(R::new(v.r - 8. * s, t, v.r - 3. * s, t + h), 2.5 * s, rgba(0xffffff, if on { 0.5 } else { 0.22 }));
            }
        }
        let y = v.b + 8. * s;
        g.fill(R::new(l.info.l, v.b, l.info.r, v.b + 1.), rgba(0xffffff, 0.08));
        let r = R::new(x0 + 40. * s, y, x1, y + 30. * s);
        if let Some((px, py, c)) = picked {
            let hex = (c[0] as u32) << 16 | (c[1] as u32) << 8 | c[2] as u32;
            g.round(R::new(x0, y, x0 + 30. * s, y + 30. * s), 4. * s, rgb(hex));
            let t = format!("#{hex:06X}   {} {} {}   at {px}, {py}", c[0], c[1], c[2]);
            g.text(&t, Font::Small, r, Align::Left, rgb(FG));
        } else {
            let t = "Point at the image for its colour, Alt+click copies";
            g.text(t, Font::Small, R { l: x0, ..r }, Align::Left, rgb(DIM));
        }
    }
    fn draw_hist(&self, im: &Image, b: R) {
        let (g, s) = (&self.gfx, self.ui);
        g.round(b, 4. * s, rgb(0x0e0e10));
        // ignore the end bins for scale, or clipped photos flatten everything else
        let top = im.hist.iter().flat_map(|c| &c[2..254]).max().copied().unwrap_or(1).max(1) as f32;
        let w = b.w() / 256.;
        for (c, col) in im.hist.iter().zip([0xff5a5a, 0x4fd07a, 0x5a8cff]) {
            for (i, n) in c.iter().enumerate() {
                let h = (*n as f32 / top).min(1.).sqrt() * (b.h() - 4. * s);
                let x = b.l + i as f32 * w;
                g.fill(R::new(x, b.b - h, x + w, b.b), rgba(col, 0.42));
            }
        }
    }
    fn draw_crop(&self, l: &Layout) {
        let (Some(r), Some([_, _, pw, ph])) = (self.crop_screen(), self.crop_px()) else { return };
        let (g, s, a) = (&self.gfx, self.ui, l.area);
        let shade = rgba(0, 0.6);
        g.fill(R::new(a.l, a.t, a.r, r.t), shade);
        g.fill(R::new(a.l, r.b, a.r, a.b), shade);
        g.fill(R::new(a.l, r.t, r.l, r.b), shade);
        g.fill(R::new(r.r, r.t, a.r, r.b), shade);
        for i in 1..3 {
            let (x, y) = (r.l + r.w() * i as f32 / 3., r.t + r.h() * i as f32 / 3.);
            g.fill(R::new(x, r.t, x + 1., r.b), rgba(0xffffff, 0.3));
            g.fill(R::new(r.l, y, r.r, y + 1.), rgba(0xffffff, 0.3));
        }
        g.frame(r, 0., 1.5 * s, rgb(0xffffff));
        let (cx, cy) = r.center();
        for x in [r.l, cx, r.r] {
            for y in [r.t, cy, r.b] {
                if (x, y) != (cx, cy) {
                    let d = 5. * s;
                    g.round(R::new(x - d, y - d, x + d, y + d), 2. * s, rgb(0xffffff));
                }
            }
        }
        let t = format!("{pw} \u{00D7} {ph}");
        let w = g.text_width(&t, Font::Small) + 16. * s;
        let b = R::new(cx - w / 2., cy - 12. * s, cx + w / 2., cy + 12. * s);
        g.round(b, 4. * s, rgba(0, 0.6));
        g.text(&t, Font::Small, b, Align::Center, rgb(FG));
    }
    fn draw_overlays(&self, l: &Layout) {
        let (g, s) = (&self.gfx, self.ui);
        if let Some((t, _)) = &self.toast {
            let w = (g.text_width(t, Font::Text) + 32. * s).min(l.all.w() - 20. * s);
            let (cx, y) = (l.area.center().0, if self.fullscreen.is_some() { l.strip.t } else { l.area.b });
            let b = R::new(cx - w / 2., y - 52. * s, cx + w / 2., y - 18. * s);
            g.round(b, 8. * s, rgba(0x2d2d33, 0.95));
            g.text(t, Font::Text, b.inset(6. * s), Align::Center, rgb(FG));
        }
        if self.help {
            g.fill(l.all, rgba(0, 0.55));
            let list: Vec<_> = Cmd::ALL.iter().filter(|c| !c.keys().is_empty() && !matches!(c, Cmd::CropSave | Cmd::CropCancel)).collect();
            let rows = list.len().div_ceil(2);
            let (cx, cy) = l.all.center();
            let (hw, hh) = (330. * s, (rows as f32 * 26. + 96.) / 2. * s);
            let b = R::new(cx - hw, cy - hh, cx + hw, cy + hh);
            g.round(b, 10. * s, rgb(0x222227));
            g.text("Keyboard shortcuts", Font::Big, R::new(b.l + 24. * s, b.t + 12. * s, b.r, b.t + 48. * s), Align::Left, rgb(FG));
            for (i, c) in list.iter().enumerate() {
                let x = b.l + 24. * s + (i / rows) as f32 * 312. * s;
                let y = b.t + 54. * s + (i % rows) as f32 * 26. * s;
                g.text(c.keys(), Font::Text, R::new(x, y, x + 110. * s, y + 26. * s), Align::Left, rgb(0xb5a8ff));
                g.text(c.label(), Font::Text, R::new(x + 114. * s, y, x + 300. * s, y + 26. * s), Align::Left, rgb(FG));
            }
            let t = "Wheel zooms, drag pans, double-click toggles full screen";
            g.text(t, Font::Small, R::new(b.l + 24. * s, b.b - 36. * s, b.r, b.b - 10. * s), Align::Left, rgb(DIM));
        }
    }
    /// The GPU was reset or unplugged: start over with a new device.
    pub fn device_lost(&mut self) {
        let made = Gfx::device().and_then(|d| Gfx::new(self.hwnd, d, self.client(), self.ui));
        if let Ok(g) = made {
            self.stop_anim();
            self.cache.clear();
            self.thumbs.clear();
            self.thumb_range = (0, 0);
            self.gfx = g;
            self.loader.set_device(self.gfx.dev.clone());
            self.want();
        }
        self.redraw();
    }
}

fn crop_resize(r0: R, m: u8, dx: f32, dy: f32, aspect: Option<f32>, w: f32, h: f32) -> R {
    const MIN: f32 = 8.;
    let mut r = r0;
    if m == MOVE {
        let (dx, dy) = (dx.clamp(-r.l, w - r.r), dy.clamp(-r.t, h - r.b));
        return R::new(r.l + dx, r.t + dy, r.r + dx, r.b + dy);
    }
    if m & L != 0 {
        r.l = (r.l + dx).min(r.r - MIN).max(0.);
    }
    if m & RT != 0 {
        r.r = (r.r + dx).max(r.l + MIN).min(w);
    }
    if m & T != 0 {
        r.t = (r.t + dy).min(r.b - MIN).max(0.);
    }
    if m & B != 0 {
        r.b = (r.b + dy).max(r.t + MIN).min(h);
    }
    if let Some(a) = aspect {
        let want = if m & (L | RT) != 0 { r.w() } else { r.h() * a };
        let room_x = if m & L != 0 { r.r } else { w - r.l };
        let room_y = if m & T != 0 { r.b } else { h - r.t };
        let cw = want.min(room_x).min(room_y * a);
        let ch = cw / a;
        if m & L != 0 { r.l = r.r - cw } else { r.r = r.l + cw }
        if m & T != 0 { r.t = r.b - ch } else { r.b = r.t + ch }
    }
    r
}

fn clipboard_text(hwnd: HWND) -> Option<String> {
    use windows::Win32::System::{DataExchange::*, Memory::*};
    unsafe {
        OpenClipboard(Some(hwnd)).ok()?;
        let r = GetClipboardData(13).ok().and_then(|h| {
            let g = HGLOBAL(h.0);
            let p = GlobalLock(g) as *const u16;
            if p.is_null() {
                return None;
            }
            let max = GlobalSize(g) / 2;
            let s = std::slice::from_raw_parts(p, max);
            let n = s.iter().position(|c| *c == 0).unwrap_or(max);
            let t = String::from_utf16_lossy(&s[..n]);
            let _ = GlobalUnlock(g);
            Some(t)
        });
        let _ = CloseClipboard();
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn crop_stays_inside_and_keeps_aspect() {
        let r0 = R::new(10., 10., 50., 40.);
        for m in [L, RT, T, B, L | T, RT | B, L | B, RT | T, MOVE] {
            for d in [-500., -7., 0., 7., 500.] {
                for a in [None, Some(1.), Some(16. / 9.)] {
                    let r = crop_resize(r0, m, d, d, a, 100., 80.);
                    assert!(r.l >= -0.01 && r.t >= -0.01 && r.r <= 100.01 && r.b <= 80.01 && r.w() > 0. && r.h() > 0., "{m} {d} {a:?} {r:?}");
                    if let (Some(a), true) = (a, m != MOVE) {
                        assert!((r.w() / r.h() - a).abs() < 0.01);
                    }
                }
            }
        }
    }
    #[test]
    fn name_editor_replaces_selection_and_blocks_bad_characters() {
        let mut e = Edit { text: "photo".chars().collect(), caret: 5, sel: 0, ext: ".jpg".into() };
        e.insert("a/b:c");
        assert_eq!((e.text.iter().collect::<String>().as_str(), e.caret, e.sel), ("abc", 3, 3));
    }
}
