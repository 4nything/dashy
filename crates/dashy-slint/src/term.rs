use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use std::sync::Mutex;

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vte::ansi::{Color, NamedColor, Processor};
use dashy_core::pty::PtyRegistry;
use slint::{Rgba8Pixel, SharedPixelBuffer};

pub const FONT_PX: f32 = 15.0;
static APPEARANCE: Mutex<Option<(Arc<fontdue::Font>, f32)>> = Mutex::new(None);

/// Font used by every terminal: a preset name from `crate::fonts`, a family
/// installed in Windows\Fonts, or a path to a .ttf. Falls back to the embedded
/// Cascadia Mono. `px` is the default size (before per-terminal Ctrl +/-).
pub fn set_appearance(name: &str, px: f32) {
    let bytes = crate::fonts::load(name);
    let font = fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default())
        .or_else(|_| fontdue::Font::from_bytes(crate::fonts::EMBEDDED.to_vec(), fontdue::FontSettings::default()))
        .unwrap();
    *APPEARANCE.lock().unwrap() = Some((Arc::new(font), px.clamp(9.0, 28.0)));
}

fn appearance() -> (Arc<fontdue::Font>, f32) {
    if APPEARANCE.lock().unwrap().is_none() {
        set_appearance("", FONT_PX);
    }
    APPEARANCE.lock().unwrap().clone().unwrap()
}
const BG: [u8; 3] = [0x0d, 0x0d, 0x0d];
const FG: [u8; 3] = [0xf0, 0xf0, 0xf0];
const CURSOR: [u8; 3] = [0xa7, 0x8b, 0xfa];
const ANSI: [[u8; 3]; 16] = [
    [0x1a, 0x1a, 0x1a], [0xff, 0x6b, 0x6b], [0x3d, 0xdc, 0x97], [0xff, 0xc8, 0x57],
    [0x6f, 0xb1, 0xfc], [0xb1, 0x8c, 0xff], [0x4f, 0xe3, 0xd7], [0xcb, 0xd0, 0xe0],
    [0x5b, 0x60, 0x79], [0xff, 0x8f, 0x8f], [0x5e, 0xf0, 0xb0], [0xff, 0xd7, 0x7a],
    [0x9c, 0xcb, 0xff], [0xcb, 0xb2, 0xff], [0x7f, 0xf5, 0xeb], [0xf2, 0xf4, 0xff],
];

/// Replies the terminal wants to send (cursor position reports etc.) go
/// straight back into the PTY — cmd.exe asks for one on startup.
#[derive(Clone)]
struct Listener {
    registry: PtyRegistry,
    id: Arc<Mutex<String>>,
}

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        if let Event::PtyWrite(s) = event {
            // Never write on the reader thread: it holds the term lock, and a
            // blocked PTY write (ConPTY waiting for us to drain its output)
            // would freeze the UI thread on that same lock.
            let (reg, id) = (self.registry.clone(), self.id.lock().unwrap().clone());
            std::thread::spawn(move || {
                let _ = reg.write(&id, s.as_bytes());
            });
        }
    }
}

struct Size {
    cols: usize,
    rows: usize,
}
impl Dimensions for Size {
    fn total_lines(&self) -> usize { self.rows }
    fn screen_lines(&self) -> usize { self.rows }
    fn columns(&self) -> usize { self.cols }
}

pub struct TermState {
    term: Term<Listener>,
    parser: Processor,
    font: Arc<fontdue::Font>,
    default_px: f32,
    glyphs: HashMap<char, (fontdue::Metrics, Vec<u8>)>,
    cell_w: f32,
    cell_h: f32,
    ascent: f32,
    px: f32,
    scale: f32,
    font_px: f32,
    area: (f32, f32),
    registry: PtyRegistry,
    pty_id: Arc<Mutex<String>>,
    pub last_output: Instant,
    stop_deadline: Option<Instant>,
}

