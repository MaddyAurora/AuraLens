//! Background work: decoding, thumbnails, folder listing, animation, saving.
//! Workers always take the most wanted job, and the UI replaces the wish list on
//! every navigation, so skipped images cost nothing.
use crate::decode::{self, Decoded, Pixels, Res};
use crate::gfx::{Device, Image};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering::SeqCst};
use std::sync::mpsc::{Receiver, Sender, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, UNIX_EPOCH};
use windows::Win32::Foundation::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub const WM_LOADED: u32 = WM_APP + 1;

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct Key {
    pub path: Arc<Path>,
    pub mtime: u64,
}
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub key: Key,
    pub size: u64,
}
impl Item {
    pub fn new(path: &Path, m: &std::fs::Metadata) -> Self {
        let mtime = m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok());
        Self { key: Key { path: path.into(), mtime: mtime.map_or(0, |d| d.as_millis() as u64) }, size: m.len() }
    }
    pub fn name(&self) -> String {
        self.key.path.file_name().unwrap_or_default().to_string_lossy().into()
    }
}

pub enum Msg {
    Full(Key, u32, Res<Image>),
    Preview(Key, u32, Image),
    Thumb(Key, Option<Pixels>),
    Meta(Key, crate::meta::Meta),
    Listing(PathBuf, Vec<Item>),
    FolderChanged(PathBuf),
    Saved(Res<PathBuf>, &'static str),
}

#[derive(Default)]
struct Queue {
    full: Vec<Key>,
    preview: Option<Key>,
    meta: Option<Key>,
    thumbs: Vec<Key>,
    busy: HashSet<Key>,
    thumbs_busy: HashSet<Key>,
}
struct Shared {
    q: Mutex<Queue>,
    wake: Condvar,
    dev: Mutex<Option<Device>>,
    dev_ready: Condvar,
    tx: Sender<Msg>,
    hwnd: AtomicIsize,
    early: Mutex<Option<Sender<Early>>>,
}
/// An upright, reduced picture for the moment before the GPU is ready.
pub struct Early {
    pub px: Pixels,
    pub w: u32,
    pub h: u32,
}
impl Shared {
    fn send_early(&self, d: &Decoded) {
        let tx = self.early.lock().unwrap().clone();
        if let (Some(tx), None) = (tx, self.dev.lock().unwrap().as_ref()) {
            let l = d.levels.iter().rev().find(|l| l.w.max(l.h) > 1000).unwrap_or(&d.levels[0]);
            let (w, h) = d.orient.size(d.w, d.h);
            let _ = tx.send(Early { px: crate::save::upright(l, d.orient), w, h });
        }
    }
    fn send(&self, m: Msg) {
        let _ = self.tx.send(m);
        let h = self.hwnd.load(SeqCst);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND(h as _)), WM_LOADED, WPARAM(0), LPARAM(0));
            }
        }
    }
    fn device(&self) -> Device {
        let mut g = self.dev.lock().unwrap();
        while g.is_none() {
            g = self.dev_ready.wait(g).unwrap();
        }
        g.clone().unwrap()
    }
    fn job<T>(&self, mut pick: impl FnMut(&mut Queue) -> Option<T>) -> T {
        let mut q = self.q.lock().unwrap();
        loop {
            if let Some(j) = pick(&mut q) {
                return j;
            }
            q = self.wake.wait(q).unwrap();
        }
    }
}

#[derive(Clone)]
pub struct Loader(Arc<Shared>);

