//! PTY-backed process registry, ported from the Tauri build.
//!
//! Output arrives as raw bytes through `on_data` (a VT parser wants bytes, not
//! lossy UTF-8). The caller picks the id, so it can wire its listener before
//! the first byte can arrive.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::Arc;

use parking_lot::Mutex;
use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};

pub struct SpawnRequest {
    pub command: String,
    pub args: Vec<String>,
    pub cwd: String,
    pub env: HashMap<String, String>,
    pub cols: u16,
    pub rows: u16,
}

struct PtySession {
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child_killer: Box<dyn ChildKiller + Send + Sync>,
    pid: Option<u32>,
}

/// Kill a shell *and everything it started* (Windows does not cascade kills).
/// ponytail: taskkill /T shell-out; a job object would be atomic and also catch
/// children spawned mid-kill — swap in if a process ever escapes.
pub fn kill_tree(pid: Option<u32>) {
    #[cfg(windows)]
    if let Some(pid) = pid {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
    }
    #[cfg(not(windows))]
    let _ = pid;
}

#[derive(Default, Clone)]
pub struct PtyRegistry {
    sessions: Arc<Mutex<HashMap<String, PtySession>>>,
}

impl PtyRegistry {
    pub fn spawn(
        &self,
        id: String,
        req: SpawnRequest,
        on_data: impl Fn(&[u8]) + Send + 'static,
        on_exit: impl FnOnce(u32) + Send + 'static,
    ) -> Result<(), String> {
        let pair = native_pty_system()
            .openpty(PtySize { rows: req.rows, cols: req.cols, pixel_width: 0, pixel_height: 0 })
            .map_err(|e| e.to_string())?;

        let mut cmd = CommandBuilder::new(&req.command);
        cmd.args(&req.args);
        cmd.cwd(&req.cwd);
        for (k, v) in &req.env {
            cmd.env(k, v);
        }

        let mut child = pair.slave.spawn_command(cmd).map_err(|e| e.to_string())?;
        let killer = child.clone_killer();
        let pid = child.process_id();
        let writer = pair.master.take_writer().map_err(|e| e.to_string())?;
        let mut reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;

        // Registered before the threads start: a shell that dies instantly
        // must find its session to remove.
        self.sessions
            .lock()
            .insert(id.clone(), PtySession { master: pair.master, writer, child_killer: killer, pid });

        // ConPTY only reports EOF on the reader once the pseudoconsole is
        // closed, so waiting for EOF before reaping the child hangs forever.
        // Wait on the child, then drop the session (closing the master), then
        // let the reader drain and report the exit.
        let reader_thread = std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => on_data(&buf[..n]),
                }
            }
        });
        let sessions = self.sessions.clone();
        let exit_id = id.clone();
        std::thread::spawn(move || {
            let code = child.wait().ok().map(|s| s.exit_code()).unwrap_or(0);
            drop(sessions.lock().remove(&exit_id));
            let _ = reader_thread.join();
            on_exit(code);
        });

        Ok(())
    }

    pub fn write(&self, id: &str, data: &[u8]) -> Result<(), String> {
        let mut s = self.sessions.lock();
        let session = s.get_mut(id).ok_or("pty not found")?;
        session.writer.write_all(data).map_err(|e| e.to_string())?;
        session.writer.flush().map_err(|e| e.to_string())
    }

    pub fn resize(&self, id: &str, cols: u16, rows: u16) -> Result<(), String> {
        let s = self.sessions.lock();
        let session = s.get(id).ok_or("pty not found")?;
        session
            .master
            .resize(PtySize { cols, rows, pixel_width: 0, pixel_height: 0 })
            .map_err(|e| e.to_string())
    }

    /// Pid of the session's shell (root of its process tree), for the resource monitor.
    pub fn pid(&self, id: &str) -> Option<u32> {
        self.sessions.lock().get(id).and_then(|s| s.pid)
    }

    pub fn kill(&self, id: &str) {
        if let Some(mut s) = self.sessions.lock().remove(id) {
            kill_tree(s.pid);
            let _ = s.child_killer.kill();
        }
    }

    /// Kill every tracked shell; call on app exit so nothing outlives Dashy.
    pub fn kill_all(&self) {
        for (_, mut s) in self.sessions.lock().drain() {
            kill_tree(s.pid);
            let _ = s.child_killer.kill();
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn spawn_echo_streams_output_and_exits() {
        let reg = PtyRegistry::default();
        let (tx, rx) = mpsc::channel();
        let (dtx, drx) = mpsc::channel();
        reg.spawn(
            "t".into(),
            SpawnRequest {
                command: "cmd".into(),
                args: vec!["/C".into(), "echo dashy-ok".into()],
                cwd: ".".into(),
                env: HashMap::new(),
                cols: 80,
                rows: 24,
            },
            move |b| { let _ = dtx.send(b.to_vec()); },
            move |c| { let _ = tx.send(c); },
        )
        .unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)).unwrap(), 0);
        let out: Vec<u8> = drx.try_iter().flatten().collect();
        assert!(String::from_utf8_lossy(&out).contains("dashy-ok"));
    }
}
