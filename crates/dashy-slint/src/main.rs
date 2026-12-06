//! Phase-1 spike: one cmd terminal in a Slint window.
//! PTY (dashy-core) -> alacritty_terminal grid -> fontdue raster -> slint Image.

mod term;

use std::sync::{Arc, Mutex};

use dashy_core::pty::{PtyRegistry, SpawnRequest};
use slint::ComponentHandle;

slint::include_modules!();

fn main() {
    let app = App::new().unwrap();
    let registry = PtyRegistry::default();
    let state = Arc::new(Mutex::new(term::TermState::new(registry.clone(), "t".into())));

    let weak = app.as_weak();
    let pending = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let redraw = {
        let state = state.clone();
        let weak = weak.clone();
        let pending = pending.clone();
        move || {
            // Coalesce bursts: one queued redraw at a time.
            if pending.swap(true, std::sync::atomic::Ordering::AcqRel) {
                return;
            }
            let (state, weak, pending) = (state.clone(), weak.clone(), pending.clone());
            let _ = slint::invoke_from_event_loop(move || {
                pending.store(false, std::sync::atomic::Ordering::Release);
                if let Some(app) = weak.upgrade() {
                    let scale = app.window().scale_factor();
                    let t0 = std::time::Instant::now();
                    let img = state.lock().unwrap().render(scale);
                    if std::env::var_os("DASHY_PERF").is_some() {
                        eprintln!("render {:?} ({}x{})", t0.elapsed(), img.width(), img.height());
                    }
                    app.set_frame(slint::Image::from_rgba8(img));
                }
            });
        }
    };

    let (cols, rows) = {
        let s = state.lock().unwrap();
        (s.cols() as u16, s.rows() as u16)
    };
    let data_state = state.clone();
    let data_redraw = redraw.clone();
    registry
        .spawn(
            "t".into(),
            SpawnRequest {
                command: "cmd".into(),
                args: vec![],
                cwd: std::env::current_dir().unwrap().to_string_lossy().into_owned(),
                env: Default::default(),
                cols,
                rows,
            },
            move |bytes| {
                data_state.lock().unwrap().feed(bytes);
                data_redraw();
            },
            |_code| {
                let _ = slint::invoke_from_event_loop(|| {
                    let _ = slint::quit_event_loop();
                });
            },
        )
        .expect("spawn cmd");

    {
        let state = state.clone();
        let redraw = redraw.clone();
        let reg = registry.clone();
        app.on_key(move |text, ctrl, shift, alt| {
            let is = |k: &str| text.as_str().eq_ignore_ascii_case(k);
            if ctrl && (is("v") || text.as_str() == "\u{16}") {
                let clip = arboard::Clipboard::new().and_then(|mut c| c.get_text()).unwrap_or_default();
                if !clip.is_empty() {
                    let clip = clip.replace("\r\n", "\r").replace('\n', "\r");
                    let bracketed = state.lock().unwrap().bracketed_paste();
                    let data = if bracketed { format!("\x1b[200~{clip}\x1b[201~") } else { clip };
                    let _ = reg.write("t", data.as_bytes());
                }
                return;
            }
            // Ctrl+C copies when something is selected, otherwise it's SIGINT.
            if ctrl && (is("c") || text.as_str() == "\u{3}") {
                let sel = state.lock().unwrap().selected_text();
                if let Some(t) = sel {
                    let _ = arboard::Clipboard::new().and_then(|mut c| c.set_text(t));
                    state.lock().unwrap().clear_selection();
                    redraw();
                    return;
                }
            }
            if ctrl && matches!(text.as_str(), "+" | "=" | "-" | "0") {
                let delta = match text.as_str() { "-" => -1.0, "0" => 0.0, _ => 1.0 };
                let size = state.lock().unwrap().zoom(delta);
                if let Some((c, r)) = size {
                    let _ = reg.resize("t", c as u16, r as u16);
                }
                redraw();
                return;
            }
            // The guard must drop before the next lock: holding it across the
            // `if let` body deadlocked the UI thread on the second lock().
            let bytes = term::encode_key(&text, ctrl, shift, alt, &state.lock().unwrap());
            if let Some(bytes) = bytes {
                let _ = reg.write("t", &bytes);
                state.lock().unwrap().scroll_to_bottom();
                redraw();
            }
        });
    }
    {
        let state = state.clone();
        let redraw = redraw.clone();
        let weak = weak.clone();
        app.on_pointer(move |phase, x, y| {
            let scale = weak.upgrade().map(|a| a.window().scale_factor()).unwrap_or(1.0);
            state.lock().unwrap().pointer(phase, x * scale, y * scale);
            redraw();
        });
    }
    {
        let state = state.clone();
        let reg = registry.clone();
        let redraw = redraw.clone();
        let weak = weak.clone();
        app.on_resized(move |w, h| {
            let scale = weak.upgrade().map(|a| a.window().scale_factor()).unwrap_or(1.0);
            let mut s = state.lock().unwrap();
            if let Some((c, r)) = s.resize(w * scale, h * scale) {
                let _ = reg.resize("t", c as u16, r as u16);
            }
            drop(s);
            redraw();
        });
    }
    {
        let state = state.clone();
        let redraw = redraw.clone();
        app.on_scrolled(move |dy| {
            state.lock().unwrap().scroll(dy);
            redraw();
        });
    }

    app.run().unwrap();
    registry.kill_all();
}
