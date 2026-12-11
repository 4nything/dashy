//! Dashy on Slint: sidebar of groups/apps/services, one or more terminal panes
//! per service, group views. Single UI thread owns the `Model`; PTY reader
//! threads only touch a pane's `Arc<Mutex<TermState>>` and ping the UI to redraw.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod dlog;
mod fonts;
mod platform;
mod prefs;
mod term;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dashy_core::config::{self, PersistedApp, PersistedConfig, PersistedGroup, PersistedService, SavedCommand};
use dashy_core::pty::{PtyRegistry, SpawnRequest};
use slint::{ComponentHandle, Model as _, ModelRc, VecModel};

slint::include_modules!();

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Status {
    Stopped = 0,
    Starting = 1,
    Running = 2,
    Stopping = 3,
    Crashed = 4,
}

/// Running > starting > stopping > crashed > stopped.
fn agg(it: impl Iterator<Item = Status>) -> Status {
    let all: Vec<Status> = it.collect();
    for s in [Status::Running, Status::Starting, Status::Stopping, Status::Crashed] {
        if all.contains(&s) {
            return s;
        }
    }
    Status::Stopped
}

struct Shared {
    term: Mutex<term::TermState>,
    /// A redraw is already queued for this pane.
    queued: AtomicBool,
}

struct Pane {
    id: String,
    shared: Arc<Shared>,
    status: Status,
    /// Bumped on every spawn so an old shell's exit can't clobber a new one.
    generation: u64,
    shell_up: bool,
    status_since: Instant,
    stop_since: Option<Instant>,
    restart_after_stop: bool,
    last_cmd: Option<String>,
}

struct Service {
    cfg: PersistedService,
    panes: Vec<Pane>,
    active: usize,
    /// Relative widths of the split panes (same length as `panes`).
    weights: Vec<f32>,
}

struct AppEntry {
    id: String,
    name: String,
    collapsed: bool,
    services: Vec<Service>,
}

struct GroupEntry {
    id: String,
    name: String,
    service_ids: Vec<String>,
    collapsed: bool,
}

#[derive(Clone, PartialEq)]
enum Sel {
    None,
    Service(String),
    Group(String),
}

/// What a sidebar row stands for, parallel to the `rows` model.
#[derive(Clone)]
enum RowRef {
    SectionGroups,
    SectionApps,
    HintGroups,
    HintApps,
    HintService(String),
    Group(String),
    Member(String, String),
    App(String),
    Service(String),
    PaneRow(String, usize),
}

enum Confirm {
    Group(String),
    Service(String),
    App(String),
}

enum Dlg {
    App { edit: Option<String> },
    Service { app: String, edit: Option<String>, saved: Vec<SavedCommand> },
    Group { edit: Option<String>, rows: Vec<Option<String>>, picked: Vec<String> },
    Confirm(Confirm),
}

#[derive(Clone)]
enum MenuAct {
    EditGroup(String),
    DeleteGroup(String),
    AddService(String),
    RenameApp(String),
    DeleteApp(String),
    EditService(String),
    SplitService(String),
    DeleteService(String),
    RemoveMember(String, String),
    MoveApp(String, i32),
    MoveService(String, i32),
    MoveGroup(String, i32),
    MoveMember(String, String, i32),
    AddToGroup(String, String),
    RestartPane(String),
    ClosePane(String, usize),
    RunSaved(String, String),
    Copy(String),
    Paste(String),
}

struct Model {
    apps: Vec<AppEntry>,
    groups: Vec<GroupEntry>,
    sel: Sel,
    /// Pane ids shown in the main area, in on-screen order.
    view: Vec<String>,
    group_focus: usize,
    row_map: Vec<RowRef>,
    dlg: Option<Dlg>,
    menu_acts: Vec<MenuAct>,
    registry: PtyRegistry,
    ui: slint::Weak<App>,
    rows: Rc<VecModel<SidebarRow>>,
    panes_model: Rc<VecModel<PaneView>>,
    menu_model: Rc<VecModel<MenuItem>>,
    saved_model: Rc<VecModel<SavedRow>>,
    picks_model: Rc<VecModel<PickRow>>,
    next_id: u64,
    config_path: PathBuf,
    prefs: prefs::Prefs,
    prefs_path: PathBuf,
}

thread_local! {
    static MODEL: RefCell<Option<Model>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut Model) -> R) -> Option<R> {
    MODEL.with(|m| m.borrow_mut().as_mut().map(f))
}

/// Run on the next event-loop turn. Anything that rebuilds the sidebar/pane
/// items must not run inside one of those items' own event handlers (Slint
/// panics with "Recursion detected").
fn defer(f: impl FnOnce(&mut Model) + 'static) {
    slint::Timer::single_shot(Duration::ZERO, move || {
        with(f);
    });
}

fn config_path() -> PathBuf {
    // Tests and screenshots point this at a scratch copy so they never touch the real config.
    if let Some(p) = std::env::var_os("DASHY_CONFIG") {
        return PathBuf::from(p);
    }
    // Same file the Tauri build reads, so both versions share one config.
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    base.join("com.dashy.app").join("config.json")
}

fn quote(s: &str) -> String {
    if s.contains(' ') { format!("\"{s}\"") } else { s.to_string() }
}

fn command_line(svc: &PersistedService) -> String {
    std::iter::once(svc.command.as_str())
        .chain(svc.args.iter().map(String::as_str))
        .map(quote)
        .collect::<Vec<_>>()
        .join(" ")
}

/// `npm run "my script"` -> ["npm", "run", "my script"].
fn split_command(line: &str) -> Vec<String> {
    let (mut out, mut cur, mut in_q, mut has) = (vec![], String::new(), false, false);
    for c in line.chars() {
        match c {
            '"' => {
                in_q = !in_q;
                has = true;
            }
            c if c.is_whitespace() && !in_q => {
                if has {
                    out.push(std::mem::take(&mut cur));
                    has = false;
                }
            }
            c => {
                cur.push(c);
                has = true;
            }
        }
    }
    if has {
        out.push(cur);
    }
    out
}

fn move_item<T>(v: &mut [T], i: usize, dir: i32) {
    let j = i as i32 + dir;
    if j >= 0 && (j as usize) < v.len() {
        v.swap(i, j as usize);
    }
}

fn move_by<T>(v: &mut Vec<T>, i: usize, steps: i32) {
    let j = (i as i32 + steps).clamp(0, v.len() as i32 - 1) as usize;
    let x = v.remove(i);
    v.insert(j, x);
}

fn is_running(s: Status) -> bool {
    s == Status::Running
}

fn is_idle(s: Status) -> bool {
    matches!(s, Status::Stopped | Status::Crashed)
}

impl Model {
    fn new_id(&mut self) -> String {
        self.next_id += 1;
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        format!("{t:x}-{:x}", SEQ.fetch_add(1, Ordering::Relaxed))
    }

    fn new_pane(&mut self) -> Pane {
        self.next_id += 1;
        Pane {
            id: format!("p{}", self.next_id),
            shared: Arc::new(Shared {
                term: Mutex::new(term::TermState::new(self.registry.clone())),
                queued: AtomicBool::new(false),
            }),
            status: Status::Stopped,
            generation: 0,
            shell_up: false,
            status_since: Instant::now(),
            stop_since: None,
            restart_after_stop: false,
            last_cmd: None,
        }
    }

    fn make_service(&mut self, cfg: PersistedService) -> Service {
        let pane = self.new_pane();
        Service { cfg, panes: vec![pane], active: 0, weights: vec![1.0] }
    }

    // ── lookups ───────────────────────────────────────────────────────────

    fn svc(&self, id: &str) -> Option<&Service> {
        self.apps.iter().flat_map(|a| a.services.iter()).find(|s| s.cfg.id == id)
    }

    fn svc_mut(&mut self, id: &str) -> Option<&mut Service> {
        self.apps.iter_mut().flat_map(|a| a.services.iter_mut()).find(|s| s.cfg.id == id)
    }

    fn svc_of_pane(&self, pane_id: &str) -> Option<&Service> {
        self.apps.iter().flat_map(|a| a.services.iter()).find(|s| s.panes.iter().any(|p| p.id == pane_id))
    }

    fn find_pane(&mut self, pane_id: &str) -> Option<&mut Pane> {
        self.apps
            .iter_mut()
            .flat_map(|a| a.services.iter_mut())
            .flat_map(|s| s.panes.iter_mut())
            .find(|p| p.id == pane_id)
    }

    fn service_status(svc: &Service) -> Status {
        agg(svc.panes.iter().map(|p| p.status))
    }

    fn status_of(&self, sid: &str) -> Status {
        self.svc(sid).map(Self::service_status).unwrap_or(Status::Stopped)
    }

    fn selected_service_id(&self) -> Option<String> {
        match &self.sel {
            Sel::Service(id) => Some(id.clone()),
            _ => None,
        }
    }

    fn group(&self, id: &str) -> Option<&GroupEntry> {
        self.groups.iter().find(|g| g.id == id)
    }

    fn members(&self, gid: &str) -> Vec<String> {
        self.group(gid)
            .map(|g| g.service_ids.iter().filter(|s| self.svc(s).is_some()).cloned().collect())
            .unwrap_or_default()
    }

    fn active_pane_id(&self) -> Option<String> {
        match &self.sel {
            Sel::Service(id) => {
                let s = self.svc(id)?;
                s.panes.get(s.active).map(|p| p.id.clone())
            }
            Sel::Group(_) => self.view.get(self.group_focus).cloned(),
            Sel::None => None,
        }
    }

    fn pane_id_at(&self, i: usize) -> Option<String> {
        self.view.get(i).cloned()
    }

    fn pty_id_of(&mut self, pane_id: &str) -> Option<String> {
        self.find_pane(pane_id).filter(|p| p.shell_up).map(|p| format!("{}-{}", p.id, p.generation))
    }

    // ── persistence ───────────────────────────────────────────────────────

