#![windows_subsystem = "windows"]
mod app;
mod decode;
mod geom;
mod gfx;
mod loader;
mod save;
mod shell;
mod window;

fn main() {
    let start = std::time::Instant::now();
    let mut path = None;
    let mut log = None;
    let mut args = std::env::args_os().skip(1);
    while let Some(a) = args.next() {
        if a == "--log" {
            // appends timings to a file, for measuring
            log = args.next().and_then(|p| std::fs::OpenOptions::new().create(true).append(true).open(p).ok());
        } else {
            path = Some(std::path::PathBuf::from(a));
        }
    }
    if let Err(e) = window::run(path, app::Log { start, file: log }) {
        window::fatal(&e.message());
    }
    // workers may be mid-decode; nothing they do needs finishing
    std::process::exit(0);
}
