//! Dashy on Slint: sidebar of apps/services, one or more terminal panes per
//! service. Single UI thread owns the `Model`; PTY reader threads only touch a
//! pane's `Arc<Mutex<TermState>>` and ping the UI to redraw.

mod term;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dashy_core::config::{self, PersistedService};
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
}

struct AppEntry {
    name: String,
    collapsed: bool,
    services: Vec<Service>,
}

struct Model {
    apps: Vec<AppEntry>,
    selected: Option<String>,
    registry: PtyRegistry,
    ui: slint::Weak<App>,
    rows: Rc<VecModel<SidebarRow>>,
    panes_model: Rc<VecModel<PaneView>>,
    next_id: u64,
    config_path: PathBuf,
}

thread_local! {
    static MODEL: RefCell<Option<Model>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut Model) -> R) -> Option<R> {
    MODEL.with(|m| m.borrow_mut().as_mut().map(f))
}

fn config_path() -> PathBuf {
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

impl Model {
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

    fn selected_service(&mut self) -> Option<&mut Service> {
        let id = self.selected.clone()?;
        self.apps.iter_mut().flat_map(|a| a.services.iter_mut()).find(|s| s.cfg.id == id)
    }

    fn find_pane(&mut self, pane_id: &str) -> Option<&mut Pane> {
        self.apps
            .iter_mut()
            .flat_map(|a| a.services.iter_mut())
            .flat_map(|s| s.panes.iter_mut())
            .find(|p| p.id == pane_id)
    }

    fn service_status(svc: &Service) -> Status {
        let mut best = Status::Stopped;
        for p in &svc.panes {
            best = match (best, p.status) {
                (_, Status::Running) | (Status::Running, _) => Status::Running,
                (_, Status::Starting) | (Status::Starting, _) => Status::Starting,
                (_, Status::Stopping) | (Status::Stopping, _) => Status::Stopping,
                (_, Status::Crashed) | (Status::Crashed, _) => Status::Crashed,
                _ => Status::Stopped,
            };
        }
        best
    }

    /// Spawn the pane's shell if it isn't up. Output arrives on a reader thread.
    fn ensure_shell(&mut self, pane_id: &str, cwd: String, env: std::collections::HashMap<String, String>) {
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

    fn pty_id_of(&mut self, pane_id: &str) -> Option<String> {
        self.find_pane(pane_id).filter(|p| p.shell_up).map(|p| format!("{}-{}", p.id, p.generation))
    }

    fn write(&mut self, pane_id: &str, data: &[u8]) {
        if let Some(id) = self.pty_id_of(pane_id) {
            let _ = self.registry.write(&id, data);
        }
    }

    fn start_pane(&mut self, pane_id: &str, line: Option<String>) {
        let Some(svc) = self.apps.iter().flat_map(|a| a.services.iter()).find(|s| s.panes.iter().any(|p| p.id == pane_id)) else { return };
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

    /// Observed activity -> status, polled by a timer (the TS version did this
    /// on a debounce after each chunk of output).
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
            self.start_pane(&id, None);
        }
        if changed {
            self.sync_ui();
        }
    }

    // ── UI sync ───────────────────────────────────────────────────────────

    fn sync_ui(&mut self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let mut rows = vec![];
        for app in &self.apps {
            rows.push(SidebarRow {
                kind: 0,
                text: app.name.clone().into(),
                status: 0,
                selected: false,
                collapsed: app.collapsed,
                badge: "".into(),
            });
            if app.collapsed {
                continue;
            }
            for svc in &app.services {
                rows.push(SidebarRow {
                    kind: 1,
                    text: svc.cfg.name.clone().into(),
                    status: Self::service_status(svc) as i32,
                    selected: self.selected.as_deref() == Some(&svc.cfg.id),
                    collapsed: false,
                    badge: if svc.panes.len() > 1 { format!("{} panes", svc.panes.len()).into() } else { "".into() },
                });
            }
        }
        self.rows.set_vec(rows);

        let sel = self.selected.clone();
        let found = self
            .apps
            .iter()
            .flat_map(|a| a.services.iter().map(move |s| (a, s)))
            .find(|(_, s)| Some(&s.cfg.id) == sel.as_ref());
        match found {
            Some((app, svc)) => {
                ui.set_has_service(true);
                ui.set_svc_name(svc.cfg.name.clone().into());
                ui.set_svc_app(app.name.clone().into());
                ui.set_svc_path(svc.cfg.cwd.clone().into());
                ui.set_svc_status(Self::service_status(svc) as i32);
                let scale = ui.window().scale_factor();
                ui.set_scale(scale);
                let views: Vec<PaneView> = svc
                    .panes
                    .iter()
                    .enumerate()
                    .map(|(i, p)| PaneView {
                        title: format!("pane {}", i + 1).into(),
                        status: p.status as i32,
                        active: i == svc.active,
                        frame: slint::Image::from_rgba8(p.shared.term.lock().unwrap().render(scale)),
                    })
                    .collect();
                self.panes_model.set_vec(views);
            }
            None => {
                ui.set_has_service(false);
                self.panes_model.set_vec(vec![]);
            }
        }
    }

    fn redraw_pane(&mut self, pane_id: &str) {
        let Some(ui) = self.ui.upgrade() else { return };
        let scale = ui.window().scale_factor();
        let Some(svc) = self.selected_service() else { return };
        let Some(i) = svc.panes.iter().position(|p| p.id == pane_id) else { return };
        let img = svc.panes[i].shared.term.lock().unwrap().render(scale);
        if let Some(mut row) = self.panes_model.row_data(i) {
            row.frame = slint::Image::from_rgba8(img);
            self.panes_model.set_row_data(i, row);
        }
    }

    fn active_pane_id(&mut self) -> Option<String> {
        let svc = self.selected_service()?;
        svc.panes.get(svc.active).map(|p| p.id.clone())
    }

    fn pane_id_at(&mut self, i: usize) -> Option<String> {
        self.selected_service()?.panes.get(i).map(|p| p.id.clone())
    }

    fn row_clicked(&mut self, idx: usize) {
        let mut n = 0;
        for app in &mut self.apps {
            if n == idx {
                app.collapsed = !app.collapsed;
                break;
            }
            n += 1;
            if app.collapsed {
                continue;
            }
            if let Some(svc) = app.services.iter().find(|_| {
                n += 1;
                n - 1 == idx
            }) {
                self.selected = Some(svc.cfg.id.clone());
                break;
            }
        }
        self.sync_ui();
    }

    fn add_pane(&mut self) {
        let pane = self.new_pane();
        if let Some(svc) = self.selected_service() {
            svc.panes.push(pane);
            svc.active = svc.panes.len() - 1;
        }
        self.sync_ui();
    }
}

fn main() {
    let app = App::new().unwrap();
    let registry = PtyRegistry::default();
    let rows = Rc::new(VecModel::<SidebarRow>::default());
    let panes_model = Rc::new(VecModel::<PaneView>::default());
    app.set_rows(ModelRc::from(rows.clone()));
    app.set_panes(ModelRc::from(panes_model.clone()));

    let path = config_path();
    let cfg = config::load(&path).unwrap_or_else(|e| {
        eprintln!("config: {e}");
        Default::default()
    });
    let mut model = Model {
        apps: vec![],
        selected: None,
        registry: registry.clone(),
        ui: app.as_weak(),
        rows,
        panes_model,
        next_id: 0,
        config_path: path,
    };
    for a in cfg.apps {
        let mut services = vec![];
        for s in a.services {
            let pane = model.new_pane();
            services.push(Service { cfg: s, panes: vec![pane], active: 0 });
        }
        model.apps.push(AppEntry { name: a.name, collapsed: a.collapsed, services });
    }
    let _ = &model.config_path;
    model.selected = model.apps.iter().flat_map(|a| a.services.first()).next().map(|s| s.cfg.id.clone());
    model.sync_ui();
    MODEL.with(|m| *m.borrow_mut() = Some(model));

    app.on_row_clicked(|i| {
        with(|m| m.row_clicked(i as usize));
    });
    app.on_start(|| {
        with(|m| {
            if let Some(id) = m.active_pane_id() {
                m.start_pane(&id, None);
            }
        });
    });
    app.on_stop(|| {
        with(|m| {
            if let Some(id) = m.active_pane_id() {
                m.stop_pane(&id);
            }
        });
    });
    app.on_restart(|| {
        with(|m| {
            let Some(id) = m.active_pane_id() else { return };
            let busy = m.find_pane(&id).is_some_and(|p| p.shell_up && !p.shared.term.lock().unwrap().at_prompt());
            if busy {
                if let Some(p) = m.find_pane(&id) {
                    p.restart_after_stop = true;
                }
                m.stop_pane(&id);
            } else {
                m.start_pane(&id, None);
            }
        });
    });
    app.on_split(|| {
        with(|m| m.add_pane());
    });
    // Deferred: sync_ui rebuilds the pane items, and doing that while the
    // TouchArea inside one of them is still handling its pointer event panics
    // ("Recursion detected").
    app.on_pane_activated(|i| {
        slint::Timer::single_shot(Duration::ZERO, move || { with(|m| {
            if let Some(svc) = m.selected_service() {
                if (i as usize) < svc.panes.len() && svc.active != i as usize {
                    svc.active = i as usize;
                    m.sync_ui();
                }
            }
        }); });
    });

    let weak = app.as_weak();
    app.on_pane_resized({
        let weak = weak.clone();
        move |i, w, h| {
            let scale = weak.upgrade().map(|a| a.window().scale_factor()).unwrap_or(1.0);
            // Deferred: Slint fires this from layout/`init` while sync_ui still
            // holds the model borrowed, so running inline would double-borrow.
            slint::Timer::single_shot(Duration::ZERO, move || { with(|m| {
                let Some(id) = m.pane_id_at(i as usize) else { return };
                let Some(pty) = m.pty_id_of(&id) else {
                    // No shell yet: still fit the grid so the first spawn has the right size.
                    if let Some(p) = m.find_pane(&id) {
                        p.shared.term.lock().unwrap().resize(w * scale, h * scale, scale);
                    }
                    m.redraw_pane(&id);
                    return;
                };
                let size = m.find_pane(&id).and_then(|p| p.shared.term.lock().unwrap().resize(w * scale, h * scale, scale));
                if let Some((c, r)) = size {
                    let _ = m.registry.resize(&pty, c as u16, r as u16);
                }
                m.redraw_pane(&id);
            }); });
        }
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

    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(120), || {
        with(|m| m.tick());
    });

    app.run().unwrap();
    registry.kill_all();
}

impl Model {
    fn on_key(&mut self, text: &str, ctrl: bool, shift: bool, alt: bool) {
        if std::env::var_os("DASHY_KEYS").is_some() {
            eprintln!("key {:?} ctrl={ctrl} shift={shift} alt={alt}", text.chars().map(|c| c as u32).collect::<Vec<_>>());
        }
        let Some(id) = self.active_pane_id() else { return };
        let is = |k: &str| text.eq_ignore_ascii_case(k);

        // The first keystroke opens the shell (same as the Tauri build).
        let ensure = |m: &mut Model| {
            let cfg = m.selected_service().map(|s| s.cfg.clone());
            if let Some(cfg) = cfg {
                m.ensure_shell(&id, cfg.cwd, cfg.env);
            }
        };

        if ctrl && is("v") {
            let clip = arboard::Clipboard::new().and_then(|mut c| c.get_text()).unwrap_or_default();
            if !clip.is_empty() {
                ensure(self);
                let clip = clip.replace("\r\n", "\r").replace('\n', "\r");
                let bracketed = self.find_pane(&id).is_some_and(|p| p.shared.term.lock().unwrap().bracketed_paste());
                let data = if bracketed { format!("\x1b[200~{clip}\x1b[201~") } else { clip };
                self.write(&id, data.as_bytes());
            }
            return;
        }
        // Ctrl+C copies when something is selected, otherwise it's an interrupt.
        if ctrl && (is("c") || text == "\u{3}") {
            let sel = self.find_pane(&id).and_then(|p| p.shared.term.lock().unwrap().selected_text());
            if let Some(t) = sel {
                let _ = arboard::Clipboard::new().and_then(|mut c| c.set_text(t));
                if let Some(p) = self.find_pane(&id) {
                    p.shared.term.lock().unwrap().clear_selection();
                }
                self.redraw_pane(&id);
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
            ensure(self);
            self.write(&id, &bytes);
            if let Some(p) = self.find_pane(&id) {
                p.shared.term.lock().unwrap().scroll_to_bottom();
            }
            self.redraw_pane(&id);
        }
    }
}