    fn save(&self) {
        let cfg = PersistedConfig {
            apps: self
                .apps
                .iter()
                .map(|a| PersistedApp {
                    id: a.id.clone(),
                    name: a.name.clone(),
                    collapsed: a.collapsed,
                    services: a.services.iter().map(|s| s.cfg.clone()).collect(),
                })
                .collect(),
            groups: self
                .groups
                .iter()
                .map(|g| PersistedGroup {
                    id: g.id.clone(),
                    name: g.name.clone(),
                    service_ids: g.service_ids.clone(),
                    collapsed: g.collapsed,
                })
                .collect(),
        };
        if let Err(e) = config::save(&self.config_path, &cfg) {
            eprintln!("config save: {e}");
        }
    }

    // ── shells ────────────────────────────────────────────────────────────

    /// Spawn the pane's shell if it isn't up. Output arrives on a reader thread.
    fn ensure_shell(&mut self, pane_id: &str, cwd: String, env: HashMap<String, String>) {
        let registry = self.registry.clone();
        let Some(pane) = self.find_pane(pane_id) else { return };
        if pane.shell_up {
            return;
        }
        pane.generation += 1;
        let gen = pane.generation;
        let pty_id = format!("{}-{}", pane.id, gen);
        let (cols, rows) = {
            let t = pane.shared.term.lock().unwrap();
            (t.cols() as u16, t.rows() as u16)
        };
        pane.shared.term.lock().unwrap().set_pty_id(&pty_id);
        let (data_shared, exit_pane) = (pane.shared.clone(), pane.id.clone());
        let ui_pane = pane.id.clone();
        let spawned = registry.spawn(
            pty_id,
            SpawnRequest { command: "cmd".into(), args: vec![], cwd, env, cols, rows },
            move |bytes| {
                data_shared.term.lock().unwrap().feed(bytes);
                if !data_shared.queued.swap(true, Ordering::AcqRel) {
                    let (shared, id) = (data_shared.clone(), ui_pane.clone());
                    let _ = slint::invoke_from_event_loop(move || {
                        shared.queued.store(false, Ordering::Release);
                        with(|m| m.redraw_pane(&id));
                    });
                }
            },
            move |code| {
                let _ = slint::invoke_from_event_loop(move || {
                    with(|m| m.on_exit(&exit_pane, gen, code));
                });
            },
        );
        match spawned {
            Ok(()) => {
                pane.shell_up = true;
            }
            Err(e) => {
                eprintln!("spawn failed: {e}");
                pane.status = Status::Crashed;
            }
        }
    }

    fn ensure_for_pane(&mut self, pane_id: &str) {
        let cfg = self.svc_of_pane(pane_id).map(|s| s.cfg.clone());
        if let Some(cfg) = cfg {
            self.ensure_shell(pane_id, cfg.cwd, cfg.env);
        }
    }

    fn on_exit(&mut self, pane_id: &str, gen: u64, code: u32) {
        if let Some(p) = self.find_pane(pane_id) {
            if p.generation != gen {
                return; // a killed shell reporting in late
            }
            p.shell_up = false;
            p.status = if code == 0 { Status::Stopped } else { Status::Crashed };
            p.status_since = Instant::now();
        }
        self.sync_ui();
    }

    fn write(&mut self, pane_id: &str, data: &[u8]) {
        if let Some(id) = self.pty_id_of(pane_id) {
            let _ = self.registry.write(&id, data);
        }
    }

    fn start_pane(&mut self, pane_id: &str, line: Option<String>) {
        let Some(svc) = self.svc_of_pane(pane_id) else { return };
        let cfg = svc.cfg.clone();
        let line = line.unwrap_or_else(|| command_line(&cfg));
        if line.trim().is_empty() {
            return;
        }
        if let Some(p) = self.find_pane(pane_id) {
            if matches!(p.status, Status::Starting | Status::Stopping) {
                return;
            }
            p.status = Status::Starting;
            p.status_since = Instant::now();
            p.last_cmd = Some(line.clone());
        }
        self.ensure_shell(pane_id, cfg.cwd.clone(), cfg.env.clone());
        self.write(pane_id, format!("{line}\r").as_bytes());
        self.sync_ui();
    }

    fn stop_pane(&mut self, pane_id: &str) {
        let busy = self.find_pane(pane_id).is_some_and(|p| p.shell_up && !p.shared.term.lock().unwrap().at_prompt());
        let Some(p) = self.find_pane(pane_id) else { return };
        if !busy {
            p.status = Status::Stopped;
            self.sync_ui();
            return;
        }
        p.status = Status::Stopping;
        p.stop_since = Some(Instant::now());
        p.shared.term.lock().unwrap().begin_stop_window();
        self.write(pane_id, b"\x03");
        self.sync_ui();
    }

    /// Restart the pane's last command (stopping first when busy).
    fn restart_pane(&mut self, pane_id: &str) {
        let busy = self.find_pane(pane_id).is_some_and(|p| p.shell_up && !p.shared.term.lock().unwrap().at_prompt());
        if busy {
            if let Some(p) = self.find_pane(pane_id) {
                p.restart_after_stop = true;
            }
            self.stop_pane(pane_id);
        } else {
            let last = self.find_pane(pane_id).and_then(|p| p.last_cmd.clone());
            self.start_pane(pane_id, last);
        }
    }

    /// Ctrl+C didn't bring the prompt back (cargo/wrappers on Windows never
    /// let it): Stop has to mean stop, so kill the shell and its whole tree.
    fn force_kill(&mut self, pane_id: &str) {
        if let Some(id) = self.pty_id_of(pane_id) {
            self.registry.kill(&id);
        }
        if let Some(p) = self.find_pane(pane_id) {
            p.shell_up = false;
            p.generation += 1; // invalidate the dying shell's exit event
            p.status = Status::Stopped;
            p.status_since = Instant::now();
        }
    }

    // ── service / group level actions ─────────────────────────────────────

    fn ensure_pane(&mut self, sid: &str) {
        if self.svc(sid).is_some_and(|s| s.panes.is_empty()) {
            let pane = self.new_pane();
            if let Some(s) = self.svc_mut(sid) {
                s.panes.push(pane);
                s.weights = vec![1.0];
                s.active = 0;
            }
        }
    }

    fn start_service(&mut self, sid: &str, line: Option<String>) {
        self.ensure_pane(sid);
        let Some(s) = self.svc(sid) else { return };
        let Some(p) = s.panes.get(s.active) else { return };
        let id = p.id.clone();
        self.start_pane(&id, line);
    }

    fn stop_service(&mut self, sid: &str) {
        let ids: Vec<String> =
            self.svc(sid).map(|s| s.panes.iter().filter(|p| !is_idle(p.status)).map(|p| p.id.clone()).collect()).unwrap_or_default();
        for id in ids {
            self.stop_pane(&id);
        }
    }

    fn start_group(&mut self, gid: &str) {
        for sid in self.members(gid) {
            if !matches!(self.status_of(&sid), Status::Running | Status::Starting) {
                self.start_service(&sid, None);
            }
        }
    }

    fn stop_group(&mut self, gid: &str) {
        for sid in self.members(gid) {
            if is_running(self.status_of(&sid)) {
                self.stop_service(&sid);
            }
        }
    }

    fn start_app_idle(&mut self, aid: &str) {
        let ids: Vec<String> = self
            .apps
            .iter()
            .find(|a| a.id == aid)
            .map(|a| a.services.iter().filter(|s| !is_running(Self::service_status(s))).map(|s| s.cfg.id.clone()).collect())
            .unwrap_or_default();
        for sid in ids {
            self.start_service(&sid, None);
        }
    }

    fn stop_app_running(&mut self, aid: &str) {
        let ids: Vec<String> = self
            .apps
            .iter()
            .find(|a| a.id == aid)
            .map(|a| a.services.iter().filter(|s| is_running(Self::service_status(s))).map(|s| s.cfg.id.clone()).collect())
            .unwrap_or_default();
        for sid in ids {
            self.stop_service(&sid);
        }
    }

    fn toggle_service(&mut self, sid: &str) {
        if is_running(self.status_of(sid)) {
            self.stop_service(sid);
        } else {
            self.start_service(sid, None);
        }
    }

    fn add_pane(&mut self, sid: &str) {
        let pane = self.new_pane();
        if let Some(s) = self.svc_mut(sid) {
            s.panes.push(pane);
            s.active = s.panes.len() - 1;
            s.weights = vec![1.0; s.panes.len()];
        }
        self.sync_ui();
    }

    fn close_pane(&mut self, sid: &str, idx: usize) {
        let Some(id) = self.svc(sid).and_then(|s| s.panes.get(idx)).map(|p| p.id.clone()) else { return };
        self.force_kill(&id);
        let fresh = self.new_pane();
        if let Some(s) = self.svc_mut(sid) {
            s.panes.remove(idx);
            if idx < s.weights.len() {
                s.weights.remove(idx);
            }
            if s.panes.is_empty() {
                s.panes.push(fresh);
                s.weights = vec![1.0];
                s.active = 0;
            } else if s.active > idx {
                s.active -= 1;
            } else if s.active >= s.panes.len() {
                s.active = s.panes.len() - 1;
            }
        }
        self.sync_ui();
    }

    fn select_service(&mut self, sid: &str) {
        self.ensure_pane(sid);
        self.sel = Sel::Service(sid.to_string());
        self.sync_ui();
    }

    fn select_group(&mut self, gid: &str) {
        for sid in self.members(gid) {
            self.ensure_pane(&sid);
        }
        self.sel = Sel::Group(gid.to_string());
        self.group_focus = 0;
        self.sync_ui();
    }

    fn kill_service_panes(&mut self, sid: &str) {
        let ids: Vec<String> = self.svc(sid).map(|s| s.panes.iter().map(|p| p.id.clone()).collect()).unwrap_or_default();
        for id in ids {
            self.force_kill(&id);
        }
    }