impl TermState {
    pub fn new(registry: PtyRegistry) -> Self {
        let pty_id = Arc::new(Mutex::new(String::new()));
        let (font, default_px) = appearance();
        let mut s = Self {
            term: Term::new(
                Config { scrolling_history: 5000, ..Config::default() },
                &Size { cols: 120, rows: 32 },
                Listener { registry: registry.clone(), id: pty_id.clone() },
            ),
            parser: Processor::new(),
            font,
            default_px,
            glyphs: HashMap::new(),
            cell_w: 0.0,
            cell_h: 0.0,
            ascent: 0.0,
            px: default_px,
            scale: 1.0,
            font_px: default_px,
            area: (0.0, 0.0),
            registry,
            pty_id,
            last_output: Instant::now(),
            stop_deadline: None,
        };
        s.measure(1.0);
        s
    }

    fn measure(&mut self, scale: f32) {
        self.scale = scale;
        self.px = self.font_px * scale;
        self.glyphs.clear();
        let lm = self.font.horizontal_line_metrics(self.px).unwrap();
        self.cell_w = self.font.metrics('M', self.px).advance_width.round().max(1.0);
        self.cell_h = (lm.new_line_size * 1.15).round().max(1.0);
        self.ascent = lm.ascent + (self.cell_h - lm.new_line_size) / 2.0;
    }

    /// Pick up a changed global font/size; returns the new grid size.
    pub fn reapply(&mut self) -> Option<(usize, usize)> {
        let (font, px) = appearance();
        self.font = font;
        self.default_px = px;
        self.font_px = px;
        self.measure(self.scale);
        None // the UI re-fits cols/rows from the new cell size (see PaneView.cw/ch)
    }

    pub fn cols(&self) -> usize { self.term.columns() }
    pub fn rows(&self) -> usize { self.term.screen_lines() }
    pub fn bracketed_paste(&self) -> bool { self.term.mode().contains(TermMode::BRACKETED_PASTE) }
    pub fn app_cursor(&self) -> bool { self.term.mode().contains(TermMode::APP_CURSOR) }