impl Loader {
    pub fn new() -> (Self, Receiver<Msg>, Receiver<Early>) {
        let (etx, erx) = std::sync::mpsc::channel();
        let (tx, rx) = std::sync::mpsc::channel();
        let s = Arc::new(Shared {
            q: Default::default(),
            wake: Condvar::new(),
            dev: Mutex::new(None),
            dev_ready: Condvar::new(),
            tx,
            hwnd: AtomicIsize::new(0),
            early: Mutex::new(Some(etx)),
        });
        for _ in 0..3 {
            let s = s.clone();
            std::thread::spawn(move || loop {
                let k = s.job(|q| {
                    let i = q.full.iter().position(|k| !q.busy.contains(k))?;
                    let k = q.full.remove(i);
                    q.busy.insert(k.clone());
                    Some(k)
                });
                let d = guard(|| decode::full(&k.path));
                if let Ok(d) = &d {
                    s.send_early(d);
                }
                let dev = s.device();
                let r = d.and_then(|d| dev.upload(d));
                s.q.lock().unwrap().busy.remove(&k);
                s.send(Msg::Full(k, dev.gen, r));
            });
        }
        let p = s.clone();
        std::thread::spawn(move || loop {
            let k = p.job(|q| q.preview.take());
            if let Ok(d) = guard(|| decode::preview(&k.path).ok_or(String::new())) {
                p.send_early(&d);
                let dev = p.device();
                if let Ok(i) = dev.upload(d) {
                    p.send(Msg::Preview(k, dev.gen, i));
                }
            }
        });
        let m = s.clone();
        std::thread::spawn(move || loop {
            let k = m.job(|q| q.meta.take());
            let r = guard(|| Ok(crate::meta::read(&k.path, &std::fs::read(&k.path).map_err(decode::es)?)));
            m.send(Msg::Meta(k, r.unwrap_or_default()));
        });
        for _ in 0..2 {
            let s = s.clone();
            std::thread::spawn(move || loop {
                let k = s.job(|q| {
                    let k = (!q.thumbs.is_empty()).then(|| q.thumbs.remove(0))?;
                    q.thumbs_busy.insert(k.clone());
                    Some(k)
                });
                let t = decode::shell_thumb(&k.path, 128, false);
                s.q.lock().unwrap().thumbs_busy.remove(&k);
                s.send(Msg::Thumb(k, t));
            });
        }
        (Self(s), rx, erx)
    }
    pub fn set_window(&self, h: HWND) {
        self.0.hwnd.store(h.0 as isize, SeqCst);
    }
    pub fn set_device(&self, d: Device) {
        *self.0.early.lock().unwrap() = None;
        *self.0.dev.lock().unwrap() = Some(d);
        self.0.dev_ready.notify_all();
    }
    pub fn want(&self, full: Vec<Key>, preview: Option<Key>) {
        let mut q = self.0.q.lock().unwrap();
        q.full = full;
        q.preview = preview;
        drop(q);
        self.0.wake.notify_all();
    }
    pub fn want_meta(&self, k: Key) {
        self.0.q.lock().unwrap().meta = Some(k);
        self.0.wake.notify_all();
    }
    pub fn want_thumbs(&self, keys: Vec<Key>) {
        let mut q = self.0.q.lock().unwrap();
        q.thumbs = keys.into_iter().filter(|k| !q.thumbs_busy.contains(k)).collect();
        drop(q);
        self.0.wake.notify_all();
    }
    /// Lists a folder in the order an open Explorer window shows it, else by name.
    /// `quick` also sends the by-name list first, as asking Explorer takes longer.
    pub fn list(&self, dir: PathBuf, quick: bool) {
        let s = self.0.clone();
        std::thread::spawn(move || {
            let items = crate::shell::list_dir(&dir);
            if quick {
                s.send(Msg::Listing(dir.clone(), items.clone()));
            }
            match crate::shell::explorer_order(&dir, items.clone()) {
                Some(o) => s.send(Msg::Listing(dir, o)),
                None if !quick => s.send(Msg::Listing(dir, items)),
                None => {}
            }
        });
    }
    pub fn watch(&self, dir: PathBuf) -> Watch {
        let stop = Arc::new(AtomicBool::new(false));
        let (s, st) = (self.0.clone(), stop.clone());
        std::thread::spawn(move || {
            crate::shell::watch_dir(&dir, &st, || s.send(Msg::FolderChanged(dir.clone())));
        });
        Watch(stop)
    }
    pub fn save(&self, what: &'static str, f: impl FnOnce() -> Res<PathBuf> + Send + 'static) {
        let s = self.0.clone();
        std::thread::spawn(move || s.send(Msg::Saved(guard(f), what)));
    }
}

/// A damaged file must never take a worker down, even if a decoder panics on it.
fn guard<T>(f: impl FnOnce() -> Res<T>) -> Res<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(Err("The file could not be decoded".into()))
}

pub struct Watch(Arc<AtomicBool>);
impl Drop for Watch {
    fn drop(&mut self) {
        self.0.store(true, SeqCst);
    }
}

/// Endless animation playback; decodes a few frames ahead, so memory stays flat.
pub struct Anim {
    pub rx: Receiver<(Pixels, u32)>,
}
impl Anim {
    pub fn start(path: Arc<Path>) -> Self {
        let (tx, rx): (SyncSender<(Pixels, u32)>, _) = std::sync::mpsc::sync_channel(4);
        std::thread::spawn(move || {
            let Ok(data) = std::fs::read(&path) else { return };
            loop {
                let mut n = 0;
                let Ok(it) = decode::frames(&data) else { return };
                for f in it {
                    let Ok(f) = f else { break };
                    n += 1;
                    if tx.send(f).is_err() {
                        return;
                    }
                }
                if n < 2 {
                    return;
                }
            }
        });
        Self { rx }
    }
    pub fn next(&self) -> Option<(Pixels, u32)> {
        self.rx.recv_timeout(Duration::from_millis(1)).ok()
    }
}