    fn remove_service(&mut self, sid: &str) {
        self.kill_service_panes(sid);
        for a in &mut self.apps {
            a.services.retain(|s| s.cfg.id != sid);
        }
        for g in &mut self.groups {
            g.service_ids.retain(|s| s != sid);
        }
        if self.sel == Sel::Service(sid.to_string()) {
            self.sel = Sel::None;
        }
    }

    fn remove_app(&mut self, aid: &str) {
        let ids: Vec<String> =
            self.apps.iter().find(|a| a.id == aid).map(|a| a.services.iter().map(|s| s.cfg.id.clone()).collect()).unwrap_or_default();
        for sid in ids {
            self.remove_service(&sid);
        }
        self.apps.retain(|a| a.id != aid);
    }

    // ── observed activity -> status ───────────────────────────────────────

    fn tick(&mut self) {
        let mut restarts = vec![];
        let mut kills = vec![];
        let mut changed = false;
        for app in &mut self.apps {
            for svc in &mut app.services {
                for p in &mut svc.panes {
                    if !p.shell_up {
                        continue;
                    }
                    let (quiet, at_prompt) = {
                        let t = p.shared.term.lock().unwrap();
                        (t.last_output.elapsed() >= Duration::from_millis(130), t.at_prompt())
                    };
                    let old = p.status;
                    match p.status {
                        Status::Stopping => {
                            if quiet && at_prompt {
                                p.status = Status::Stopped;
                                if p.restart_after_stop {
                                    p.restart_after_stop = false;
                                    restarts.push(p.id.clone());
                                }
                            } else if p.stop_since.is_some_and(|t| t.elapsed() > Duration::from_secs(8)) {
                                kills.push(p.id.clone());
                            }
                        }
                        Status::Starting => {
                            if p.status_since.elapsed() > Duration::from_millis(1200) {
                                p.status = if at_prompt { Status::Stopped } else { Status::Running };
                            } else if !at_prompt && quiet {
                                p.status = Status::Running;
                            }
                        }
                        _ => {
                            if quiet {
                                p.status = if at_prompt { Status::Stopped } else { Status::Running };
                            } else if !at_prompt {
                                p.status = Status::Running;
                            }
                        }
                    }
                    if p.status != old {
                        p.status_since = Instant::now();
                        changed = true;
                    }
                }
            }
        }
        for id in kills {
            self.force_kill(&id);
            changed = true;
            if self.find_pane(&id).is_some_and(|p| p.restart_after_stop) {
                if let Some(p) = self.find_pane(&id) {
                    p.restart_after_stop = false;
                }
                restarts.push(id);
            }
        }
        for id in restarts {
            let last = self.find_pane(&id).and_then(|p| p.last_cmd.clone());
            self.start_pane(&id, last);
        }
        if changed {
            self.sync_ui();
        }
    }

    // ── UI sync ───────────────────────────────────────────────────────────

    fn proc_name(p: &Pane) -> String {
        p.last_cmd
            .as_deref()
            .and_then(|c| c.split_whitespace().next())
            .map(|t| t.trim_matches('"').to_string())
            .unwrap_or_else(|| "cmd".into())
    }

    fn sync_ui(&mut self) {
        let Some(ui) = self.ui.upgrade() else { return };
        // Every terminal gets its shell up front (never-spawned panes only, so an exited shell isn't revived).
        let fresh: Vec<String> = self
            .apps
            .iter()
            .flat_map(|a| a.services.iter())
            .flat_map(|s| s.panes.iter())
            .filter(|p| p.generation == 0 && !p.shell_up)
            .map(|p| p.id.clone())
            .collect();
        for id in fresh {
            self.ensure_for_pane(&id);
        }
        let mut rows: Vec<SidebarRow> = vec![];
        let mut map: Vec<RowRef> = vec![];
        let blank = SidebarRow {
            kind: 0,
            text: "".into(),
            detail: "".into(),
            status: 0,
            selected: false,
            collapsed: false,
            can_a: false,
            can_b: false,
            running: false,
        };

        // Groups
        rows.push(SidebarRow { kind: 3, text: "GROUPS".into(), ..blank.clone() });
        map.push(RowRef::SectionGroups);
        if self.groups.is_empty() {
            rows.push(SidebarRow { kind: 6, text: "Run several services side by side".into(), ..blank.clone() });
            map.push(RowRef::HintGroups);
        }
        for g in &self.groups {
            let members: Vec<&Service> = g.service_ids.iter().filter_map(|id| self.svc(id)).collect();
            let st = agg(members.iter().map(|s| Self::service_status(s)));
            let running = members.iter().filter(|s| is_running(Self::service_status(s))).count();
            rows.push(SidebarRow {
                kind: 4,
                text: g.name.clone().into(),
                detail: format!("{running}/{}", members.len()).into(),
                status: st as i32,
                selected: self.sel == Sel::Group(g.id.clone()),
                collapsed: g.collapsed,
                can_a: members.iter().any(|s| !is_running(Self::service_status(s))),
                can_b: running > 0,
                ..blank.clone()
            });
            map.push(RowRef::Group(g.id.clone()));
            if !g.collapsed {
                for s in &members {
                    let st = Self::service_status(s);
                    rows.push(SidebarRow {
                        kind: 5,
                        text: s.cfg.name.clone().into(),
                        status: st as i32,
                        selected: self.sel == Sel::Service(s.cfg.id.clone()),
                        running: is_running(st),
                        ..blank.clone()
                    });
                    map.push(RowRef::Member(g.id.clone(), s.cfg.id.clone()));
                }
            }
        }

        // Apps
        rows.push(SidebarRow { kind: 3, text: "APPS".into(), ..blank.clone() });
        map.push(RowRef::SectionApps);
        if self.apps.is_empty() {
            rows.push(SidebarRow { kind: 6, text: "No apps yet — create your first app →".into(), ..blank.clone() });
            map.push(RowRef::HintApps);
        }
        for a in &self.apps {
            let idle = a.services.iter().filter(|s| !is_running(Self::service_status(s))).count();
            let running = a.services.len() - idle;
            rows.push(SidebarRow {
                kind: 0,
                text: a.name.to_uppercase().into(),
                collapsed: a.collapsed,
                can_a: idle > 0,
                can_b: running > 0,
                ..blank.clone()
            });
            map.push(RowRef::App(a.id.clone()));
            if a.collapsed {
                continue;
            }
            if a.services.is_empty() {
                rows.push(SidebarRow { kind: 6, text: "no services — click to add".into(), ..blank.clone() });
                map.push(RowRef::HintService(a.id.clone()));
            }
            for s in &a.services {
                let st = Self::service_status(s);
                let split = s.panes.len() > 1;
                let selected_svc = self.sel == Sel::Service(s.cfg.id.clone());
                rows.push(SidebarRow {
                    kind: 1,
                    text: s.cfg.name.clone().into(),
                    detail: if split { format!("{}", s.panes.len()).into() } else { "".into() },
                    status: st as i32,
                    selected: selected_svc && !split,
                    running: is_running(st),
                    ..blank.clone()
                });
                map.push(RowRef::Service(s.cfg.id.clone()));
                if split {
                    for (i, p) in s.panes.iter().enumerate() {
                        rows.push(SidebarRow {
                            kind: 2,
                            text: format!("{}: {}", i + 1, Self::proc_name(p)).into(),
                            status: p.status as i32,
                            selected: selected_svc && s.active == i,
                            running: is_running(p.status),
                            ..blank.clone()
                        });
                        map.push(RowRef::PaneRow(s.cfg.id.clone(), i));
                    }
                }
            }
        }
        self.rows.set_vec(rows);
        self.row_map = map;

        // Main area
        let scale = ui.window().scale_factor();
        ui.set_scale(scale);
        let mut views: Vec<PaneView> = vec![];
        let mut view_ids: Vec<String> = vec![];
        match self.sel.clone() {
            Sel::Service(sid) if self.svc(&sid).is_some() => {
                let s = self.svc(&sid).unwrap();
                ui.set_has_view(true);
                ui.set_is_group(false);
                ui.set_svc_name(s.cfg.name.clone().into());
                ui.set_svc_info(format!("{}  ·  {}", command_line(&s.cfg), s.cfg.cwd).into());
                ui.set_svc_extra("".into());
                ui.set_svc_status(Self::service_status(s) as i32);
                ui.set_has_saved(!s.cfg.saved_commands.is_empty());
                ui.set_tile_header(s.panes.len() > 1);
                ui.set_view_cols(s.panes.len().max(1) as i32);
                let n = s.panes.len();
                let ws: Vec<f32> = if s.weights.len() == n { s.weights.clone() } else { vec![1.0; n] };
                let sum: f32 = ws.iter().sum::<f32>().max(0.0001);
                let mut cum = 0.0;
                for (i, p) in s.panes.iter().enumerate() {
                    let (fx, fw) = (cum / sum, ws[i] / sum);
                    cum += ws[i];
                    let (frame, cell) = {
                        let mut t = p.shared.term.lock().unwrap();
                        (t.render(scale), t.cell_px())
                    };
                    views.push(PaneView {
                        fx,
                        fw,
                        title: format!("{}: {}", i + 1, Self::proc_name(p)).into(),
                        sub: p.last_cmd.clone().unwrap_or_default().into(),
                        status: p.status as i32,
                        active: i == s.active,
                        running: is_running(p.status),
                        frame: slint::Image::from_rgba8(frame),
                        cw: cell.0,
                        ch: cell.1,
                    });
                    view_ids.push(p.id.clone());
                }
            }
            Sel::Group(gid) if self.group(&gid).is_some() => {
                let g = self.group(&gid).unwrap();
                let members: Vec<&Service> = g.service_ids.iter().filter_map(|id| self.svc(id)).collect();
                let running = members.iter().filter(|s| is_running(Self::service_status(s))).count();
                ui.set_has_view(true);
                ui.set_is_group(true);
                ui.set_svc_name(g.name.clone().into());
                ui.set_svc_info("".into());
                ui.set_svc_extra(format!("{running}/{} running", members.len()).into());
                ui.set_svc_status(agg(members.iter().map(|s| Self::service_status(s))) as i32);
                ui.set_can_start_all(members.iter().any(|s| !is_running(Self::service_status(s))));
                ui.set_can_stop_all(running > 0);
                ui.set_tile_header(true);
                let n = members.len().max(1);
                let layout = self.prefs.group_layouts.get(&gid).copied().unwrap_or(0);
                ui.set_group_layout(layout);
                ui.set_view_cols(match layout {
                    1 => n as i32,
                    2 => 1,
                    _ => (n as f32).sqrt().ceil() as i32,
                });
                for (i, s) in members.iter().enumerate() {
                    let Some(p) = s.panes.get(s.active).or(s.panes.first()) else { continue };
                    let (frame, cell) = {
                        let mut t = p.shared.term.lock().unwrap();
                        (t.render(scale), t.cell_px())
                    };
                    views.push(PaneView {
                        fx: 0.0,
                        fw: 1.0,
                        title: s.cfg.name.clone().into(),
                        sub: command_line(&s.cfg).into(),
                        status: p.status as i32,
                        active: i == self.group_focus,
                        running: is_running(p.status),
                        frame: slint::Image::from_rgba8(frame),
                        cw: cell.0,
                        ch: cell.1,
                    });
                    view_ids.push(p.id.clone());
                }
            }
            _ => {
                ui.set_has_view(false);
                ui.set_is_group(false);
                ui.set_tile_header(false);
            }
        }
        self.view = view_ids;
        self.panes_model.set_vec(views);
    }