    pub fn feed(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut self.term, bytes);
        self.last_output = Instant::now();
        // npm/ng/yarn are .cmd shims: Ctrl+C makes cmd ask "Terminate batch
        // job (Y/N)?". During a Stop, answer it (with whatever the localized
        // affirmative letter is) so the user doesn't press Ctrl+C twice.
        if self.stop_deadline.is_some_and(|d| d > Instant::now()) {
            if let Some(yes) = batch_prompt_answer(&self.cursor_line()) {
                self.stop_deadline = None;
                let (reg, id) = (self.registry.clone(), self.pty_id.lock().unwrap().clone());
                std::thread::spawn(move || {
                    let _ = reg.write(&id, format!("{yes}\r").as_bytes());
                });
            }
        }
    }

    pub fn set_pty_id(&self, id: &str) {
        *self.pty_id.lock().unwrap() = id.to_string();
    }

    /// Arm the batch-job auto-answer for 10 s (Stop button or a typed Ctrl+C).
    pub fn begin_stop_window(&mut self) {
        self.stop_deadline = Some(Instant::now() + Duration::from_secs(10));
    }

    /// The whole logical line under the cursor, re-joined across soft wraps.
    pub fn cursor_line(&self) -> String {
        let grid = self.term.grid();
        let cur = grid.cursor.point;
        let cols = self.cols();
        let mut start = cur.line.0;
        while start > grid.topmost_line().0
            && grid[Line(start - 1)][Column(cols - 1)].flags.contains(Flags::WRAPLINE)
        {
            start -= 1;
        }
        let mut text = String::new();
        for l in start..=cur.line.0 {
            let row: String = (0..cols).map(|c| grid[Line(l)][Column(c)].c).collect();
            text.push_str(if l == cur.line.0 { row.trim_end() } else { &row });
        }
        text
    }

    /// Cursor parked after a cmd/PowerShell prompt = idle; anything else = a
    /// foreground process owns the terminal.
    pub fn at_prompt(&self) -> bool {
        is_prompt(&self.cursor_line())
    }

    /// Resize to a physical-pixel area; returns the new (cols, rows) if changed.
    pub fn resize(&mut self, w: f32, h: f32, scale: f32) -> Option<(usize, usize)> {
        if (scale - self.scale).abs() > f32::EPSILON {
            self.measure(scale);
        }
        // A transient 0/negative size (tile being rebuilt) must not shrink the
        // grid to 2x1 nor become the area that zoom later re-applies.
        if w < self.cell_w * 4.0 || h < self.cell_h * 2.0 {
            return None;
        }
        self.area = (w, h);
        let cols = ((w / self.cell_w) as usize).max(2);
        let rows = ((h / self.cell_h) as usize).max(1);
        if cols == self.cols() && rows == self.rows() {
            return None;
        }
        self.term.resize(Size { cols, rows });
        Some((cols, rows))
    }

    /// Cell size in physical px (what the UI divides the pane size by).
    pub fn cell_px(&self) -> (f32, f32) {
        (self.cell_w, self.cell_h)
    }

    /// Fit the grid to an exact column/row count computed by the UI; returns it if it changed.
    pub fn set_grid(&mut self, cols: usize, rows: usize) -> Option<(usize, usize)> {
        let (cols, rows) = (cols.max(2), rows.max(1));
        if cols == self.cols() && rows == self.rows() {
            return None;
        }
        self.term.resize(Size { cols, rows });
        Some((cols, rows))
    }

    pub fn scroll(&mut self, wheel_dy: f32) {
        // Slint wheel delta is in logical px; ~3 lines per notch (120px).
        let lines = (wheel_dy / 40.0).round() as i32;
        if lines != 0 {
            self.term.scroll_display(Scroll::Delta(lines));
        }
    }

    /// Ctrl +/-/0: change this terminal's font size; returns the new grid size.
    pub fn zoom(&mut self, delta: f32) -> Option<(usize, usize)> {
        self.font_px = if delta == 0.0 { self.default_px } else { (self.font_px + delta).clamp(8.0, 40.0) };
        self.measure(self.scale);
        None // the UI re-fits cols/rows from the new cell size (see PaneView.cw/ch)
    }

    fn point_at(&self, x: f32, y: f32) -> (Point, Side) {
        let col = ((x / self.cell_w).max(0.0) as usize).min(self.cols().saturating_sub(1));
        let row = ((y / self.cell_h).max(0.0) as usize).min(self.rows().saturating_sub(1));
        let side = if x / self.cell_w - col as f32 > 0.5 { Side::Right } else { Side::Left };
        let line = row as i32 - self.term.grid().display_offset() as i32;
        (Point::new(Line(line), Column(col)), side)
    }

    /// Mouse selection. phase: 0 down, 1 move, 2 up. x/y physical px.
    pub fn pointer(&mut self, phase: i32, x: f32, y: f32) {
        let (pt, side) = self.point_at(x, y);
        match phase {
            0 => self.term.selection = Some(Selection::new(SelectionType::Simple, pt, side)),
            1 => {
                if let Some(sel) = self.term.selection.as_mut() {
                    sel.update(pt, side);
                }
            }
            _ => {
                // A click without a drag selects nothing.
                if self.term.selection.as_ref().is_some_and(|s| s.is_empty()) {
                    self.term.selection = None;
                }
            }
        }
    }

    pub fn selected_text(&self) -> Option<String> {
        self.term.selection_to_string().filter(|s| !s.is_empty())
    }

    pub fn clear_selection(&mut self) {
        self.term.selection = None;
    }

    pub fn scroll_to_bottom(&mut self) {
        self.term.scroll_display(Scroll::Bottom);
    }

    fn color(&self, c: Color, is_fg: bool) -> [u8; 3] {
        match c {
            Color::Spec(rgb) => [rgb.r, rgb.g, rgb.b],
            Color::Indexed(i) => match i {
                0..=15 => ANSI[i as usize],
                16..=231 => {
                    let n = i - 16;
                    let lv = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
                    [lv(n / 36), lv((n / 6) % 6), lv(n % 6)]
                }
                _ => { let g = 8 + (i - 232) * 10; [g, g, g] }
            },
            Color::Named(n) => match n {
                NamedColor::Foreground | NamedColor::BrightForeground => FG,
                NamedColor::Background => BG,
                NamedColor::Cursor => CURSOR,
                n => {
                    let i = n as usize;
                    if i < 16 { ANSI[i] } else if is_fg { FG } else { BG }
                }
            },
        }
    }

    pub fn render(&mut self, scale: f32) -> SharedPixelBuffer<Rgba8Pixel> {
        if (scale - self.scale).abs() > f32::EPSILON {
            self.measure(scale);
        }
        let (cw, ch) = (self.cell_w as usize, self.cell_h as usize);
        let (w, h) = (self.cols() * cw, self.rows() * ch);
        let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w as u32, h as u32);
        let px = buf.make_mut_slice();
        for p in px.iter_mut() {
            *p = Rgba8Pixel { r: BG[0], g: BG[1], b: BG[2], a: 255 };
        }

        // Collect first: the iterator borrows the term, glyph raster needs &mut self.
        let content = self.term.renderable_content();
        let offset = content.display_offset as i32;
        let cursor = content.cursor.point;
        let selection = content.selection;
        let cells: Vec<_> = content
            .display_iter
            .map(|c| (c.point, c.c, c.fg, c.bg, c.flags))
            .collect();
        let show_cursor = offset == 0;

        for (pt, c, fg, bg, flags) in cells {
            if flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            let row = pt.line.0 + offset;
            if row < 0 || row as usize >= self.rows() {
                continue;
            }
            let (x0, y0) = (pt.column.0 * cw, row as usize * ch);
            let (mut f, mut b) = (self.color(fg, true), self.color(bg, false));
            if flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut f, &mut b);
            }
            let is_cursor = show_cursor && cursor.line == pt.line && cursor.column == pt.column;
            if selection.is_some_and(|r| r.contains(pt)) {
                b = [0x4a, 0x3a, 0x80];
            }
            if is_cursor {
                b = CURSOR;
                f = BG;
            }
            if b != BG {
                for y in y0..(y0 + ch).min(h) {
                    for x in x0..(x0 + cw).min(w) {
                        px[y * w + x] = Rgba8Pixel { r: b[0], g: b[1], b: b[2], a: 255 };
                    }
                }
            }
            if c == ' ' || c == '\0' || flags.contains(Flags::HIDDEN) {
                continue;
            }
            let (px_size, ascent) = (self.px, self.ascent);
            let font = &self.font;
            let (m, bitmap) = self.glyphs.entry(c).or_insert_with(|| font.rasterize(c, px_size));
            let gx = x0 as i32 + m.xmin;
            let gy = y0 as i32 + ascent as i32 - m.ymin - m.height as i32;
            for yy in 0..m.height {
                for xx in 0..m.width {
                    let a = bitmap[yy * m.width + xx] as u32;
                    if a == 0 { continue; }
                    let (x, y) = (gx + xx as i32, gy + yy as i32);
                    if x < 0 || y < 0 || x as usize >= w || y as usize >= h { continue; }
                    let p = &mut px[y as usize * w + x as usize];
                    let mix = |bg: u8, fg: u8| ((fg as u32 * a + bg as u32 * (255 - a)) / 255) as u8;
                    p.r = mix(p.r, f[0]);
                    p.g = mix(p.g, f[1]);
                    p.b = mix(p.b, f[2]);
                }
            }
        }
        buf
    }
}

