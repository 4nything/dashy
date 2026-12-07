//! Tiny file log (the release build has no console): `%LOCALAPPDATA%\Dashy\dashy-slint.log`.
//! Records window/modal/menu events, panics and UI-thread stalls so a "the app
//! stopped responding" report can be diagnosed from the file alone.

use std::io::Write;
use std::sync::OnceLock;
use std::time::Instant;

static START: OnceLock<Instant> = OnceLock::new();

fn path() -> std::path::PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let dir = base.join("Dashy");
    let _ = std::fs::create_dir_all(&dir);
    dir.join("dashy-slint.log")
}

pub fn line(msg: &str) {
    let t = START.get_or_init(Instant::now).elapsed().as_secs_f32();
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path()) {
        let _ = writeln!(f, "[{t:9.2}s] {msg}");
    }
}

pub fn init() {
    // Fresh file per run, keeping the previous one for a post-mortem.
    let p = path();
    let _ = std::fs::rename(&p, p.with_extension("old.log"));
    line(&format!("start v{}", env!("CARGO_PKG_VERSION")));
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        line(&format!("PANIC: {info}"));
        prev(info);
    }));
}

/// Pings the UI thread every second; logs when it fails to answer for 3 s.
pub fn watchdog() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    let beat = Arc::new(AtomicU64::new(0));
    let b = beat.clone();
    std::thread::spawn(move || {
        let mut stalled = false;
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
            let sent = START.get_or_init(Instant::now).elapsed().as_millis() as u64;
            let b2 = b.clone();
            let _ = slint::invoke_from_event_loop(move || b2.store(sent, Ordering::Relaxed));
            std::thread::sleep(std::time::Duration::from_secs(3));
            let ok = b.load(Ordering::Relaxed) >= sent;
            if !ok && !stalled {
                line("UI THREAD STALLED (no reply in 3s)");
                stalled = true;
            } else if ok && stalled {
                line("ui thread responsive again");
                stalled = false;
            }
        }
    });
}