    fn redraw_pane(&mut self, pane_id: &str) {
        let Some(ui) = self.ui.upgrade() else { return };
        let scale = ui.window().scale_factor();
        let Some(i) = self.view.iter().position(|p| p == pane_id) else { return };
        let Some((img, cell)) = self.find_pane(pane_id).map(|p| {
            let mut t = p.shared.term.lock().unwrap();
            (t.render(scale), t.cell_px())
        }) else {
            return;
        };
        if let Some(mut row) = self.panes_model.row_data(i) {
            row.frame = slint::Image::from_rgba8(img);
            (row.cw, row.ch) = cell;
            self.panes_model.set_row_data(i, row);
        }
    }

    // ── sidebar interaction ───────────────────────────────────────────────

    fn row(&self, i: usize) -> Option<RowRef> {
        self.row_map.get(i).cloned()
    }

    /// Drag a row up/down: one step per ~32px, within its own list.
    fn row_dragged(&mut self, i: usize, dy: f32) {
        let steps = (dy / 32.0).round() as i32;
        if steps == 0 {
            return;
        }
        match self.row(i) {
            Some(RowRef::App(id)) => {
                if let Some(k) = self.apps.iter().position(|a| a.id == id) {
                    move_by(&mut self.apps, k, steps);
                }
            }
            Some(RowRef::Group(id)) => {
                if let Some(k) = self.groups.iter().position(|a| a.id == id) {
                    move_by(&mut self.groups, k, steps);
                }
            }
            Some(RowRef::Service(id)) => {
                for a in &mut self.apps {
                    if let Some(k) = a.services.iter().position(|s| s.cfg.id == id) {
                        move_by(&mut a.services, k, steps);
                    }
                }
            }
            Some(RowRef::Member(g, s)) => {
                if let Some(g) = self.groups.iter_mut().find(|x| x.id == g) {
                    if let Some(k) = g.service_ids.iter().position(|x| *x == s) {
                        move_by(&mut g.service_ids, k, steps);
                    }
                }
            }
            _ => return,
        }
        self.save();
        self.sync_ui();
    }

    fn row_clicked(&mut self, i: usize) {
        match self.row(i) {
            Some(RowRef::HintGroups) => self.open_group_dialog(None),
            Some(RowRef::HintApps) => self.open_app_dialog(None),
            Some(RowRef::HintService(aid)) => self.open_service_dialog(&aid, None),
            Some(RowRef::Group(gid)) => {
                if self.sel == Sel::Group(gid.clone()) {
                    if let Some(g) = self.groups.iter_mut().find(|g| g.id == gid) {
                        g.collapsed = !g.collapsed;
                    }
                    self.save();
                    self.sync_ui();
                } else {
                    self.select_group(&gid);
                }
            }
            Some(RowRef::Member(_, sid)) | Some(RowRef::Service(sid)) => self.select_service(&sid),
            Some(RowRef::PaneRow(sid, idx)) => {
                if let Some(s) = self.svc_mut(&sid) {
                    s.active = idx.min(s.panes.len().saturating_sub(1));
                }
                self.select_service(&sid);
            }
            Some(RowRef::App(aid)) => {
                if let Some(a) = self.apps.iter_mut().find(|a| a.id == aid) {
                    a.collapsed = !a.collapsed;
                }
                self.save();
                self.sync_ui();
            }
            _ => {}
        }
    }

    fn row_a(&mut self, i: usize) {
        match self.row(i) {
            Some(RowRef::Group(gid)) => self.start_group(&gid),
            Some(RowRef::App(aid)) => self.start_app_idle(&aid),
            Some(RowRef::Service(sid)) | Some(RowRef::Member(_, sid)) => self.toggle_service(&sid),
            Some(RowRef::PaneRow(sid, idx)) => {
                if let Some(id) = self.svc(&sid).and_then(|s| s.panes.get(idx)).map(|p| p.id.clone()) {
                    let running = self.find_pane(&id).is_some_and(|p| is_running(p.status));
                    if running {
                        self.stop_pane(&id);
                    } else {
                        self.start_pane(&id, None);
                    }
                }
            }
            _ => {}
        }
    }

    fn row_b(&mut self, i: usize) {
        match self.row(i) {
            Some(RowRef::Group(gid)) => self.stop_group(&gid),
            Some(RowRef::App(aid)) => self.stop_app_running(&aid),
            Some(RowRef::Service(sid)) => {
                self.sel = Sel::Service(sid.clone());
                self.add_pane(&sid);
            }
            Some(RowRef::PaneRow(sid, idx)) => {
                if let Some(id) = self.svc(&sid).and_then(|s| s.panes.get(idx)).map(|p| p.id.clone()) {
                    self.restart_pane(&id);
                }
            }
            _ => {}
        }
    }

    fn row_c(&mut self, i: usize) {
        match self.row(i) {
            Some(RowRef::SectionGroups) => self.open_group_dialog(None),
            Some(RowRef::SectionApps) => self.open_app_dialog(None),
            Some(RowRef::App(aid)) => self.open_service_dialog(&aid, None),
            _ => {}
        }
    }

    fn row_d(&mut self, i: usize) {
        match self.row(i) {
            Some(RowRef::Member(gid, sid)) => {
                if let Some(g) = self.groups.iter_mut().find(|g| g.id == gid) {
                    g.service_ids.retain(|s| *s != sid);
                }
                self.save();
                self.sync_ui();
            }
            Some(RowRef::PaneRow(sid, idx)) => self.close_pane(&sid, idx),
            _ => {}
        }
    }

    // ── menus ─────────────────────────────────────────────────────────────

    fn open_menu(&mut self, x: f32, y: f32, items: Vec<(String, String, bool, MenuAct)>) {
        dlog::line("menu open");
        let Some(ui) = self.ui.upgrade() else { return };
        if items.is_empty() {
            return;
        }
        self.menu_model.set_vec(
            items
                .iter()
                .map(|(t, h, d, _)| MenuItem { text: t.clone().into(), hint: h.clone().into(), danger: *d })
                .collect::<Vec<_>>(),
        );
        self.menu_acts = items.into_iter().map(|i| i.3).collect();
        ui.set_menu_x(x);
        ui.set_menu_y(y);
        ui.set_menu_open(true);
    }

    fn close_menu(&mut self) {
        dlog::line("menu close");
        if let Some(ui) = self.ui.upgrade() {
            ui.set_menu_open(false);
            ui.invoke_focus_main();
        }
    }

    fn row_menu(&mut self, i: usize, x: f32, y: f32) {
        let it = |t: &str, d: bool, a: MenuAct| (t.to_string(), String::new(), d, a);
        let items = match self.row(i) {
            Some(RowRef::Group(gid)) => vec![
                it("Edit group…", false, MenuAct::EditGroup(gid.clone())),
                it("Move up", false, MenuAct::MoveGroup(gid.clone(), -1)),
                it("Move down", false, MenuAct::MoveGroup(gid.clone(), 1)),
                it("Delete group…", true, MenuAct::DeleteGroup(gid)),
            ],
            Some(RowRef::App(aid)) => vec![
                it("Add service…", false, MenuAct::AddService(aid.clone())),
                it("Rename…", false, MenuAct::RenameApp(aid.clone())),
                it("Move up", false, MenuAct::MoveApp(aid.clone(), -1)),
                it("Move down", false, MenuAct::MoveApp(aid.clone(), 1)),
                it("Delete app…", true, MenuAct::DeleteApp(aid)),
            ],
            Some(RowRef::Service(sid)) => {
                let mut v = vec![
                    it("Edit…", false, MenuAct::EditService(sid.clone())),
                    it("Split terminal", false, MenuAct::SplitService(sid.clone())),
                    it("Move up", false, MenuAct::MoveService(sid.clone(), -1)),
                    it("Move down", false, MenuAct::MoveService(sid.clone(), 1)),
                ];
                for g in &self.groups {
                    if !g.service_ids.contains(&sid) {
                        v.push(it(&format!("Add to group: {}", g.name), false, MenuAct::AddToGroup(sid.clone(), g.id.clone())));
                    }
                }
                v.push(it("Delete", true, MenuAct::DeleteService(sid)));
                v
            }
            Some(RowRef::Member(gid, sid)) => vec![
                it("Edit…", false, MenuAct::EditService(sid.clone())),
                it("Split terminal", false, MenuAct::SplitService(sid.clone())),
                it("Move up", false, MenuAct::MoveMember(gid.clone(), sid.clone(), -1)),
                it("Move down", false, MenuAct::MoveMember(gid.clone(), sid.clone(), 1)),
                it("Remove from group", false, MenuAct::RemoveMember(gid, sid)),
            ],
            Some(RowRef::PaneRow(sid, idx)) => {
                let pid = self.svc(&sid).and_then(|s| s.panes.get(idx)).map(|p| p.id.clone()).unwrap_or_default();
                vec![it("Restart", false, MenuAct::RestartPane(pid)), it("Close terminal", true, MenuAct::ClosePane(sid, idx))]
            }
            _ => vec![],
        };
        self.open_menu(x, y, items);
    }