/// Slint key event -> bytes for the PTY. Ctrl+V is handled by the caller
/// (paste), everything else a shell needs is here.
pub fn encode_key(text: &str, ctrl: bool, shift: bool, alt: bool, st: &TermState) -> Option<Vec<u8>> {
    let _ = shift;
    let app = st.app_cursor();
    let csi = |c: char| -> Vec<u8> {
        if app { format!("\x1bO{c}").into_bytes() } else { format!("\x1b[{c}").into_bytes() }
    };
    let ch = text.chars().next()?;
    // Slint maps special keys into the Unicode private-use area.
    let special: Option<Vec<u8>> = match ch {
        '\u{F700}' => Some(csi('A')),
        '\u{F701}' => Some(csi('B')),
        '\u{F703}' => Some(csi('C')),
        '\u{F702}' => Some(csi('D')),
        '\u{F729}' => Some(csi('H')),
        '\u{F72B}' => Some(csi('F')),
        '\u{F728}' => Some(b"\x1b[3~".to_vec()),
        '\u{F72C}' => Some(b"\x1b[5~".to_vec()),
        '\u{F72D}' => Some(b"\x1b[6~".to_vec()),
        '\n' => Some(b"\r".to_vec()),
        '\u{8}' => Some(b"\x7f".to_vec()),
        _ => None,
    };
    if let Some(s) = special {
        return Some(s);
    }
    // Slint reports bare modifier presses (Shift/Control/Alt/Meta, CapsLock) as
    // control characters U+0010..U+0018; sending them to the PTY echoes ^P ^Q ...
    if ('\u{F700}'..='\u{F8FF}').contains(&ch) || ('\u{10}'..='\u{18}').contains(&ch) {
        return None;
    }
    if ctrl && ch.is_ascii_alphabetic() {
        return Some(vec![(ch.to_ascii_lowercase() as u8) & 0x1f]);
    }
    // cmd/PowerShell have no Meta handling: ESC+char would just print "^[w".
    if alt {
        return None;
    }
    Some(text.as_bytes().to_vec())
}