    fn start_menu(&mut self, x: f32, y: f32) {
        let Some(sid) = self.selected_service_id() else { return };
        let items = self
            .svc(&sid)
            .map(|s| {
                s.cfg
                    .saved_commands
                    .iter()
                    .map(|c| {
                        let (t, h) = if c.label.trim().is_empty() { (c.command.clone(), String::new()) } else { (c.label.clone(), c.command.clone()) };
                        (t, h, false, MenuAct::RunSaved(sid.clone(), c.command.clone()))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        self.open_menu(x, y, items);
    }

    fn pane_menu(&mut self, i: usize, x: f32, y: f32) {
        let Some(pid) = self.pane_id_at(i) else { return };
        let has_sel = self.find_pane(&pid).is_some_and(|p| p.shared.term.lock().unwrap().selected_text().is_some());
        let mut items = vec![];
        if has_sel {
            items.push(("Copy".to_string(), "Ctrl+C".to_string(), false, MenuAct::Copy(pid.clone())));
        }
        items.push(("Paste".to_string(), "Ctrl+V".to_string(), false, MenuAct::Paste(pid)));
        self.open_menu(x, y, items);
    }

    fn menu_picked(&mut self, i: usize) {
        let Some(act) = self.menu_acts.get(i).cloned() else { return };
        self.close_menu();
        match act {
            MenuAct::EditGroup(g) => self.open_group_dialog(Some(g)),
            MenuAct::DeleteGroup(g) => {
                let name = self.group(&g).map(|g| g.name.clone()).unwrap_or_default();
                self.open_confirm(
                    Confirm::Group(g),
                    "Delete group?",
                    format!("\"{name}\" will be removed. The services stay where they are — only the grouping is deleted."),
                );
            }
            MenuAct::AddService(a) => self.open_service_dialog(&a, None),
            MenuAct::RenameApp(a) => self.open_app_dialog(Some(a)),
            MenuAct::DeleteApp(a) => {
                let (name, n) = self.apps.iter().find(|x| x.id == a).map(|x| (x.name.clone(), x.services.len())).unwrap_or_default();
                self.open_confirm(
                    Confirm::App(a),
                    "Delete app?",
                    format!(
                        "\"{name}\" and its {n} service{} will be removed. Running processes will be killed first. This can't be undone.",
                        if n == 1 { "" } else { "s" }
                    ),
                );
            }
            MenuAct::EditService(s) => {
                let app = self.apps.iter().find(|a| a.services.iter().any(|x| x.cfg.id == s)).map(|a| a.id.clone());
                if let Some(app) = app {
                    self.open_service_dialog(&app, Some(s));
                }
            }
            MenuAct::SplitService(s) => {
                self.sel = Sel::Service(s.clone());
                self.add_pane(&s);
            }
            MenuAct::DeleteService(s) => {
                let name = self.svc(&s).map(|x| x.cfg.name.clone()).unwrap_or_default();
                self.open_confirm(
                    Confirm::Service(s),
                    "Delete service?",
                    format!("\"{name}\" will be removed. Its terminals will be killed first. This can't be undone."),
                );
            }
            MenuAct::RemoveMember(g, s) => {
                if let Some(g) = self.groups.iter_mut().find(|x| x.id == g) {
                    g.service_ids.retain(|x| *x != s);
                }
                self.save();
                self.sync_ui();
            }
            MenuAct::MoveApp(id, d) => {
                if let Some(i) = self.apps.iter().position(|a| a.id == id) {
                    move_item(&mut self.apps, i, d);
                }
                self.save();
                self.sync_ui();
            }
            MenuAct::MoveGroup(id, d) => {
                if let Some(i) = self.groups.iter().position(|a| a.id == id) {
                    move_item(&mut self.groups, i, d);
                }
                self.save();
                self.sync_ui();
            }
            MenuAct::MoveService(id, d) => {
                for a in &mut self.apps {
                    if let Some(i) = a.services.iter().position(|s| s.cfg.id == id) {
                        move_item(&mut a.services, i, d);
                    }
                }
                self.save();
                self.sync_ui();
            }
            MenuAct::MoveMember(g, s, d) => {
                if let Some(g) = self.groups.iter_mut().find(|x| x.id == g) {
                    if let Some(i) = g.service_ids.iter().position(|x| *x == s) {
                        move_item(&mut g.service_ids, i, d);
                    }
                }
                self.save();
                self.sync_ui();
            }
            MenuAct::AddToGroup(s, g) => {
                if let Some(g) = self.groups.iter_mut().find(|x| x.id == g) {
                    if !g.service_ids.contains(&s) {
                        g.service_ids.push(s);
                    }
                }
                self.save();
                self.sync_ui();
            }
            MenuAct::RestartPane(p) => self.restart_pane(&p),
            MenuAct::ClosePane(s, i) => self.close_pane(&s, i),
            MenuAct::RunSaved(s, line) => {
                self.sel = Sel::Service(s.clone());
                self.start_service(&s, Some(line));
            }
            MenuAct::Copy(p) => {
                self.copy(&p);
            }
            MenuAct::Paste(p) => self.paste(&p),
        }
    }

    // ── dialogs ───────────────────────────────────────────────────────────

    fn show_dialog(&mut self, kind: i32, title: &str, submit: &str) {
        let Some(ui) = self.ui.upgrade() else { return };
        ui.set_d_title(title.into());
        ui.set_d_submit(submit.into());
        ui.set_d_error("".into());
        ui.set_dialog_kind(kind);
    }

    fn close_dialog(&mut self) {
        dlog::line("dialog close");
        self.dlg = None;
        if let Some(ui) = self.ui.upgrade() {
            ui.set_dialog_kind(0);
            ui.invoke_focus_main();
        }
    }

    fn set_error(&self, msg: &str) {
        if let Some(ui) = self.ui.upgrade() {
            ui.set_d_error(msg.into());
        }
    }

    fn open_app_dialog(&mut self, edit: Option<String>) {
        dlog::line("dialog open app");
        let name = edit.as_ref().and_then(|id| self.apps.iter().find(|a| a.id == *id)).map(|a| a.name.clone()).unwrap_or_default();
        if let Some(ui) = self.ui.upgrade() {
            ui.set_d_name(name.into());
        }
        let (t, s) = if edit.is_some() { ("Rename App", "Save") } else { ("Add App", "Add") };
        self.dlg = Some(Dlg::App { edit });
        self.show_dialog(1, t, s);
    }

    fn open_service_dialog(&mut self, app: &str, edit: Option<String>) {
        dlog::line("dialog open service");
        let cfg = edit.as_ref().and_then(|id| self.svc(id)).map(|s| s.cfg.clone());
        let Some(ui) = self.ui.upgrade() else { return };
        let saved = cfg.as_ref().map(|c| c.saved_commands.clone()).unwrap_or_default();
        ui.set_d_name(cfg.as_ref().map(|c| c.name.clone()).unwrap_or_default().into());
        ui.set_d_command(cfg.as_ref().map(command_line).unwrap_or_default().into());
        ui.set_d_cwd(cfg.as_ref().map(|c| c.cwd.clone()).unwrap_or_default().into());
        self.saved_model.set_vec(saved.iter().map(|c| SavedRow { label: c.label.clone().into(), command: c.command.clone().into() }).collect::<Vec<_>>());
        let (t, s) = if edit.is_some() { ("Edit Service", "Save") } else { ("Add Service", "Add") };
        self.dlg = Some(Dlg::Service { app: app.to_string(), edit, saved });
        self.show_dialog(2, t, s);
    }

    fn picks_rows(&self, rows: &[Option<String>], picked: &[String]) -> Vec<PickRow> {
        let mut out = vec![];
        for r in rows {
            match r {
                None => out.push(PickRow { kind: 0, text: "".into(), detail: "".into(), checked: false }),
                Some(id) => {
                    let s = self.svc(id).unwrap();
                    out.push(PickRow {
                        kind: 1,
                        text: s.cfg.name.clone().into(),
                        detail: command_line(&s.cfg).into(),
                        checked: picked.contains(id),
                    });
                }
            }
        }
        out
    }

    fn open_group_dialog(&mut self, edit: Option<String>) {
        dlog::line("dialog open group");
        let mut rows: Vec<Option<String>> = vec![];
        let mut heads: Vec<(usize, String)> = vec![];
        for a in &self.apps {
            if a.services.is_empty() {
                continue;
            }
            heads.push((rows.len(), a.name.to_uppercase()));
            rows.push(None);
            for s in &a.services {
                rows.push(Some(s.cfg.id.clone()));
            }
        }
        let picked: Vec<String> = edit.as_ref().map(|g| self.members(g)).unwrap_or_default();
        let name = edit.as_ref().and_then(|g| self.group(g)).map(|g| g.name.clone()).unwrap_or_default();
        let mut pr = self.picks_rows(&rows, &picked);
        for (i, t) in heads {
            pr[i].text = t.into();
        }
        self.picks_model.set_vec(pr);
        let (t, s) = if edit.is_some() { ("Edit Group", "Save") } else { ("New Group", "Create") };
        if let Some(ui) = self.ui.upgrade() {
            ui.set_d_name(name.into());
            ui.set_d_count(format!("· {} selected", picked.len()).into());
        }
        self.dlg = Some(Dlg::Group { edit, rows, picked });
        self.show_dialog(3, t, s);
    }

    fn open_confirm(&mut self, c: Confirm, title: &str, text: String) {
        if let Some(ui) = self.ui.upgrade() {
            ui.set_d_text(text.into());
        }
        self.dlg = Some(Dlg::Confirm(c));
        self.show_dialog(4, title, "Delete");
    }

    fn dialog_submit(&mut self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let name = ui.get_d_name().trim().to_string();
        match self.dlg.take() {
            None => {}
            Some(Dlg::App { edit }) => {
                if name.is_empty() {
                    self.dlg = Some(Dlg::App { edit });
                    return self.set_error("Name is required");
                }
                match edit {
                    Some(id) => {
                        if let Some(a) = self.apps.iter_mut().find(|a| a.id == id) {
                            a.name = name;
                        }
                    }
                    None => {
                        let id = self.new_id();
                        self.apps.push(AppEntry { id, name, collapsed: false, services: vec![] });
                    }
                }
                self.save();
                self.close_dialog();
                self.sync_ui();
            }
            Some(Dlg::Service { app, edit, saved }) => {
                let command = ui.get_d_command().trim().to_string();
                let cwd = ui.get_d_cwd().trim().to_string();
                let err = if name.is_empty() {
                    Some("Name is required")
                } else if command.is_empty() {
                    Some("Command is required")
                } else if cwd.is_empty() {
                    Some("Working directory is required")
                } else {
                    None
                };
                if let Some(e) = err {
                    self.dlg = Some(Dlg::Service { app, edit, saved });
                    return self.set_error(e);
                }
                let mut toks = split_command(&command);
                let cmd = toks.remove(0);
                let saved: Vec<SavedCommand> = saved
                    .into_iter()
                    .filter(|c| !c.command.trim().is_empty())
                    .map(|c| SavedCommand { label: c.label.trim().to_string(), command: c.command.trim().to_string(), ..c })
                    .collect();
                match edit {
                    Some(id) => {
                        if let Some(s) = self.svc_mut(&id) {
                            s.cfg.name = name;
                            s.cfg.command = cmd;
                            s.cfg.args = toks;
                            s.cfg.cwd = cwd;
                            s.cfg.saved_commands = saved;
                        }
                    }
                    None => {
                        let id = self.new_id();
                        let cfg = PersistedService { id: id.clone(), name, command: cmd, args: toks, cwd, env: HashMap::new(), saved_commands: saved };
                        let svc = self.make_service(cfg);
                        if let Some(a) = self.apps.iter_mut().find(|a| a.id == app) {
                            a.services.push(svc);
                            a.collapsed = false;
                        }
                        self.sel = Sel::Service(id);
                    }
                }
                self.save();
                self.close_dialog();
                self.sync_ui();
            }
            Some(Dlg::Group { edit, rows, picked }) => {
                let err = if name.is_empty() {
                    Some("Name is required")
                } else if picked.is_empty() {
                    Some("Pick at least one service")
                } else {
                    None
                };
                if let Some(e) = err {
                    self.dlg = Some(Dlg::Group { edit, rows, picked });
                    return self.set_error(e);
                }
                match edit {
                    Some(id) => {
                        if let Some(g) = self.groups.iter_mut().find(|g| g.id == id) {
                            g.name = name;
                            g.service_ids = picked;
                        }
                    }
                    None => {
                        let id = self.new_id();
                        self.groups.push(GroupEntry { id: id.clone(), name, service_ids: picked, collapsed: false });
                        self.save();
                        self.close_dialog();
                        return self.select_group(&id);
                    }
                }
                self.save();
                self.close_dialog();
                self.sync_ui();
            }
            Some(Dlg::Confirm(c)) => {
                match c {
                    Confirm::Group(id) => {
                        self.groups.retain(|g| g.id != id);
                        if self.sel == Sel::Group(id) {
                            self.sel = Sel::None;
                        }
                    }
                    Confirm::Service(id) => self.remove_service(&id),
                    Confirm::App(id) => self.remove_app(&id),
                }
                self.save();
                self.close_dialog();
                self.sync_ui();
            }
        }
    }

    fn saved_edited(&mut self, i: usize, which: i32, text: String) {
        if let Some(Dlg::Service { saved, .. }) = &mut self.dlg {
            if let Some(c) = saved.get_mut(i) {
                if which == 0 { c.label = text } else { c.command = text }
            }
        }
    }

    fn saved_refresh(&mut self) {
        if let Some(Dlg::Service { saved, .. }) = &self.dlg {
            self.saved_model.set_vec(saved.iter().map(|c| SavedRow { label: c.label.clone().into(), command: c.command.clone().into() }).collect::<Vec<_>>());
        }
    }

    fn saved_add(&mut self) {
        let id = self.new_id();
        if let Some(Dlg::Service { saved, .. }) = &mut self.dlg {
            saved.push(SavedCommand { id, label: String::new(), command: String::new() });
        }
        self.saved_refresh();
    }

    fn saved_remove(&mut self, i: usize) {
        if let Some(Dlg::Service { saved, .. }) = &mut self.dlg {
            if i < saved.len() {
                saved.remove(i);
            }
        }
        self.saved_refresh();
    }

    fn pick_toggle(&mut self, i: usize) {
        let Some(Dlg::Group { rows, picked, .. }) = &mut self.dlg else { return };
        let Some(Some(id)) = rows.get(i).cloned() else { return };
        if let Some(pos) = picked.iter().position(|p| *p == id) {
            picked.remove(pos);
        } else {
            picked.push(id);
        }
        let n = picked.len();
        let checked: Vec<bool> = rows.iter().map(|r| r.as_ref().is_some_and(|id| picked.contains(id))).collect();
        for (j, c) in checked.into_iter().enumerate() {
            if let Some(mut r) = self.picks_model.row_data(j) {
                if r.kind == 1 && r.checked != c {
                    r.checked = c;
                    self.picks_model.set_row_data(j, r);
                }
            }
        }
        if let Some(ui) = self.ui.upgrade() {
            ui.set_d_count(format!("· {n} selected").into());
        }
    }

    // ── prefs / appearance ────────────────────────────────────────────────

    fn save_prefs(&self) {
        prefs::save(&self.prefs_path, &self.prefs);
    }

    fn push_appearance_props(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        ui.set_term_font_px(self.prefs.term_font_px.round() as i32);
        // The font choice applies to the whole UI, not just terminals (a file path can't name a family).
        let f = self.prefs.font.trim();
        ui.set_ui_font(if f.is_empty() || f.contains(['\\', '/']) { "Cascadia Mono".into() } else { f.into() });
        let sel = if self.prefs.font.trim().is_empty() {
            0
        } else {
            fonts::PRESETS.iter().position(|(l, _)| l.eq_ignore_ascii_case(self.prefs.font.trim())).map(|i| i as i32).unwrap_or(-1)
        };
        ui.set_font_selected(sel);
        ui.set_font_custom(if sel == -1 { self.prefs.font.clone().into() } else { "".into() });
    }

    /// Re-read the global font/size into every terminal and resize their PTYs.
    fn reapply_fonts(&mut self) {
        term::set_appearance(&self.prefs.font, self.prefs.term_font_px);
        let ids: Vec<String> = self.apps.iter().flat_map(|a| a.services.iter()).flat_map(|s| s.panes.iter()).map(|p| p.id.clone()).collect();
        for id in ids {
            let size = self.find_pane(&id).and_then(|p| p.shared.term.lock().unwrap().reapply());
            if let (Some((c, r)), Some(pty)) = (size, self.pty_id_of(&id)) {
                let _ = self.registry.resize(&pty, c as u16, r as u16);
            }
        }
        self.push_appearance_props();
        self.save_prefs();
        // Only the terminal frames change: rebuilding the sidebar and tiles here
        // would recreate items while the Settings popover is being used.
        for id in self.view.clone() {
            self.redraw_pane(&id);
        }
    }

    fn appearance_step(&mut self, d: i32) {
        self.prefs.term_font_px = (self.prefs.term_font_px + d as f32).clamp(9.0, 28.0);
        self.reapply_fonts();
    }

    fn appearance_font(&mut self, i: usize) {
        if let Some((label, file)) = fonts::PRESETS.get(i) {
            self.prefs.font = if file.is_none() { String::new() } else { label.to_string() };
            self.reapply_fonts();
        }
    }

    fn appearance_custom(&mut self, text: String) {
        self.prefs.font = text;
        self.reapply_fonts();
    }

    fn set_layout(&mut self, l: i32) {
        if let Sel::Group(g) = self.sel.clone() {
            self.prefs.group_layouts.insert(g, l);
            self.save_prefs();
            self.sync_ui();
        }
    }

    fn store_sidebar_prefs(&mut self) {
        if let Some(ui) = self.ui.upgrade() {
            self.prefs.sidebar_collapsed = ui.get_sidebar_collapsed();
            self.prefs.sidebar_width = ui.get_sidebar_w().clamp(190.0, 480.0);
            self.save_prefs();
        }
    }

    fn toggle_sidebar(&mut self) {
        if let Some(ui) = self.ui.upgrade() {
            ui.set_sidebar_collapsed(!ui.get_sidebar_collapsed());
        }
        self.store_sidebar_prefs();
    }

    /// Drag a split divider: move width between pane i-1 and i (no rebuild, so the drag survives).
    fn divider_moved(&mut self, i: usize, dx: f32, area_w: f32) {
        let Some(sid) = self.selected_service_id() else { return };
        let Some(s) = self.svc_mut(&sid) else { return };
        let n = s.panes.len();
        if i == 0 || i >= n || area_w <= 1.0 {
            return;
        }
        if s.weights.len() != n {
            s.weights = vec![1.0; n];
        }
        let sum: f32 = s.weights.iter().sum();
        let min = sum * 0.12;
        let d = dx / area_w * sum;
        let (a, b) = (s.weights[i - 1], s.weights[i]);
        let d = d.clamp(min - a, b - min);
        s.weights[i - 1] = a + d;
        s.weights[i] = b - d;
        let mut cum = 0.0;
        let fr: Vec<(f32, f32)> = s.weights.iter().map(|w| { let r = (cum / sum, w / sum); cum += w; r }).collect();
        for (j, (fx, fw)) in fr.into_iter().enumerate() {
            if let Some(mut row) = self.panes_model.row_data(j) {
                row.fx = fx;
                row.fw = fw;
                self.panes_model.set_row_data(j, row);
            }
        }
    }

    // ── clipboard / keys ──────────────────────────────────────────────────

    fn copy(&mut self, id: &str) -> bool {
        let sel = self.find_pane(id).and_then(|p| p.shared.term.lock().unwrap().selected_text());
        let Some(t) = sel else { return false };
        let _ = arboard::Clipboard::new().and_then(|mut c| c.set_text(t));
        if let Some(p) = self.find_pane(id) {
            p.shared.term.lock().unwrap().clear_selection();
        }
        self.redraw_pane(id);
        true
    }

    fn paste(&mut self, id: &str) {
        let clip = arboard::Clipboard::new().and_then(|mut c| c.get_text()).unwrap_or_default();
        if clip.is_empty() {
            return;
        }
        self.ensure_for_pane(id);
        let clip = clip.replace("\r\n", "\r").replace('\n', "\r");
        let bracketed = self.find_pane(id).is_some_and(|p| p.shared.term.lock().unwrap().bracketed_paste());
        let data = if bracketed { format!("\x1b[200~{clip}\x1b[201~") } else { clip };
        self.write(id, data.as_bytes());
    }

    fn on_key(&mut self, text: &str, ctrl: bool, shift: bool, alt: bool) {
        if std::env::var_os("DASHY_KEYS").is_some() {
            eprintln!("key {:?} ctrl={ctrl} shift={shift} alt={alt}", text.chars().map(|c| c as u32).collect::<Vec<_>>());
        }
        let is = |k: &str| text.eq_ignore_ascii_case(k);
        if ctrl && !shift && (is("b") || text == "\u{2}") {
            self.toggle_sidebar();
            return;
        }
        if ctrl && shift && (text == "5" || text == "%") {
            if let Some(sid) = self.selected_service_id() {
                self.add_pane(&sid);
            }
            return;
        }
        let Some(id) = self.active_pane_id() else { return };

        if ctrl && is("v") {
            self.paste(&id);
            return;
        }
        // Ctrl+C copies when something is selected, otherwise it's an interrupt.
        if ctrl && (is("c") || text == "\u{3}") {
            if self.copy(&id) {
                return;
            }
            if let Some(p) = self.find_pane(&id) {
                p.shared.term.lock().unwrap().begin_stop_window();
            }
        }
        if ctrl && matches!(text, "+" | "=" | "-" | "_" | "0" | "\u{1f}") {
            let delta = match text { "-" | "_" | "\u{1f}" => -1.0, "0" => 0.0, _ => 1.0 };
            let size = self.find_pane(&id).and_then(|p| p.shared.term.lock().unwrap().zoom(delta));
            if let (Some((c, r)), Some(pty)) = (size, self.pty_id_of(&id)) {
                let _ = self.registry.resize(&pty, c as u16, r as u16);
            }
            self.redraw_pane(&id);
            return;
        }
        let bytes = self
            .find_pane(&id)
            .and_then(|p| term::encode_key(text, ctrl, shift, alt, &p.shared.term.lock().unwrap()));
        if let Some(bytes) = bytes {
            self.ensure_for_pane(&id);
            self.write(&id, &bytes);
            if let Some(p) = self.find_pane(&id) {
                p.shared.term.lock().unwrap().scroll_to_bottom();
            }
            self.redraw_pane(&id);
        }
    }
}

fn tray_image() -> Option<tray_icon::Icon> {
    let dec = png::Decoder::new(std::io::Cursor::new(&include_bytes!("../assets/icon.png")[..]));
    let mut r = dec.read_info().ok()?;
    let mut buf = vec![0; r.output_buffer_size()];
    let info = r.next_frame(&mut buf).ok()?;
    if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
        return None;
    }
    tray_icon::Icon::from_rgba(buf[..info.buffer_size()].to_vec(), info.width, info.height).ok()
}

fn show_window(ui: &App) {
    ui.window().set_minimized(false);
    platform::focus(ui.window());
}

fn main() {
    // Tests/screenshots set DASHY_CONFIG and must not collide with (or steal focus from) a real instance.
    if std::env::var_os("DASHY_CONFIG").is_none() && !platform::single_instance() {
        return;
    }
    // GPU renderer: the software one only repaints dirty regions, which leaves the
    // window half blank after coming back from the tray. DASHY_RENDERER=software to compare.
    dlog::init();
    let renderer = std::env::var("DASHY_RENDERER").unwrap_or_else(|_| "femtovg".into());
    if let Err(e) = slint::BackendSelector::new().backend_name("winit".into()).renderer_name(renderer).select() {
        eprintln!("renderer selection failed, using the default: {e}");
    }
    let app = App::new().unwrap();
    dlog::watchdog();
    let registry = PtyRegistry::default();
    let rows = Rc::new(VecModel::<SidebarRow>::default());
    let panes_model = Rc::new(VecModel::<PaneView>::default());
    let menu_model = Rc::new(VecModel::<MenuItem>::default());
    let saved_model = Rc::new(VecModel::<SavedRow>::default());
    let picks_model = Rc::new(VecModel::<PickRow>::default());
    app.set_rows(ModelRc::from(rows.clone()));
    app.set_panes(ModelRc::from(panes_model.clone()));
    app.set_menu_items(ModelRc::from(menu_model.clone()));
    app.set_d_saved(ModelRc::from(saved_model.clone()));
    app.set_d_picks(ModelRc::from(picks_model.clone()));

    let path = config_path();
    let prefs_path = prefs::path_for(&path);
    let prefs = prefs::load(&prefs_path);
    term::set_appearance(&prefs.font, prefs.term_font_px);
    app.set_sidebar_w(prefs.sidebar_width);
    app.set_sidebar_collapsed(prefs.sidebar_collapsed);
    app.set_font_presets(ModelRc::from(Rc::new(VecModel::from(
        fonts::PRESETS.iter().map(|(l, _)| slint::SharedString::from(*l)).collect::<Vec<_>>(),
    ))));
    let cfg = config::load(&path).unwrap_or_else(|e| {
        eprintln!("config: {e}");
        Default::default()
    });
    let mut model = Model {
        apps: vec![],
        groups: vec![],
        sel: Sel::None,
        view: vec![],
        group_focus: 0,
        row_map: vec![],
        dlg: None,
        menu_acts: vec![],
        registry: registry.clone(),
        ui: app.as_weak(),
        rows,
        panes_model,
        menu_model,
        saved_model,
        picks_model,
        next_id: 0,
        config_path: path,
        prefs,
        prefs_path,
    };
    for a in cfg.apps {
        let mut services = vec![];
        for s in a.services {
            services.push(model.make_service(s));
        }
        model.apps.push(AppEntry { id: a.id, name: a.name, collapsed: a.collapsed, services });
    }
    for g in cfg.groups {
        model.groups.push(GroupEntry { id: g.id, name: g.name, service_ids: g.service_ids, collapsed: g.collapsed });
    }
    if let Some(id) = model.apps.iter().flat_map(|a| a.services.first()).next().map(|s| s.cfg.id.clone()) {
        model.sel = Sel::Service(id);
    }
    model.push_appearance_props();
    model.sync_ui();
    MODEL.with(|m| *m.borrow_mut() = Some(model));

    // Sidebar
    app.on_row_clicked(|i| defer(move |m| m.row_clicked(i as usize)));
    app.on_row_a(|i| defer(move |m| m.row_a(i as usize)));
    app.on_row_b(|i| defer(move |m| m.row_b(i as usize)));
    app.on_row_c(|i| defer(move |m| m.row_c(i as usize)));
    app.on_row_d(|i| defer(move |m| m.row_d(i as usize)));
    app.on_row_menu(|i, x, y| defer(move |m| m.row_menu(i as usize, x, y)));
    app.on_row_dragged(|i, dy| defer(move |m| m.row_dragged(i as usize, dy)));

    // Header (single service)
    app.on_start(|| {
        defer(|m| {
            if let Some(sid) = m.selected_service_id() {
                m.start_service(&sid, None);
            }
        })
    });
    app.on_start_menu(|x, y| defer(move |m| m.start_menu(x, y)));
    app.on_stop(|| {
        defer(|m| {
            if let Some(sid) = m.selected_service_id() {
                m.stop_service(&sid);
            }
        })
    });
    app.on_restart(|| {
        defer(|m| {
            if let Some(id) = m.active_pane_id() {
                m.restart_pane(&id);
            }
        })
    });
    app.on_split(|| {
        defer(|m| {
            if let Some(sid) = m.selected_service_id() {
                m.add_pane(&sid);
            }
        })
    });
    app.on_close_pane(|| {
        defer(|m| {
            if let Some(sid) = m.selected_service_id() {
                let idx = m.svc(&sid).map(|s| s.active).unwrap_or(0);
                m.close_pane(&sid, idx);
            }
        })
    });
    // Header (group)
    app.on_start_all(|| {
        defer(|m| {
            if let Sel::Group(g) = m.sel.clone() {
                m.start_group(&g);
            }
        })
    });
    app.on_stop_all(|| {
        defer(|m| {
            if let Sel::Group(g) = m.sel.clone() {
                m.stop_group(&g);
            }
        })
    });

    // Tiles / panes
    app.on_tile_action(|i, a| {
        defer(move |m| {
            let Some(pid) = m.pane_id_at(i as usize) else { return };
            let Some(sid) = m.svc_of_pane(&pid).map(|s| s.cfg.id.clone()) else { return };
            match a {
                0 => {
                    if m.find_pane(&pid).is_some_and(|p| is_running(p.status)) {
                        m.stop_pane(&pid);
                    } else {
                        m.start_pane(&pid, None);
                    }
                }
                1 => m.restart_pane(&pid),
                2 => m.select_service(&sid),
                _ => {
                    let idx = m.svc(&sid).and_then(|s| s.panes.iter().position(|p| p.id == pid)).unwrap_or(0);
                    m.close_pane(&sid, idx);
                }
            }
        })
    });
    app.on_pane_menu(|i, x, y| defer(move |m| m.pane_menu(i as usize, x, y)));
    // Deferred: sync_ui rebuilds the pane items, and doing that while the
    // TouchArea inside one of them is still handling its pointer event panics
    // ("Recursion detected").
    app.on_pane_activated(|i| {
        defer(move |m| match m.sel.clone() {
            Sel::Service(sid) => {
                if let Some(svc) = m.svc_mut(&sid) {
                    if (i as usize) < svc.panes.len() && svc.active != i as usize {
                        svc.active = i as usize;
                        m.sync_ui();
                    }
                }
            }
            Sel::Group(_) => {
                if m.group_focus != i as usize && (i as usize) < m.view.len() {
                    m.group_focus = i as usize;
                    m.sync_ui();
                }
            }
            Sel::None => {}
        })
    });

    let weak = app.as_weak();
    app.on_pane_resized({
        let weak = weak.clone();
        move |i, w, h| {
            // Deferred: Slint fires this from layout/`init` while sync_ui still
            // holds the model borrowed, so running inline would double-borrow.
            // The scale is read there too, not inside the layout callback.
            let weak = weak.clone();
            defer(move |m| {
                let scale = weak.upgrade().map(|a| a.window().scale_factor()).unwrap_or(1.0);
                let Some(id) = m.pane_id_at(i as usize) else { return };
                let size = m.find_pane(&id).and_then(|p| p.shared.term.lock().unwrap().resize(w * scale, h * scale, scale));
                if let (Some((c, r)), Some(pty)) = (size, m.pty_id_of(&id)) {
                    let _ = m.registry.resize(&pty, c as u16, r as u16);
                }
                m.redraw_pane(&id);
            });
        }
    });
    app.on_pane_grid(|i, cols, rows| {
        defer(move |m| {
            if cols < 4 || rows < 2 {
                return; // layout not settled yet
            }
            let Some(id) = m.pane_id_at(i as usize) else { return };
            let size = m.find_pane(&id).and_then(|p| p.shared.term.lock().unwrap().set_grid(cols as usize, rows as usize));
            if let (Some((c, r)), Some(pty)) = (size, m.pty_id_of(&id)) {
                let _ = m.registry.resize(&pty, c as u16, r as u16);
            }
            m.redraw_pane(&id);
        });
    });
    app.on_pane_scrolled(|i, dy| {
        with(|m| {
            let Some(id) = m.pane_id_at(i as usize) else { return };
            if let Some(p) = m.find_pane(&id) {
                p.shared.term.lock().unwrap().scroll(dy);
            }
            m.redraw_pane(&id);
        });
    });
    app.on_pane_pointer({
        let weak = weak.clone();
        move |i, phase, x, y| {
            let scale = weak.upgrade().map(|a| a.window().scale_factor()).unwrap_or(1.0);
            with(|m| {
                let Some(id) = m.pane_id_at(i as usize) else { return };
                if let Some(p) = m.find_pane(&id) {
                    p.shared.term.lock().unwrap().pointer(phase, x * scale, y * scale);
                }
                m.redraw_pane(&id);
            });
        }
    });
    app.on_key(|text, ctrl, shift, alt| {
        with(|m| m.on_key(&text, ctrl, shift, alt));
    });

    // Menus and dialogs
    app.on_menu_picked(|i| defer(move |m| m.menu_picked(i as usize)));
    app.on_menu_closed(|| defer(|m| m.close_menu()));
    app.on_dialog_submit(|| defer(|m| m.dialog_submit()));
    app.on_dialog_cancel(|| defer(|m| m.close_dialog()));
    app.on_dialog_browse({
        let weak = weak.clone();
        move || {
            // The native dialog pumps messages, so it must not run inside `with`.
            let start = weak.upgrade().map(|a| a.get_d_cwd().to_string()).unwrap_or_default();
            // On its own thread: blocking inside the click handler leaves the
            // window with a stale pressed/hover state once the dialog closes.
            let weak = weak.clone();
            std::thread::spawn(move || {
                let mut dlg = rfd::FileDialog::new().set_title("Working directory");
                if std::path::Path::new(&start).is_dir() {
                    dlg = dlg.set_directory(&start);
                }
                if let Some(dir) = dlg.pick_folder() {
                    let dir = dir.to_string_lossy().to_string();
                    let _ = weak.upgrade_in_event_loop(move |ui| ui.set_d_cwd(dir.into()));
                }
            });
        }
    });
    app.on_saved_add(|| defer(|m| m.saved_add()));
    app.on_saved_remove(|i| defer(move |m| m.saved_remove(i as usize)));
    app.on_saved_edited(|i, which, t| {
        with(|m| m.saved_edited(i as usize, which, t.to_string()));
    });
    app.on_pick_toggle(|i| defer(move |m| m.pick_toggle(i as usize)));

    // Appearance, layout, sidebar prefs, split dividers
    app.on_prefs_changed(|| defer(|m| m.store_sidebar_prefs()));
    app.on_open_appearance({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                dlog::line("settings open");
                ui.set_appearance_open(true);
            }
        }
    });
    app.on_close_appearance({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                dlog::line("settings close");
                ui.set_appearance_open(false);
                ui.invoke_focus_main();
            }
        }
    });
    app.on_appearance_step(|d| defer(move |m| m.appearance_step(d)));
    app.on_appearance_font(|i| defer(move |m| m.appearance_font(i as usize)));
    app.on_appearance_custom(|t| defer(move |m| m.appearance_custom(t.to_string())));
    app.on_set_layout(|l| defer(move |m| m.set_layout(l)));
    app.on_divider_moved(|i, dx, w| {
        with(|m| m.divider_moved(i as usize, dx, w));
    });

    // Window chrome (frameless): native move/resize loops via Win32, tray on close.
    app.on_win_drag({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                if !ui.window().is_maximized() {
                    platform::begin_nc(ui.window(), 2);
                }
            }
        }
    });
    app.on_win_resize({
        let weak = weak.clone();
        move |ht| {
            if let Some(ui) = weak.upgrade() {
                platform::begin_nc(ui.window(), ht as usize);
            }
        }
    });
    app.on_win_minimize({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.window().set_minimized(true);
            }
        }
    });
    app.on_win_maximize({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                let w = ui.window();
                w.set_maximized(!w.is_maximized());
                ui.set_maximized(w.is_maximized());
            }
        }
    });
    app.on_win_close({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                platform::hide(ui.window());
            }
        }
    });
    app.window().on_close_requested({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                platform::hide(ui.window());
            }
            slint::CloseRequestResponse::KeepWindowShown
        }
    });

    // Tray: Show / Hide / Quit; left click shows the window.
    use tray_icon::menu::{Menu, MenuEvent, MenuItem as TrayItem, PredefinedMenuItem};
    let (mi_show, mi_hide, mi_quit) = (TrayItem::new("Show Dashy", true, None), TrayItem::new("Hide", true, None), TrayItem::new("Quit", true, None));
    let menu = Menu::new();
    let _ = menu.append_items(&[&mi_show, &mi_hide, &PredefinedMenuItem::separator(), &mi_quit]);
    let mut tray_builder = tray_icon::TrayIconBuilder::new().with_tooltip("Dashy").with_menu(Box::new(menu)).with_menu_on_left_click(false);
    if let Some(icon) = tray_image() {
        tray_builder = tray_builder.with_icon(icon);
    }
    let _tray = tray_builder.build().map_err(|e| eprintln!("tray: {e}")).ok();
    let (id_show, id_hide, id_quit) = (mi_show.id().clone(), mi_hide.id().clone(), mi_quit.id().clone());
    let tray_timer = slint::Timer::default();
    tray_timer.start(slint::TimerMode::Repeated, Duration::from_millis(100), {
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_maximized(ui.window().is_maximized());
            while let Ok(ev) = MenuEvent::receiver().try_recv() {
                if ev.id == id_show {
                    show_window(&ui);
                } else if ev.id == id_hide {
                    platform::hide(ui.window());
                } else if ev.id == id_quit {
                    let _ = slint::quit_event_loop();
                }
            }
            while let Ok(ev) = tray_icon::TrayIconEvent::receiver().try_recv() {
                if let tray_icon::TrayIconEvent::Click { button: tray_icon::MouseButton::Left, button_state: tray_icon::MouseButtonState::Up, .. } = ev {
                    show_window(&ui);
                }
            }
        }
    });

    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(120), || {
        with(|m| m.tick());
    });

    app.show().unwrap();
    slint::run_event_loop_until_quit().unwrap();
    registry.kill_all();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_and_quotes_commands() {
        assert_eq!(split_command("npm run dev"), vec!["npm", "run", "dev"]);
        assert_eq!(split_command(r#"node "my app.js" --x"#), vec!["node", "my app.js", "--x"]);
        assert_eq!(split_command("  a   b "), vec!["a", "b"]);
        let svc = PersistedService {
            id: "i".into(),
            name: "n".into(),
            command: "node".into(),
            args: vec!["my app.js".into(), "--x".into()],
            cwd: "c".into(),
            env: HashMap::new(),
            saved_commands: vec![],
        };
        assert_eq!(split_command(&command_line(&svc)), vec!["node", "my app.js", "--x"]);
    }

    #[test]
    fn move_by_clamps_and_reorders() {
        let mut v = vec![1, 2, 3, 4];
        move_by(&mut v, 0, 2);
        assert_eq!(v, [2, 3, 1, 4]);
        move_by(&mut v, 2, -9);
        assert_eq!(v, [1, 2, 3, 4]);
    }

    #[test]
    fn status_priority() {
        use Status::*;
        assert_eq!(agg([Stopped, Crashed, Running].into_iter()), Running);
        assert_eq!(agg([Stopped, Crashed].into_iter()), Crashed);
        assert_eq!(agg([].into_iter()), Stopped);
    }
}