/// `^(PS\s+)?[A-Za-z]:\[^>]*>` — a cmd.exe / PowerShell prompt anchored at line start.
/// Prefix match on purpose: `C:\proj>npm run d` is still "at a prompt, mid-typing".
pub fn is_prompt(line: &str) -> bool {
    let l = line.strip_prefix("PS ").map(str::trim_start).unwrap_or(line);
    let b = l.as_bytes();
    b.len() >= 4 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' && l[3..].contains('>')
}

/// The affirmative letter of a "(Y/N)?"-shaped question, whatever the locale.
fn batch_prompt_answer(line: &str) -> Option<char> {
    let open = line.rfind('(')?;
    let rest: Vec<char> = line[open + 1..].chars().collect();
    match rest.as_slice() {
        [a, '/', b, ')', '?', ..] if a.is_alphabetic() && b.is_alphabetic() => Some(*a),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompts() {
        assert!(is_prompt(r"C:\proj>"));
        assert!(is_prompt(r"C:\proj>npm run d"));
        assert!(is_prompt(r"PS C:\proj> ls"));
        assert!(!is_prompt("listening on :3000"));
        assert!(!is_prompt(r"C:\proj"));
    }

    #[test]
    fn batch_prompt() {
        assert_eq!(batch_prompt_answer("Terminate batch job (Y/N)?"), Some('Y'));
        assert_eq!(batch_prompt_answer("¿Desea terminar el trabajo por lotes (S/N)?"), Some('S'));
        assert_eq!(batch_prompt_answer(r"C:\x>echo (1)"), None);
    }
}

#[cfg(test)]
mod render_tests {
    use super::*;

    fn ink(buf: &SharedPixelBuffer<Rgba8Pixel>, x0: usize, y0: usize, x1: usize, y1: usize) -> usize {
        let w = buf.width() as usize;
        buf.as_slice()[..]
            .chunks(w)
            .skip(y0)
            .take(y1 - y0)
            .map(|row| row[x0..x1.min(w)].iter().filter(|p| (p.r, p.g, p.b) != (BG[0], BG[1], BG[2])).count())
            .sum()
    }

    #[test]
    fn text_lands_top_left_at_any_scale_and_zoom() {
        for scale in [1.0f32, 1.25, 2.0] {
            let mut t = TermState::new(PtyRegistry::default());
            t.resize(800.0 * scale, 400.0 * scale, scale);
            t.feed(b"hello world\r\nsecond line");
            for zoom in [0.0f32, -3.0, 5.0] {
                t.zoom(zoom);
                let buf = t.render(scale);
                let (cw, ch) = (t.cell_w as usize, t.cell_h as usize);
                // Both lines have ink inside the first columns of rows 0 and 1.
                assert!(ink(&buf, 0, 0, cw * 11, ch) > 20, "row0 empty at scale {scale} zoom {zoom}");
                assert!(ink(&buf, 0, ch, cw * 11, ch * 2) > 20, "row1 empty at scale {scale} zoom {zoom}");
                // And nothing is drawn outside the grid the PTY was told about.
                assert_eq!(buf.width() as usize, t.cols() * cw);
            }
        }
    }

    #[test]
    fn zoom_changes_grid_but_keeps_content() {
        let mut t = TermState::new(PtyRegistry::default());
        t.resize(900.0, 500.0, 1.0);
        t.feed(b"keep me");
        let (c0, r0) = (t.cols(), t.rows());
        t.zoom(-4.0);
        // The UI re-fits the grid from the new cell size, like pane-grid does.
        let (cw, ch) = t.cell_px();
        assert!(t.set_grid((900.0 / cw) as usize, (500.0 / ch) as usize).is_some());
        assert!(t.cols() > c0 && t.rows() > r0);
        let buf = t.render(1.0);
        assert!(ink(&buf, 0, 0, t.cell_w as usize * 7, t.cell_h as usize) > 10);
    }

    #[test]
    fn transient_tiny_size_is_ignored_and_zoom_keeps_grid() {
        let mut t = TermState::new(PtyRegistry::default());
        t.resize(900.0, 500.0, 1.0);
        let (c0, r0) = (t.cols(), t.rows());
        assert!(t.resize(-20.0, -20.0, 1.0).is_none());
        assert!(t.resize(0.0, 0.0, 1.0).is_none());
        assert_eq!((t.cols(), t.rows()), (c0, r0));
        t.zoom(-1.0);
        let (cw, ch) = t.cell_px();
        t.set_grid((900.0 / cw) as usize, (500.0 / ch) as usize);
        assert!(t.cols() >= c0 && t.rows() >= r0);
    }

    /// Experiment: real ConPTY, long output at a narrow width, then widen term + PTY.
    #[test]
    #[ignore]
    fn conpty_reflow_experiment() {
        use dashy_core::pty::SpawnRequest;
        use std::sync::{Arc, Mutex};
        let reg = PtyRegistry::default();
        let term = Arc::new(Mutex::new(TermState::new(reg.clone())));
        term.lock().unwrap().resize(60.0 * 8.0, 20.0 * 18.0, 1.0);
        let (c0, r0) = { let t = term.lock().unwrap(); (t.cols(), t.rows()) };
        eprintln!("start grid {c0}x{r0}");
        term.lock().unwrap().set_pty_id("exp");
        let t2 = term.clone();
        reg.spawn("exp".into(), SpawnRequest { command: "cmd".into(), args: vec![], cwd: "C:\\".into(), env: Default::default(), cols: c0 as u16, rows: r0 as u16 },
            move |b| t2.lock().unwrap().feed(b), |_| {}).unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        let long: String = (0..30).map(|i| format!("word{i:02} ")).collect();
        reg.write("exp", format!("echo {long}\r").as_bytes()).unwrap();
        std::thread::sleep(Duration::from_millis(1000));
        let dump = |t: &TermState, label: &str| {
            eprintln!("--- {label} ({}x{})", t.cols(), t.rows());
            let g = t.term.grid();
            for l in 0..t.rows() as i32 {
                let row: String = (0..t.cols()).map(|c| g[Line(l)][Column(c)].c).collect();
                let w = if g[Line(l)][Column(t.cols() - 1)].flags.contains(Flags::WRAPLINE) { "~" } else { " " };
                if !row.trim().is_empty() { eprintln!("{w}|{}", row.trim_end()); }
            }
        };
        dump(&term.lock().unwrap(), "before");
        let size = term.lock().unwrap().resize(120.0 * 8.0, 20.0 * 18.0, 1.0);
        eprintln!("resize -> {size:?}");
        if let Some((c, r)) = size { reg.resize("exp", c as u16, r as u16).unwrap(); }
        std::thread::sleep(Duration::from_millis(1500));
        dump(&term.lock().unwrap(), "after");
        reg.kill_all();
    }

    #[test]
    fn modifier_keys_send_nothing() {
        let t = TermState::new(PtyRegistry::default());
        for c in '\u{10}'..='\u{18}' {
            assert_eq!(encode_key(&c.to_string(), false, false, false, &t), None, "{:?}", c);
        }
        assert_eq!(encode_key("a", false, false, false, &t), Some(b"a".to_vec()));
    }
}
