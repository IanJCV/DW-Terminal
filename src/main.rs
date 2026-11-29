#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod annotate;
mod chrome;
mod config;
mod dwrite;
mod font;
mod input;
mod launcher;
mod menu;
mod persist;
mod process;
mod quick;
mod renderer;
mod session;
mod settings;
mod sound;
mod sidebar;
mod startup_bg_dxbc;
mod startup_present;
mod theme;
mod ui;

use std::sync::Arc;
use std::time::{Duration, Instant};

use alacritty_terminal::event::Event as TermEvent;
use alacritty_terminal::grid::Scroll;
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::TermMode;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Rgb};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::platform::windows::WindowAttributesExtWindows;
use winit::window::{CursorIcon, Window, WindowId};

use font::{GlyphCache, STYLE_BOLD, STYLE_ITALIC};
use renderer::{Globals, Instance, KIND_COLOR, KIND_CURSOR, KIND_MASK, KIND_RECT, Renderer};
use session::{Proxy, Session, UserEvent, window_size};
use sidebar::{Hit, Mark, Row, Status, TabView};
use theme::{BACKGROUND, TAB_COLORS, Theme, to_linear4};

const PADDING: f32 = 12.0;
/// Finished-task highlight of a background tab: a fast rise, then a slow fade.
const FLASH_IN: f32 = 0.07;
const FLASH_DECAY: f32 = 0.9;
const FLASH_END: f32 = 5.0;
/// Columns kept free at the right of the grid: shifted rows (code, messages, prompt) overflow into them.
const RESERVE_COLS: f32 = 2.0;
/// Inner space between the accent bar and the chevron of user messages and of the prompt, in cells.
const MESSAGE_INDENT: f32 = 3.0;
/// Space under the last grid row, in logical px.
const BOTTOM_PAD: f32 = 6.0;
const FRAME_ANIM: Duration = Duration::from_millis(33);
// UI effects (spinner, breath, caret) run at 60 fps for smooth motion.
const FRAME_UI: Duration = Duration::from_millis(16);
// Output must last this long to count as work: short refresh pings do not flicker the row.
const BURST_MIN: Duration = Duration::from_millis(700);
// Window accent crossfade when the active session changes color.
/// Inner left padding of code blocks, in cells.
const CODE_INDENT: f32 = 2.0;
const ACCENT_FADE: Duration = Duration::from_millis(450);
// A session counts as working while it produced output during this window.
const ACTIVITY_WINDOW: Duration = Duration::from_millis(1200);
// Delay between parking a session and freezing its process: lets an interrupted turn settle.
const PAUSE_DELAY: Duration = Duration::from_millis(1500);
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

pub static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
pub static LOG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// Startup timings, written to %TEMP%\dwterminal.log when DWTERM_LOG is set.
pub fn log_line(label: &str) {
    if !*LOG.get_or_init(|| std::env::var_os("DWTERM_LOG").is_some()) {
        return;
    }
    let ms = START.get().map_or(0.0, |s| s.elapsed().as_secs_f64() * 1000.0);
    let path = std::env::temp_dir().join("dwterminal.log");
    let line = format!("{label}: {ms:.1} ms\n");
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
}

/// DeepWorlds logo, pre-rendered to raw RGBA (assets/icon_256.rgba, from assets/icon.png).
fn app_icon() -> Option<winit::window::Icon> {
    winit::window::Icon::from_rgba(include_bytes!("../assets/icon_256.rgba").to_vec(), 256, 256).ok()
}

fn resize_cursor(d: winit::window::ResizeDirection) -> CursorIcon {
    use winit::window::ResizeDirection as R;
    match d {
        R::East | R::West => CursorIcon::EwResize,
        R::North | R::South => CursorIcon::NsResize,
        R::NorthEast | R::SouthWest => CursorIcon::NeswResize,
        R::NorthWest | R::SouthEast => CursorIcon::NwseResize,
    }
}

/// Shell titles are often a full exe path: keep the file name only.
fn clean_title(title: &str) -> String {
    let t = title.trim();
    if t.contains(['\\', '/']) && !t.contains(" - ") {
        if let Some(name) = t.rsplit(['\\', '/']).next().filter(|n| !n.is_empty()) {
            return name.to_string();
        }
    }
    t.to_string()
}

fn font_px(pt: f32, scale: f32) -> f32 {
    (pt * 96.0 / 72.0 * scale).round()
}

fn rect(x: f32, y: f32, w: f32, h: f32, color: [f32; 4]) -> Instance {
    Instance {
        pos: [x, y],
        size: [w, h],
        uv: [0.0; 4],
        color,
        kind: KIND_RECT,
        _pad: [0; 3],
    }
}

fn resolve(theme: &Theme, colors: &Colors, color: Color, flags: Flags) -> Rgb {
    let idx = match color {
        Color::Spec(rgb) => return rgb,
        Color::Indexed(i) => i as usize,
        Color::Named(n) => {
            let i = n as usize;
            if flags.contains(Flags::DIM) && i < 8 {
                i + NamedColor::DimBlack as usize
            } else if flags.contains(Flags::DIM) && i == NamedColor::Foreground as usize {
                NamedColor::DimForeground as usize
            } else {
                i
            }
        }
    };
    colors[idx].unwrap_or(theme.colors[idx])
}

/// How to (re)start a session: program, extra args and working folder.
#[derive(Clone)]
struct Launch {
    program: String,
    args: Vec<String>,
    cwd: Option<std::path::PathBuf>,
}

struct Tab {
    id: u64,
    /// None until the session is first shown: restored sessions start lazily.
    session: Option<Session>,
    launch: Launch,
    /// Claude conversation id, passed as --session-id then --resume.
    claude_id: Option<String>,
    started_at: std::time::SystemTime,
    /// Title set by the child app (OSC). A user name, if any, wins over it.
    title: String,
    name: Option<String>,
    color: usize,
    last_output: Instant,
    /// Start of the current output burst.
    burst_start: Instant,
    was_working: bool,
    done: bool,
    bell: bool,
    mark: Mark,
    paused: bool,
    pause_at: Option<Instant>,
    /// When a task finished in this session while it was in the background.
    flash_at: Option<Instant>,
}

impl Tab {
    fn new(id: u64, launch: Launch, color: usize) -> Self {
        let title = launch
            .cwd
            .as_ref()
            .map(|d| launcher::folder_name(&d.to_string_lossy()).to_string())
            .unwrap_or_else(|| format!("Session {}", id + 1));
        Self {
            id,
            session: None,
            launch,
            claude_id: None,
            started_at: std::time::SystemTime::now(),
            title,
            name: None,
            color,
            last_output: Instant::now(),
            burst_start: Instant::now(),
            was_working: false,
            done: false,
            bell: false,
            mark: Mark::None,
            paused: false,
            pause_at: None,
            flash_at: None,
        }
    }

    /// Session color, replaced by the mark color once the session is triaged.
    fn accent(&self) -> Rgb {
        if self.mark == Mark::None {
            return TAB_COLORS[self.color];
        }
        let c = self.mark.color();
        Rgb {
            r: (c[0] * 255.0) as u8,
            g: (c[1] * 255.0) as u8,
            b: (c[2] * 255.0) as u8,
        }
    }

    fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.title)
    }

    fn flash_level(&self) -> f32 {
        let Some(at) = self.flash_at else {
            return 0.0;
        };
        let t = at.elapsed().as_secs_f32();
        if t < FLASH_IN {
            t / FLASH_IN
        } else if t < FLASH_END {
            (-(t - FLASH_IN) / FLASH_DECAY).exp()
        } else {
            0.0
        }
    }

    fn working(&self) -> bool {
        self.last_output.elapsed() < ACTIVITY_WINDOW && self.last_output.duration_since(self.burst_start) >= BURST_MIN
    }

    fn status(&self) -> Status {
        if self.working() {
            Status::Working
        } else if self.bell {
            Status::Bell
        } else if self.done {
            Status::Finished
        } else {
            Status::Idle
        }
    }

    /// Freezes or thaws the child process. A frozen Claude uses no CPU and sends no request.
    fn set_paused(&mut self, paused: bool) {
        if self.paused == paused {
            return;
        }
        if let Some(pid) = self.session.as_ref().and_then(|s| s.pid) {
            if process::set_suspended(pid, paused) {
                self.paused = paused;
            }
        }
    }
}

/// Picks the conversation id of a new Claude session and removes the id flags from `args`
/// (start_session adds them back). An explicit --session-id or --resume <id> is kept,
/// --continue becomes the newest conversation of the folder, a bare --resume opens the picker
/// (id found later), anything else gets a fresh id.
fn take_claude_id(args: &mut Vec<String>, cwd: Option<&std::path::Path>, claimed: &[String]) -> Option<String> {
    for flag in ["--session-id", "--resume", "-r"] {
        if let Some(i) = args.iter().position(|a| a == flag) {
            if let Some(id) = args.get(i + 1).filter(|v| !v.starts_with('-')).cloned() {
                args.drain(i..=i + 1);
                return Some(id);
            }
            if flag != "--session-id" {
                return None;
            }
        }
    }
    if let Some(i) = args.iter().position(|a| a == "--continue" || a == "-c") {
        args.remove(i);
        if let Some(id) = cwd.and_then(|c| persist::newest_session(c, None, claimed)) {
            return Some(id);
        }
    }
    Some(uuid::Uuid::new_v4().to_string())
}

/// Starts the process of a tab. Claude gets --resume when its transcript exists, else --session-id.
fn start_session(proxy: &EventLoopProxy<UserEvent>, tab: &mut Tab, cols: usize, rows: usize, cell_w: f32, cell_h: f32) {
    let mut args = tab.launch.args.clone();
    if persist::is_claude(&tab.launch.program) {
        if let Some(id) = &tab.claude_id {
            let resume = tab.launch.cwd.as_deref().is_some_and(|c| persist::transcript_exists(c, id));
            args.push(if resume { "--resume" } else { "--session-id" }.to_string());
            args.push(id.clone());
        }
    }
    let proxy = Proxy {
        proxy: proxy.clone(),
        id: tab.id,
    };
    match Session::spawn(
        proxy,
        tab.launch.program.clone(),
        args,
        cols,
        rows,
        cell_w,
        cell_h,
        tab.launch.cwd.clone(),
    ) {
        Ok(session) => {
            tab.session = Some(session);
            tab.started_at = std::time::SystemTime::now();
            tab.last_output = Instant::now();
            tab.burst_start = Instant::now();
        }
        Err(e) => log_line(&format!("spawn failed: {e}")),
    }
}

/// Unmarked sessions first, then one group per mark, each in creation order.
fn display_order(tabs: &[Tab]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..tabs.len()).filter(|&i| tabs[i].mark == Mark::None).collect();
    for mark in Mark::GROUPS {
        order.extend((0..tabs.len()).filter(|&i| tabs[i].mark == mark));
    }
    order
}

fn build_rows<'a>(tabs: &'a [Tab], active: usize, rename: Option<&'a (usize, String)>, selected: bool) -> Vec<Row<'a>> {
    let mut rows = Vec::with_capacity(tabs.len() + 3);
    let mut group = Mark::None;
    for i in display_order(tabs) {
        let t = &tabs[i];
        if t.mark != group {
            group = t.mark;
            rows.push(Row::Header(group));
        }
        rows.push(Row::Tab(TabView {
            index: i,
            title: t.display_name(),
            status: t.status(),
            mark: t.mark,
            paused: t.paused,
            active: i == active,
            color: to_linear4(t.accent(), 1.0),
            flash: t.flash_level(),
            editing: rename.filter(|r| r.0 == i).map(|r| (r.1.as_str(), selected)),
        }));
    }
    rows
}

struct App {
    start: Instant,
    config: config::Config,
    event_proxy: EventLoopProxy<UserEvent>,
    program: String,
    args: Vec<String>,
    themes: Vec<Theme>,
    theme: usize,
    state: Option<State>,
}

struct State {
    proxy: EventLoopProxy<UserEvent>,
    window: Arc<Window>,
    /// None until the DX12 renderer has booted; `startup` draws the backdrop meanwhile.
    renderer: Option<Renderer>,
    gpu: Option<std::thread::JoinHandle<Renderer>>,
    startup: Option<startup_present::StartupPresent>,
    glyphs: GlyphCache,
    tabs: Vec<Tab>,
    active: usize,
    next_id: u64,
    cols: usize,
    rows: usize,
    sidebar_visible: bool,
    sidebar_width: f32,
    resizing: bool,
    settings_open: bool,
    settings_hover: Option<settings::Hit>,
    quick_hover: bool,
    chrome_hover: Option<chrome::Hit>,
    last_strip_click: Instant,
    /// Session list scroll, eased toward the target for smooth wheel steps.
    list_scroll: f32,
    list_scroll_target: f32,
    reveal_active: bool,
    animate_bg: bool,
    smooth_scroll: bool,
    color_fade: bool,
    /// Vertical offset of the terminal content in px, eased back to 0 after a scroll.
    scroll_frac: f32,
    cursor_icon: CursorIcon,
    accent_from: [f32; 4],
    accent_to: [f32; 4],
    accent_since: Instant,
    hover: Option<Hit>,
    menu: Option<menu::Menu>,
    launcher: Option<launcher::Launcher>,
    /// Links found in the visible grid at the last rebuild, and the one under the mouse.
    links: Vec<annotate::Link>,
    /// Horizontal render offset of each visible row (code and user message padding).
    row_shift: Vec<(f32, usize)>,
    link_hover: Option<usize>,
    rename: Option<(usize, String)>,
    /// The whole name is selected: the next key replaces it.
    rename_selected: bool,
    last_tab_click: (Instant, usize),
    term_instances: Vec<Instance>,
    frame_instances: Vec<Instance>,
    cursor_index: usize,
    dirty: bool,
    focused: bool,
    modifiers: ModifiersState,
    mouse_px: PhysicalPosition<f64>,
    mouse_down: Option<u8>,
    selecting: bool,
    last_click: Instant,
    cursor_target: [f32; 4],
    cursor_smooth: [f32; 4],
    cursor_visible: bool,
    snap_cursor: bool,
    last_frame: Instant,
    font_pt: f32,
    default_pt: f32,
    shown: bool,
    /// DWM hides the window until its first frame is presented (no white client area).
    cloaked: bool,
}

impl State {
    fn scale(&self) -> f32 {
        self.window.scale_factor() as f32
    }

    fn uncloak(&mut self) {
        if std::mem::take(&mut self.cloaked) {
            let _ = startup_present::set_cloaked(&self.window, false);
            log_line("uncloaked");
        }
    }

    fn surface_size(&self) -> (f32, f32) {
        if let Some(renderer) = &self.renderer {
            return renderer.size();
        }
        if let Some(startup) = &self.startup {
            return startup.size();
        }
        let size = self.window.inner_size();
        (size.width as f32, size.height as f32)
    }

    fn backdrop_globals(&self, theme: &Theme, time: f32, accent: [f32; 4]) -> Globals {
        let (w, h) = self.surface_size();
        Globals {
            screen: [w, h],
            // A frozen clock stops the backdrop; the sidebar keeps the real time.
            time: if self.animate_bg { time } else { 0.0 },
            focus: if self.focused { 1.0 } else { 0.0 },
            cursor: if self.cursor_visible {
                self.cursor_smooth
            } else {
                [-1000.0, -1000.0, 0.0, 0.0]
            },
            bg: to_linear4(theme.colors[BACKGROUND], 1.0),
            accent,
            accent2: to_linear4(theme.accent2, 1.0),
            ui_time: time,
            _pad: [0.0; 3],
            text_ratios: self.glyphs.text_params().0,
            text_contrast: [self.glyphs.text_params().1, 0.0, 0.0, 0.0],
        }
    }

    fn layout(&self) -> sidebar::Layout {
        let h = self.surface_size().1;
        let rows = build_rows(&self.tabs, self.active, self.rename.as_ref(), self.rename_selected);
        sidebar::Layout::new(
            self.sidebar_visible,
            self.sidebar_width,
            h,
            self.scale(),
            self.glyphs.cell_h,
            &rows,
            self.list_scroll,
        )
    }

    fn sidebar_px(&self) -> f32 {
        if self.sidebar_visible {
            (self.sidebar_width.clamp(sidebar::MIN_WIDTH, sidebar::MAX_WIDTH) * self.scale()).round()
        } else {
            0.0
        }
    }

    fn quick_rect(&self) -> ui::Rect {
        let c = self.chrome();
        quick::rect(
            c.buttons_x() - (8.0 * self.scale()).round(),
            c.height(),
            self.scale(),
            &self.glyphs,
            self.tabs[self.active].mark,
        )
    }

    fn on_quick(&self, x: f32, y: f32) -> bool {
        ui::inside(self.quick_rect(), x, y)
    }

    fn menu_layout(&self, m: &menu::Menu) -> menu::Layout {
        let (w, h) = self.surface_size();
        menu::Layout::new(m.anchor, (w, h), self.scale(), &self.glyphs)
    }

    fn refresh_title(&self) {
        let title = format!("{} — DW Terminal", self.tabs[self.active].display_name());
        self.window.set_title(&title);
    }

    fn start_rename(&mut self, i: usize) {
        self.rename = Some((i, self.tabs[i].display_name().to_string()));
        self.rename_selected = true;
        self.window.request_redraw();
    }

    /// An empty name gives the title back to the child app.
    fn commit_rename(&mut self) {
        if let Some((i, buffer)) = self.rename.take() {
            let name = buffer.trim();
            self.tabs[i].name = (!name.is_empty()).then(|| name.to_string());
            self.refresh_title();
            self.window.request_redraw();
            self.persist();
        }
    }

    fn schedule_pause(&mut self, i: usize) {
        let t = &mut self.tabs[i];
        if t.mark.parks() && !t.paused {
            t.pause_at = Some(Instant::now() + PAUSE_DELAY);
        }
    }

    fn set_mark(&mut self, i: usize, mark: Mark) {
        let active = self.active;
        // The row moves to another group: keep the active one in view.
        self.reveal_active |= i == active;
        let t = &mut self.tabs[i];
        t.mark = mark;
        if mark.parks() {
            // Esc interrupts the running Claude turn, so a parked session stops spending tokens.
            if t.status() == Status::Working {
                if let Some(session) = &t.session {
                    session.write(b"\x1b".as_slice());
                }
            }
            if i != active {
                t.pause_at = Some(Instant::now() + PAUSE_DELAY);
            }
        } else {
            t.pause_at = None;
            t.set_paused(false);
        }
        self.window.request_redraw();
        self.persist();
    }

    /// Freezes parked sessions whose delay ran out. Returns the next deadline.
    fn run_pauses(&mut self) -> Option<Instant> {
        let now = Instant::now();
        let active = self.active;
        let mut next: Option<Instant> = None;
        let mut changed = false;
        for (i, t) in self.tabs.iter_mut().enumerate() {
            let Some(at) = t.pause_at else { continue };
            if i == active {
                t.pause_at = None;
                continue;
            }
            if now >= at {
                if t.last_output.elapsed() < ACTIVITY_WINDOW {
                    // Still printing: wait until the session is quiet.
                    t.pause_at = Some(now + PAUSE_DELAY);
                } else {
                    t.set_paused(true);
                    t.pause_at = None;
                    changed = true;
                }
            }
            if let Some(at) = t.pause_at {
                next = Some(next.map_or(at, |n: Instant| n.min(at)));
            }
        }
        if changed {
            self.window.request_redraw();
        }
        next
    }

    fn settings_layout(&self, themes: usize) -> settings::Layout {
        let (w, h) = self.surface_size();
        settings::Layout::new(w, h, self.scale(), self.glyphs.cell_h, themes)
    }

    fn toggle_settings(&mut self) {
        self.settings_open = !self.settings_open;
        self.settings_hover = None;
        self.hover = None;
        self.window.request_redraw();
    }

    /// Accent of the active session: cursor, halo, selection and backdrop follow it.
    /// Displayed accent: eases from the previous session color to the current one.
    fn accent_now(&self) -> [f32; 4] {
        if !self.color_fade {
            return self.accent_to;
        }
        let k = (self.accent_since.elapsed().as_secs_f32() / ACCENT_FADE.as_secs_f32()).min(1.0);
        let k = k * k * (3.0 - 2.0 * k);
        std::array::from_fn(|i| self.accent_from[i] + (self.accent_to[i] - self.accent_from[i]) * k)
    }

    /// Starts a crossfade when the target accent changes (new session, new mark).
    fn update_accent(&mut self) {
        let target = to_linear4(self.tabs[self.active].accent(), 1.0);
        if target != self.accent_to {
            self.accent_from = self.accent_now();
            self.accent_to = target;
            self.accent_since = Instant::now();
        }
    }

    fn accent_fading(&self) -> bool {
        self.color_fade && self.accent_since.elapsed() < ACCENT_FADE
    }

    /// First palette color that no open session uses.
    fn free_color(&self) -> usize {
        (0..TAB_COLORS.len())
            .find(|c| !self.tabs.iter().any(|t| t.color == *c))
            .unwrap_or(self.next_id as usize % TAB_COLORS.len())
    }

    fn set_cursor_icon(&mut self, icon: CursorIcon) {
        if icon != self.cursor_icon {
            self.cursor_icon = icon;
            self.window.set_cursor(icon);
        }
    }

    /// Top-left of the terminal grid: right of the sidebar, under the title strip.
    /// The grid hangs from the bottom of the window: the part of a row left over goes under the title strip.
    fn origin(&self) -> (f32, f32) {
        let p = (PADDING * self.scale()).round();
        let (_, h) = self.surface_size();
        let top = (chrome::TITLE_H * self.scale()).round();
        let bottom = (BOTTOM_PAD * self.scale()).round();
        let left_over = (h - top - bottom - self.rows as f32 * self.glyphs.cell_h).max(0.0).floor();
        (self.sidebar_px() + p, top + left_over)
    }

    fn chrome(&self) -> chrome::Chrome {
        let (w, h) = self.surface_size();
        chrome::Chrome::new(w, h, self.scale(), self.sidebar_px())
    }

    fn session(&self) -> &Session {
        self.tabs[self.active].session.as_ref().expect("the active session is started")
    }

    fn grid_size(&self) -> (usize, usize) {
        let (w, h) = self.surface_size();
        let (ox, _) = self.origin();
        let pad = (PADDING * self.scale()).round();
        let top = (chrome::TITLE_H * self.scale()).round();
        let bottom = (BOTTOM_PAD * self.scale()).round();
        let cols = ((w - ox - pad) / self.glyphs.cell_w - RESERVE_COLS).floor().max(2.0) as usize;
        let rows = ((h - top - bottom) / self.glyphs.cell_h).floor().max(1.0) as usize;
        (cols, rows)
    }

    fn mark_dirty(&mut self) {
        self.dirty = true;
        self.window.request_redraw();
    }

    fn cell_at(&self, pos: PhysicalPosition<f64>) -> (usize, usize) {
        let (ox, oy) = self.origin();
        let col = ((pos.x as f32 - ox) / self.glyphs.cell_w).max(0.0) as usize;
        let row = ((pos.y as f32 - oy) / self.glyphs.cell_h).max(0.0) as usize;
        (col.min(self.cols - 1), row.min(self.rows - 1))
    }

    /// Grid point (history-aware) and cell side under a pixel position.
    fn grid_point(&self, pos: PhysicalPosition<f64>) -> (Point, Side) {
        let (col, row) = self.cell_at(pos);
        let (ox, _) = self.origin();
        let in_cell = (pos.x as f32 - ox) / self.glyphs.cell_w - col as f32;
        let side = if in_cell < 0.5 { Side::Left } else { Side::Right };
        let offset = self.session().term.lock().grid().display_offset() as i32;
        (Point::new(Line(row as i32 - offset), Column(col)), side)
    }

    /// Link under a pixel position in the terminal area.
    fn link_at(&self, pos: PhysicalPosition<f64>) -> Option<usize> {
        if (pos.x as f32) < self.origin().0 {
            return None;
        }
        let (_, row) = self.cell_at(pos);
        let (dx, from) = self.row_shift.get(row).copied().unwrap_or((0.0, 0));
        let raw = ((pos.x as f32 - self.origin().0) / self.glyphs.cell_w).max(0.0) as usize;
        let col = if raw >= from {
            ((pos.x as f32 - self.origin().0 - dx) / self.glyphs.cell_w).max(0.0) as usize
        } else {
            raw
        };
        self.links.iter().position(|l| l.row == row && col >= l.start && col < l.end)
    }

    fn mode(&self) -> TermMode {
        *self.session().term.lock().mode()
    }

    fn spawn_tab(&mut self, _proxy: &EventLoopProxy<UserEvent>, program: &str, args: &[String], cwd: Option<&std::path::Path>) {
        let id = self.next_id;
        self.next_id += 1;
        let cwd = cwd.map(std::path::Path::to_path_buf).or_else(|| std::env::current_dir().ok());
        let mut args = args.to_vec();
        let mut claude_id = None;
        if persist::is_claude(program) {
            let claimed: Vec<String> = self.tabs.iter().filter_map(|t| t.claude_id.clone()).collect();
            claude_id = take_claude_id(&mut args, cwd.as_deref(), &claimed);
        }
        let mut tab = Tab::new(
            id,
            Launch {
                program: program.to_string(),
                args,
                cwd,
            },
            self.free_color(),
        );
        tab.claude_id = claude_id;
        start_session(&self.proxy, &mut tab, self.cols, self.rows, self.glyphs.cell_w, self.glyphs.cell_h);
        if tab.session.is_some() {
            self.tabs.push(tab);
            self.activate(self.tabs.len() - 1);
            self.persist();
        }
    }

    /// Saves every session for the next launch. Resolves the conversation id of sessions opened with the picker.
    fn persist(&mut self) {
        let claimed: Vec<String> = self.tabs.iter().filter_map(|t| t.claude_id.clone()).collect();
        for t in &mut self.tabs {
            if t.claude_id.is_none() && t.session.is_some() && persist::is_claude(&t.launch.program) {
                if let Some(cwd) = t.launch.cwd.as_deref() {
                    t.claude_id = persist::newest_session(cwd, Some(t.started_at), &claimed);
                    if t.claude_id.is_some() {
                        t.launch.args.retain(|a| a != "--resume");
                    }
                }
            }
        }
        let saved: Vec<persist::Saved> = self
            .tabs
            .iter()
            .map(|t| persist::Saved {
                claude_id: t.claude_id.clone(),
                program: t.launch.program.clone(),
                cwd: t.launch.cwd.clone(),
                name: t.name.clone(),
                title: Some(t.title.clone()),
                mark: t.mark,
                color: t.color,
            })
            .collect();
        persist::save(&saved, self.active);
    }

    fn activate(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        self.scroll_frac = 0.0;
        if self.tabs[index].session.is_none() {
            let (cols, rows, cw, ch) = (self.cols, self.rows, self.glyphs.cell_w, self.glyphs.cell_h);
            start_session(&self.proxy, &mut self.tabs[index], cols, rows, cw, ch);
            if self.tabs[index].session.is_none() {
                return;
            }
        }
        let previous = self.active;
        if previous != index && previous < self.tabs.len() {
            self.schedule_pause(previous);
        }
        self.active = index;
        self.selecting = false;
        self.reveal_active = true;
        let tab = &mut self.tabs[index];
        tab.done = false;
        tab.bell = false;
        tab.pause_at = None;
        tab.set_paused(false);
        self.refresh_title();
        self.snap_cursor = true;
        self.mark_dirty();
    }

    fn close_tab(&mut self, index: usize) -> bool {
        if index >= self.tabs.len() {
            return !self.tabs.is_empty();
        }
        // A frozen child cannot handle the console close event: thaw it first.
        self.tabs[index].set_paused(false);
        self.tabs.remove(index);
        self.menu = None;
        self.rename = None;
        if self.tabs.is_empty() {
            self.persist();
            return false;
        }
        if self.active > index || self.active >= self.tabs.len() {
            self.active = self.active.saturating_sub(1).min(self.tabs.len() - 1);
        }
        let active = self.active;
        // Force the switch: the old active index may now point to another session.
        self.active = usize::MAX;
        self.activate(active);
        self.persist();
        true
    }

    fn relayout(&mut self) {
        let (cols, rows) = self.grid_size();
        self.cols = cols;
        self.rows = rows;
        let (cw, ch) = (self.glyphs.cell_w, self.glyphs.cell_h);
        for tab in &mut self.tabs {
            if let Some(session) = &mut tab.session {
                session.resize(cols, rows, cw, ch);
            }
        }
        self.snap_cursor = true;
        self.mark_dirty();
    }

    fn set_font(&mut self, pt: f32) {
        self.font_pt = pt.clamp(6.0, 40.0);
        self.glyphs.set_size(font_px(self.font_pt, self.scale()));
        self.relayout();
    }

    fn start_selection(&mut self) {
        let (point, side) = self.grid_point(self.mouse_px);
        let now = Instant::now();
        let double = now.duration_since(self.last_click) < Duration::from_millis(400);
        self.last_click = now;
        let ty = if double { SelectionType::Semantic } else { SelectionType::Simple };
        self.session().term.lock().selection = Some(Selection::new(ty, point, side));
        self.selecting = true;
        self.mark_dirty();
    }

    /// Selects the whole link and copies its text.
    fn select_link(&mut self, i: usize) {
        let (row, start, end, text) = {
            let l = &self.links[i];
            (l.row, l.start, l.end, l.url.clone())
        };
        {
            let mut term = self.session().term.lock();
            let line = Line(row as i32 - term.grid().display_offset() as i32);
            let mut sel = Selection::new(SelectionType::Simple, Point::new(line, Column(start)), Side::Left);
            sel.update(Point::new(line, Column(end.saturating_sub(1))), Side::Right);
            term.selection = Some(sel);
        }
        let _ = arboard::Clipboard::new().and_then(|mut c| c.set_text(text));
        self.mark_dirty();
    }

    /// Returns false when nothing is selected.
    fn copy_selection(&mut self) -> bool {
        let text = self.session().term.lock().selection_to_string();
        let Some(text) = text.filter(|t| !t.is_empty()) else {
            return false;
        };
        let _ = arboard::Clipboard::new().and_then(|mut c| c.set_text(text));
        true
    }

    /// Pastes the clipboard: files as their paths, text as a bracketed paste, anything else
    /// (a screenshot) as Alt+V, the Claude Code shortcut that attaches the clipboard image.
    fn paste(&mut self) -> bool {
        let Ok(mut clipboard) = arboard::Clipboard::new() else {
            return false;
        };
        if let Ok(files) = clipboard.get().file_list() {
            if !files.is_empty() {
                let paths: Vec<String> = files
                    .iter()
                    .map(|f| {
                        let p = f.to_string_lossy();
                        if p.contains(' ') { format!("\"{p}\"") } else { p.to_string() }
                    })
                    .collect();
                self.paste_text(&paths.join(" "));
                return true;
            }
        }
        match clipboard.get_text() {
            Ok(text) => self.paste_text(&text),
            Err(_) => self.session().write(b"\x1bv".as_slice()),
        }
        true
    }

    fn paste_text(&self, text: &str) {
        let text = text.replace("\r\n", "\r").replace('\n', "\r");
        if self.mode().contains(TermMode::BRACKETED_PASTE) {
            self.session()
                .write(format!("\x1b[200~{}\x1b[201~", text.replace('\x1b', "")).into_bytes());
        } else {
            self.session().write(text.into_bytes());
        }
    }

    fn scroll(&mut self, lines: i32) {
        if lines == 0 {
            return;
        }
        let mode = self.mode();
        if mode.intersects(TermMode::MOUSE_MODE) {
            let (col, row) = self.cell_at(self.mouse_px);
            let button = if lines > 0 { 64 } else { 65 };
            for _ in 0..lines.abs() {
                if let Some(b) = input::encode_mouse(button, col, row, true, mode) {
                    self.session().write(b);
                }
            }
        } else if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
            let seq: &[u8] = if lines > 0 { b"\x1bOA" } else { b"\x1bOB" };
            self.session().write(seq.repeat(lines.unsigned_abs() as usize));
        } else {
            let moved = {
                let mut term = self.session().term.lock();
                let before = term.grid().display_offset() as i32;
                term.scroll_display(Scroll::Delta(lines));
                term.grid().display_offset() as i32 - before
            };
            // The content jumps at once, then is drawn from its old place and eased to the new one.
            if self.smooth_scroll && moved != 0 {
                let limit = self.rows as f32 * self.glyphs.cell_h;
                self.scroll_frac = (self.scroll_frac - moved as f32 * self.glyphs.cell_h).clamp(-limit, limit);
            }
            self.mark_dirty();
        }
    }

    fn rebuild(&mut self, theme: &Theme) {
        self.term_instances.clear();
        let (ox, oy) = self.origin();
        let (cw, ch) = (self.glyphs.cell_w, self.glyphs.cell_h);
        let term = self.session().term.clone();
        let term = term.lock();
        let content = term.renderable_content();
        let offset = content.display_offset as i32;
        let colors = content.colors;
        let default_bg = colors[BACKGROUND].unwrap_or(theme.colors[BACKGROUND]);

        let mut overlay: Vec<Instance> = Vec::with_capacity(4096);
        let cursor = content.cursor;
        let cursor_row = cursor.point.line.0 + offset;
        let cursor_col = cursor.point.column.0;
        let block_cursor = self.focused && cursor.shape == CursorShape::Block;
        let selection = content.selection;
        let accent = self.tabs[self.active].accent();
        let s = self.scale();

        // Pass 1: visible cells, row by row.
        struct Visible {
            row: usize,
            col: usize,
            point: Point,
            c: char,
            fg: Color,
            bg: Color,
            flags: Flags,
        }
        let mut visible: Vec<Visible> = Vec::with_capacity(self.rows * self.cols);
        let mut grid: Vec<Vec<annotate::Cell>> = vec![Vec::with_capacity(self.cols); self.rows];
        for indexed in content.display_iter {
            let row = indexed.point.line.0 + offset;
            if row < 0 || row as usize >= self.rows {
                continue;
            }
            let cell = indexed.cell;
            grid[row as usize].push(annotate::Cell {
                c: cell.c,
                fg: cell.fg,
                bg: cell.bg,
            });
            visible.push(Visible {
                row: row as usize,
                col: indexed.point.column.0,
                point: indexed.point,
                c: cell.c,
                fg: cell.fg,
                bg: cell.bg,
                flags: cell.flags,
            });
        }

        // Pass 2: code blocks get a frame and the theme syntax palette; links get a color or a chip.
        // Diffs get the code frame too; code detection does not apply inside them.
        let diffs = annotate::diff_blocks(&grid);
        let mut in_diff = vec![false; self.rows];
        for d in &diffs {
            in_diff[d.first..=d.last].fill(true);
        }
        let mut blocks: Vec<annotate::CodeBlock> =
            annotate::code_blocks(&grid).into_iter().filter(|b| !(b.first..=b.last).any(|r| in_diff[r])).collect();
        blocks.extend(diffs);
        let frame_right = ox + (self.cols as f32 - 1.5) * cw;
        let mut links = annotate::links(&grid);
        let input_top = annotate::input_box(&grid).map_or(grid.len(), |(t, _)| t);
        let spans = annotate::code_spans(&grid, input_top, &links);
        links.extend(spans);
        let hover_url = self.link_hover.and_then(|h| self.links.get(h)).map(|l| l.url.clone());
        // An artifact chip is as wide as its label; the rest of the URL is hidden and not clickable.
        let mut hidden: Vec<(usize, usize, usize)> = Vec::new();
        for l in links.iter_mut().filter(|l| l.artifact) {
            let label_cells = annotate::artifact_label(&l.url).chars().count() + 3;
            hidden.push((l.row, l.start, l.end));
            l.end = (l.start + label_cells).min(l.end);
        }
        let mut in_code = vec![false; self.rows];
        let fg_default = to_linear4(theme.colors[theme::FOREGROUND], 1.0);
        // Rows drawn shifted right: code gets a tab of inner padding, user messages one cell.
        // (offset, first shifted column) per row: the response bullet left of the code stays in place.
        let mut shift = vec![(0.0f32, 0usize); self.rows];
        // Wide padding next to blank rows, thin when text touches a block.
        let blank = |r: Option<usize>| {
            r.and_then(|r| grid.get(r))
                .is_none_or(|row| row.iter().all(|c| c.c.is_whitespace() || c.c == '\0'))
        };
        for b in &blocks {
            in_code[b.first..=b.last].fill(true);
            shift[b.first..=b.last].fill((CODE_INDENT * cw, b.col));
            // The bar starts half a cell before the code column, clear of the response bullet;
            // the frame stops short of the right edge.
            let x0 = ox + (b.col as f32 - 0.5).max(0.25) * cw;
            let x1 = frame_right;
            let pad = |r: Option<usize>| (ch * if blank(r) { 0.35 } else { 0.1 }).round();
            let y0 = oy + b.first as f32 * ch - pad(b.first.checked_sub(1));
            let y1 = oy + (b.last + 1) as f32 * ch + pad(Some(b.last + 1));
            self.term_instances.push(ui::rounded(
                [x0, y0, x1 - x0, y1 - y0],
                (6.0 * s).round(),
                ui::alpha(fg_default, 0.045),
            ));
            let bar = (2.5 * s).round().max(2.0);
            self.term_instances.push(ui::rounded(
                [x0, y0 + (4.0 * s).round(), bar, y1 - y0 - (8.0 * s).round()],
                bar * 0.5,
                to_linear4(accent, 0.55),
            ));
        }
        // User messages: a soft card in the session color replaces Claude's flat gray bar.
        let users = annotate::user_blocks(&grid);
        let mut user_bg: Vec<Option<Color>> = vec![None; self.rows];
        for u in &users {
            user_bg[u.first..=u.last].fill(Some(u.bg));
            shift[u.first..=u.last].fill(((MESSAGE_INDENT * cw).round(), 0));
            // Soft card in the session color, seamless with the backdrop; generous padding around the text.
            let pad = |r: Option<usize>| (ch * if blank(r) { 0.35 } else { 0.1 }).round();
            let top = pad(u.first.checked_sub(1));
            let bottom = pad(Some(u.last + 1));
            let card = [
                ox - (4.0 * s).round(),
                oy + u.first as f32 * ch - top,
                (self.cols as f32 + RESERVE_COLS) * cw + (4.0 * s).round(),
                (u.last - u.first + 1) as f32 * ch + top + bottom,
            ];
            self.term_instances
                .push(ui::rounded(card, (8.0 * s).round(), to_linear4(accent, 0.09)));
            let bar = (2.5 * s).round().max(2.0);
            self.term_instances.push(ui::rounded(
                [
                    card[0] + (9.0 * s).round(),
                    card[1] + (6.0 * s).round(),
                    bar,
                    card[3] - (12.0 * s).round(),
                ],
                bar * 0.5,
                to_linear4(accent, 0.85),
            ));
        }
        // Claude's prompt: a dark card with a ring in the session color replaces the two rules,
        // and the mode line under it sits on a pill tinted by the mode.
        let input = annotate::input_box(&grid);
        // The mode line under the prompt is drawn in the card header instead (row, target row, x offset).
        // Skipped when more text follows it, such as the slash command list.
        let mut moved: Option<(usize, usize, f32)> = None;
        if let Some((top, bottom)) = input {
            // The mode goes on the prompt line, right-aligned, when the typed text leaves room;
            // otherwise on the free line above it (the hidden top rule).
            let mode = bottom + 1;
            let alone = grid.iter().skip(mode + 1).all(|r| annotate::text_span(r).is_none());
            let mut header = false;
            if let Some((a, b)) = grid.get(mode).and_then(|r| annotate::text_span(r)).filter(|_| alone) {
                let start = self.cols.saturating_sub(b - a + 1 + 2);
                let typed_end = grid.get(top + 1).and_then(|r| annotate::text_span(r)).map_or(0, |(_, e)| e);
                let target = if typed_end + 3 < start {
                    top + 1
                } else {
                    header = true;
                    top
                };
                moved = Some((mode, target, (start as f32 - a as f32) * cw));
            }
            // A soft panel from the prompt down to the bottom edge of the window.
                        let y0 = oy + top as f32 * ch + if header { 0.0 } else { (ch * 0.5).round() } + (ch * 0.5).round();
            let (_, win_h) = self.surface_size();
            // The soft rounded panel from the prompt to the bottom edge of the window.
            let radius = (10.0 * s).round();
            let card = [ox - (10.0 * s).round(), y0, (self.cols as f32 + RESERVE_COLS) * cw + (20.0 * s).round(), win_h - y0 + radius];
            let tint = if self.focused { to_linear4(accent, 0.07) } else { ui::alpha(fg_default, 0.04) };
            self.term_instances.push(ui::rounded(card, radius, tint));
            if bottom > top + 1 {
                shift[top + 1..bottom].fill(((MESSAGE_INDENT * cw).round(), 0));
            }
        }
        let prompt_rows = input.filter(|_| moved.is_some());
        let prompt_dy = |row: usize| {
            if prompt_rows.is_some_and(|(t, b)| row >= t && row <= b) {
                (ch * 0.5).round()
            } else {
                0.0
            }
        };
        let bullets = annotate::bullets(&grid, &in_code);
        let in_link = |row: usize, col: usize| links.iter().position(|l| l.row == row && col >= l.start && col < l.end);

        for v in &visible {
            let (row, col, flags) = (v.row, v.col, v.flags);
            if flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                continue;
            }
            let (dx, from) = shift[row];
            let mut x = ox + col as f32 * cw + if col >= from { dx } else { 0.0 };
            let mut y = oy + row as f32 * ch + prompt_dy(row);
            if let Some((_, dst, mdx)) = moved.filter(|m| m.0 == row) {
                x += mdx;
                y = oy + dst as f32 * ch + prompt_dy(dst);
            }
            let mut fg = resolve(theme, colors, v.fg, flags);
            if in_code[row] {
                if let Some(slot) = annotate::syntax_slot(v.fg) {
                    fg = theme.syntax[slot];
                }
            }
            // The chip drawn below replaces the raw URL text; its cell backgrounds stay.
            let hide = hidden.iter().any(|&(r, a, b)| r == row && col >= a && col < b);
            let link = in_link(row, col);
            if link.is_some_and(|i| !links[i].copy) {
                fg = accent;
            }
            let mut bg = resolve(theme, colors, v.bg, flags);
            let mut bg_default = matches!(v.bg, Color::Named(NamedColor::Background)) || user_bg[row] == Some(v.bg);
            let mut c = v.c;
            if bullets.contains(&(row, col)) {
                c = '•';
                fg = accent;
            } else if c == '❯' && col == 0 && (user_bg[row].is_some() || input.is_some_and(|(t, b)| row > t && row < b)) {
                fg = accent;
            } else if c == '─' && input.is_some_and(|(t, b)| row == t || row == b) {
                // The card replaces the rules of the input box.
                c = ' ';
            }
            if flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
                bg_default = false;
            }
            let width = if flags.contains(Flags::WIDE_CHAR) { 2.0 * cw } else { cw };
            // Default background stays transparent so the animated backdrop shows through.
            if !bg_default {
                // Diff lines are padded to the full width: their color stops at the frame.
                let width = if in_diff[row] { width.min(frame_right - x).max(0.0) } else { width };
                self.term_instances.push(rect(x, y, width, ch, to_linear4(bg, 1.0)));
            }
            if selection.is_some_and(|sel| sel.contains(v.point)) {
                self.term_instances.push(rect(x, y, width, ch, to_linear4(accent, 0.38)));
            }
            if hide {
                continue;
            }
            if block_cursor && row as i32 == cursor_row && col == cursor_col {
                fg = default_bg;
            }
            if let Some(q) = annotate::block_quadrants(c) {
                let (hw, hh) = ((width * 0.5).round(), (ch * 0.5).round());
                for (bit, qx, qy, qw, qh) in [
                    (1, 0.0, 0.0, hw, hh),
                    (2, hw, 0.0, width - hw, hh),
                    (4, 0.0, hh, hw, ch - hh),
                    (8, hw, hh, width - hw, ch - hh),
                ] {
                    if q & bit != 0 {
                        overlay.push(rect(x + qx, y + qy, qw, qh, to_linear4(fg, 1.0)));
                    }
                }
            } else if c != ' ' && c != '\0' && !flags.contains(Flags::HIDDEN) {
                let style = (flags.contains(Flags::BOLD) as u8 * STYLE_BOLD) | (flags.contains(Flags::ITALIC) as u8 * STYLE_ITALIC);
                if let Some(g) = self.glyphs.get(c, style) {
                    overlay.push(Instance {
                        pos: [x + g.left, y + g.top],
                        size: [g.atlas[2], g.atlas[3]],
                        uv: g.atlas,
                        color: to_linear4(fg, 1.0),
                        kind: if g.color { KIND_COLOR } else { KIND_MASK },
                        _pad: [0; 3],
                    });
                }
            }
            let t = (ch / 16.0).max(1.0).round();
            let hovered_link = link.is_some_and(|i| Some(&links[i].url) == hover_url.as_ref());
            if flags.intersects(Flags::ALL_UNDERLINES) || hovered_link {
                overlay.push(rect(x, y + ch - 2.0 * t, width, t, to_linear4(fg, 1.0)));
            }
            if flags.contains(Flags::STRIKEOUT) {
                overlay.push(rect(x, y + (ch * 0.55).round(), width, t, to_linear4(fg, 1.0)));
            }
        }

        // Inline code: a faint chip, brighter under the mouse; a click copies it.
        for l in links.iter().filter(|l| l.copy) {
            let (dx, from) = shift[l.row];
            let x = ox + l.start as f32 * cw + if l.start >= from { dx } else { 0.0 };
            let hot = Some(&l.url) == hover_url.as_ref();
            let pad = (3.0 * s).round();
            let chip = [x - pad, oy + l.row as f32 * ch + (1.0 * s).round(), (l.end - l.start) as f32 * cw + 2.0 * pad, ch - (2.0 * s).round()];
            self.term_instances.push(ui::rounded(chip, (4.0 * s).round(), ui::alpha(fg_default, if hot { 0.12 } else { 0.05 })));
        }
        // Artifact links: a chip in place of the URL.
        for (i, l) in links.iter().enumerate().filter(|(_, l)| l.artifact) {
            let (dx, from) = shift[l.row];
            let x = ox + l.start as f32 * cw + if l.start >= from { dx } else { 0.0 };
            let w = (l.end - l.start) as f32 * cw;
            let y = oy + l.row as f32 * ch;
            let hot = self.link_hover == Some(i);
            let chip = [x, y + (1.0 * s).round(), w, ch - (2.0 * s).round()];
            overlay.push(ui::rounded(
                chip,
                (chip[3] * 0.5).round(),
                to_linear4(accent, if hot { 0.30 } else { 0.16 }),
            ));
            let label = format!("↗ {}", annotate::artifact_label(&l.url));
            ui::text(
                &mut overlay,
                &mut self.glyphs,
                x + cw * 0.5,
                y,
                &label,
                to_linear4(accent, 1.0),
                w - cw,
                STYLE_BOLD,
            );
        }
        self.links = links;
        self.row_shift = shift;

        self.cursor_visible = cursor.shape != CursorShape::Hidden && cursor_row >= 0 && content.mode.contains(TermMode::SHOW_CURSOR);
        let (sdx, sfrom) = usize::try_from(cursor_row).ok().and_then(|r| self.row_shift.get(r).copied()).unwrap_or((0.0, 0));
        let cx = ox + cursor_col as f32 * cw + if cursor_col >= sfrom { sdx } else { 0.0 };
        let cy = oy + cursor_row as f32 * ch + if cursor_row >= 0 { prompt_dy(cursor_row as usize) } else { 0.0 };
        let thin = (ch / 9.0).max(2.0).round();
        self.cursor_target = match cursor.shape {
            CursorShape::Beam => [cx, cy, thin, ch],
            CursorShape::Underline => [cx, cy + ch - thin, cw, thin],
            _ => [cx, cy, cw, ch],
        };
        // Placeholder slot; animate() writes the smoothed cursor quad here.
        self.cursor_index = self.term_instances.len();
        self.term_instances.push(rect(0.0, 0.0, 0.0, 0.0, [0.0; 4]));
        self.term_instances.extend(overlay);
        drop(term);

        if self.glyphs.atlas_reset {
            // Atlas was cleared mid-frame: draw again with fresh glyphs next frame.
            self.glyphs.atlas_reset = false;
            self.dirty = true;
        }
    }

    /// Returns true while the cursor is still moving.
    fn animate(&mut self) -> bool {
        let now = Instant::now();
        let dt = (now - self.last_frame).as_secs_f32().min(0.1);
        self.last_frame = now;
        if self.snap_cursor {
            self.snap_cursor = false;
            self.cursor_smooth = self.cursor_target;
        }
        // Typing moves the cursor one cell at a time: snap, a glide there smears the text.
        let (dx, dy) = (
            self.cursor_target[0] - self.cursor_smooth[0],
            self.cursor_target[1] - self.cursor_smooth[1],
        );
        if dy.abs() < 0.5 && dx.abs() <= 2.5 * self.glyphs.cell_w {
            self.cursor_smooth = self.cursor_target;
        }
        let k = 1.0 - (-dt * 28.0).exp();
        let mut moving = false;
        for i in 0..4 {
            let d = self.cursor_target[i] - self.cursor_smooth[i];
            if d.abs() > 0.3 {
                moving = true;
                self.cursor_smooth[i] += d * k;
            } else {
                self.cursor_smooth[i] = self.cursor_target[i];
            }
        }
        if self.tabs.iter().any(|t| t.flash_at.is_some_and(|a| a.elapsed().as_secs_f32() < FLASH_END)) {
            moving = true;
        }
        if self.scroll_frac != 0.0 {
            self.scroll_frac -= self.scroll_frac * (1.0 - (-dt * 16.0).exp());
            if self.scroll_frac.abs() < 0.5 {
                self.scroll_frac = 0.0;
            }
            moving = true;
        }
        let d = self.list_scroll_target - self.list_scroll;
        if d.abs() > 0.5 {
            self.list_scroll += d * (1.0 - (-dt * 20.0).exp());
            moving = true;
        } else {
            self.list_scroll = self.list_scroll_target;
        }
        let c = self.cursor_smooth;
        let color = self.accent_now();
        let inst = if !self.cursor_visible {
            rect(0.0, 0.0, 0.0, 0.0, [0.0; 4])
        } else if self.focused {
            Instance {
                pos: [c[0], c[1]],
                size: [c[2], c[3]],
                uv: [c[2] * 0.5, c[3] * 0.5, 2.0 * self.scale(), 0.0],
                color: [color[0], color[1], color[2], 0.92],
                kind: KIND_CURSOR,
                _pad: [0; 3],
            }
        } else {
            rect(c[0], c[1], c[2], c[3], [color[0], color[1], color[2], 0.30])
        };
        if let Some(slot) = self.term_instances.get_mut(self.cursor_index) {
            *slot = inst;
        }
        moving
    }

    /// Updates per-tab status; returns true if a session just finished.
    /// (a task just finished, a task still runs).
    fn update_status(&mut self) -> (bool, bool) {
        let active = self.active;
        let mut finished = false;
        let mut running = false;
        for (i, tab) in self.tabs.iter_mut().enumerate() {
            let working = tab.working();
            running |= working;
            // Parked sessions finish quietly: no breath for done or set-aside work.
            if tab.was_working && !working && !tab.mark.parks() {
                finished = true;
                if i != active {
                    tab.done = true;
                    tab.flash_at = Some(Instant::now());
                }
            }
            tab.was_working = working;
        }
        (finished, running)
    }

    fn sidebar_click(&mut self, hit: Hit, app: &AppCtx) -> bool {
        match hit {
            Hit::NewSession => {
                self.spawn_tab(app.proxy, app.program, app.args, app.cwd);
                true
            }
            Hit::Select(i) => {
                let now = Instant::now();
                let double = self.last_tab_click.1 == i && now.duration_since(self.last_tab_click.0) < DOUBLE_CLICK;
                self.last_tab_click = (now, i);
                self.activate(i);
                if double {
                    self.start_rename(i);
                }
                true
            }
            Hit::Close(i) => self.close_tab(i),
            Hit::Settings => {
                self.toggle_settings();
                true
            }
            Hit::Approve(i) => {
                self.set_mark(i, Mark::Done);
                true
            }
            Hit::Resize => true,
        }
    }
}

/// What a State method needs from App to spawn sessions.
struct AppCtx<'a> {
    proxy: &'a EventLoopProxy<UserEvent>,
    program: &'a str,
    args: &'a [String],
    cwd: Option<&'a std::path::Path>,
}

/// Most recent first, no duplicates, favorites excluded, five at most.
fn remember_recent(cfg: &mut config::Config, path: &str) {
    cfg.recents.retain(|p| !p.eq_ignore_ascii_case(path));
    if !cfg.favorites.iter().any(|p| p.eq_ignore_ascii_case(path)) {
        cfg.recents.insert(0, path.to_string());
        cfg.recents.truncate(5);
    }
    config::save_list("recents", &cfg.recents);
}

fn toggle_favorite(cfg: &mut config::Config, path: &str) {
    if cfg.favorites.iter().any(|p| p.eq_ignore_ascii_case(path)) {
        cfg.favorites.retain(|p| !p.eq_ignore_ascii_case(path));
        cfg.recents.insert(0, path.to_string());
        cfg.recents.truncate(5);
    } else {
        cfg.favorites.push(path.to_string());
        cfg.recents.retain(|p| !p.eq_ignore_ascii_case(path));
    }
    config::save_list("favorites", &cfg.favorites);
    config::save_list("recents", &cfg.recents);
}

/// Native folder picker, modal over the window.
fn pick_folder(window: &Window, start: Option<&std::path::Path>) -> Option<std::path::PathBuf> {
    let mut dialog = rfd::FileDialog::new().set_parent(window);
    if let Some(dir) = start {
        dialog = dialog.set_directory(dir);
    }
    dialog.pick_folder()
}

/// Owned result of a launcher click, taken before the launcher borrow ends.
enum LaunchCmd {
    Preset(launcher::Preset),
    Folder(String),
    Star(String),
    Choose,
    Close,
    Nothing,
}

impl App {
    /// Swaps the D3D11 backdrop for the DX12 renderer once its thread is done.
    fn gpu_ready(&mut self) {
        let Some(st) = self.state.as_mut() else {
            return;
        };
        let Some(gpu) = st.gpu.take() else {
            return;
        };
        // The thread sent GpuReady right before returning the renderer.
        let mut renderer = gpu.join().expect("gpu thread");
        log_line("gpu");
        st.glyphs.set_cleartype(renderer.subpixel && self.config.cleartype);
        let before = st.surface_size();
        // Only one flip-model swap chain per HWND: D3D11 lets go before DX12 configures.
        if let Some(startup) = st.startup.take() {
            startup.retire();
        }
        renderer.configure_initial_surface();
        st.renderer = Some(renderer);
        if st.surface_size() != before {
            st.relayout();
        }
        st.dirty = true;
        self.redraw();
    }

    fn redraw(&mut self) {
        let Some(st) = self.state.as_mut() else {
            return;
        };
        if st.renderer.is_none() {
            // DX12 is still booting: only the backdrop, through D3D11.
            st.update_accent();
            st.last_frame = Instant::now();
            let time = self.start.elapsed().as_secs_f32();
            let globals = st.backdrop_globals(&self.themes[self.theme], time, st.accent_now());
            if let Some(startup) = st.startup.as_mut() {
                match startup.draw(&st.window, &globals) {
                    Ok(()) => st.uncloak(),
                    Err(err) => {
                        log_line(&format!("d3d11 startup dropped ({err})"));
                        st.startup = None;
                    }
                }
            }
            return;
        }
        let inner = st.window.inner_size();
        let (sw, sh) = st.surface_size();
        if inner.width > 0 && inner.height > 0 && (inner.width as f32 != sw || inner.height as f32 != sh) {
            if st.renderer.as_mut().is_some_and(|r| r.resize(inner.width, inner.height)) {
                log_line(&format!("surface {sw}x{sh} != window {}x{}", inner.width, inner.height));
                st.relayout();
            }
        }
        if st.dirty {
            st.dirty = false;
            st.rebuild(&self.themes[self.theme]);
            if st.dirty {
                st.rebuild(&self.themes[self.theme]);
                st.dirty = false;
            }
        }
        st.update_accent();
        let accent = st.accent_now();
        let moving = st.animate();
        let (finished, running) = st.update_status();
        if finished && !st.focused {
            st.window
                .request_user_attention(Some(winit::window::UserAttentionType::Informational));
            if self.config.sound && !(self.config.sound_wait_all && running) {
                sound::play_done();
            }
        }

        let (w, h) = st.surface_size();
        let time = self.start.elapsed().as_secs_f32();
        st.frame_instances.clear();
        let rows = build_rows(&st.tabs, st.active, st.rename.as_ref(), st.rename_selected);
        let layout = sidebar::Layout::new(
            st.sidebar_visible,
            st.sidebar_width,
            h,
            st.window.scale_factor() as f32,
            st.glyphs.cell_h,
            &rows,
            st.list_scroll,
        );
        // Keep the scroll in range, and bring the active row into view after a switch.
        st.list_scroll_target = st.list_scroll_target.clamp(0.0, layout.max_scroll());
        if std::mem::take(&mut st.reveal_active) {
            if let Some(r) = layout.row_of(st.active) {
                let pad = (6.0 * st.window.scale_factor() as f32).round();
                if r[1] < layout.list_top {
                    st.list_scroll_target = st.list_scroll - (layout.list_top - r[1]) - pad;
                } else if r[1] + r[3] > layout.list_bottom {
                    st.list_scroll_target = st.list_scroll + (r[1] + r[3] - layout.list_bottom) + pad;
                }
                st.list_scroll_target = st.list_scroll_target.clamp(0.0, layout.max_scroll());
            }
        }
        let draw_state = sidebar::DrawState {
            hover: st.hover,
            resizing: st.resizing,
            settings_open: st.settings_open,
            accent: accent,
            time,
        };
        let (list_start, list_end) = sidebar::draw(
            &mut st.frame_instances,
            &mut st.glyphs,
            &self.themes[self.theme],
            &layout,
            &rows,
            &draw_state,
        );
        drop(rows);
        let clip = Some((list_start as u32, list_end as u32, layout.list_clip()));
        if st.scroll_frac == 0.0 {
            st.frame_instances.extend_from_slice(&st.term_instances);
        } else {
            // Whole pixels keep the text crisp; rows pushed under the title strip are not drawn.
            let dy = st.scroll_frac.round();
            let top = (chrome::TITLE_H * st.scale()).round();
            let moved = st.term_instances.iter().filter_map(|i| {
                let mut i = *i;
                i.pos[1] += dy;
                (i.pos[1] >= top || i.size[1] > 3.0 * st.glyphs.cell_h).then_some(i)
            });
            st.frame_instances.extend(moved);
        }
        let chrome = st.chrome();
        let title = st.tabs[st.active].display_name().to_string();
        let title_x = st.origin().0;
        let maximized = st.window.is_maximized();
        chrome::draw(
            &mut st.frame_instances,
            &mut st.glyphs,
            &self.themes[self.theme],
            &chrome,
            st.chrome_hover,
            maximized,
            &title,
            title_x,
        );
        let quick_rect = st.quick_rect();
        let mark = st.tabs[st.active].mark;
        let scale = st.window.scale_factor() as f32;
        quick::draw(
            &mut st.frame_instances,
            &mut st.glyphs,
            &self.themes[self.theme],
            quick_rect,
            mark,
            st.quick_hover,
            scale,
        );
        if st.settings_open {
            let l = st.settings_layout(self.themes.len());
            let view = settings::View {
                theme: self.theme,
                font_pt: st.font_pt,
                animate: st.animate_bg,
                smooth_scroll: st.smooth_scroll,
                color_fade: st.color_fade,
                cleartype: self.config.cleartype,
                sound: self.config.sound,
                sound_wait_all: self.config.sound_wait_all,
                folder: self
                    .config
                    .base_dir
                    .clone()
                    .or_else(|| std::env::current_dir().ok())
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default(),
                hover: st.settings_hover,
                accent: accent,
            };
            settings::draw(&mut st.frame_instances, &mut st.glyphs, &self.themes, &l, [w, h], &view);
        }
        if let Some(m) = &st.launcher {
            let l = launcher::Layout::new(m, (w, h), st.window.scale_factor() as f32, &st.glyphs);
            launcher::draw(&mut st.frame_instances, &mut st.glyphs, &self.themes[self.theme], &l, m, accent);
        }
        if let Some(m) = &st.menu {
            let l = menu::Layout::new(m.anchor, (w, h), st.window.scale_factor() as f32, &st.glyphs);
            let current = st.tabs.get(m.tab).map_or(Mark::None, |t| t.mark);
            menu::draw(
                &mut st.frame_instances,
                &mut st.glyphs,
                &self.themes[self.theme],
                &l,
                m.hover,
                current,
                accent,
            );
        }
        let globals = st.backdrop_globals(&self.themes[self.theme], time, accent);
        let renderer = st.renderer.as_mut().expect("renderer checked above");
        renderer.set_clip(clip);
        renderer.upload_glyphs(&mut st.glyphs.uploads);
        renderer.set_instances(&st.frame_instances);
        if renderer.render(&globals) {
            st.uncloak();
            if !st.shown {
                st.shown = true;
                log_line("first frame");
            }
        }
        if moving {
            st.window.request_redraw();
        }
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.state.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title("DW Terminal")
            // Screenshots and tests open the window without taking the keyboard focus.
            .with_active(std::env::var_os("DWTERM_BACKGROUND").is_none())
            .with_inner_size(LogicalSize::new(1320.0, 800.0))
            .with_theme(Some(winit::window::Theme::Dark))
            .with_decorations(false)
            .with_undecorated_shadow(false)
            .with_window_icon(app_icon())
            .with_taskbar_icon(app_icon())
            // Shown below, once cloaked.
            .with_visible(false);
        let window = Arc::new(event_loop.create_window(attrs).expect("create window"));
        // Shown but cloaked until the first present: the white client area never reaches the screen.
        let cloaked = startup_present::set_cloaked(&window, true).is_ok();
        window.set_visible(true);
        log_line("window");

        // GPU init is the longest step: run it in parallel with fonts and the child process.
        let (instance, surface) = Renderer::create_surface(window.clone());
        let gpu = std::thread::spawn({
            let window = window.clone();
            let size = window.inner_size();
            let proxy = self.event_proxy.clone();
            move || {
                // Sent on return or unwind, so a panic still reaches gpu_ready's join.
                struct Notify(EventLoopProxy<UserEvent>);
                impl Drop for Notify {
                    fn drop(&mut self) {
                        let _ = self.0.send_event(UserEvent::GpuReady);
                    }
                }
                let _notify = Notify(proxy);
                Renderer::new(instance, surface, window, size)
            }
        });

        // Shows the backdrop until DX12 is ready; the first frame is drawn by redraw() below.
        let startup = match startup_present::StartupPresent::new(&window) {
            Ok(presenter) => Some(presenter),
            Err(err) => {
                log_line(&format!("d3d11 startup skipped ({err})"));
                None
            }
        };

        let scale = window.scale_factor() as f32;
        let glyphs = GlyphCache::new(font_px(self.config.font_size, scale), self.config.font.as_deref());
        log_line("fonts");

        // The renderer is not ready yet: compute the first grid from the window size.
        let size = window.inner_size();
        let layout = sidebar::Layout::new(true, self.config.sidebar_width, size.height as f32, scale, glyphs.cell_h, &[], 0.0);
        let pad = (PADDING * scale).round();
        let cols = ((size.width as f32 - layout.width - 2.0 * pad) / glyphs.cell_w - RESERVE_COLS).floor().max(2.0) as usize;
        let rows = ((size.height as f32 - (chrome::TITLE_H * scale).round() - (BOTTOM_PAD * scale).round()) / glyphs.cell_h)
            .floor()
            .max(1.0) as usize;

        // Restore the saved sessions (default Claude launch only). Only the active one starts now.
        // Launched with arguments from a shell: start where the shell is. Otherwise: the base folder.
        let base = if self.args.is_empty() { self.config.base_dir.clone() } else { None }.or_else(|| std::env::current_dir().ok());
        let (saved, saved_active) = if self.args.is_empty() && persist::is_claude(&self.program) {
            persist::load()
        } else {
            (Vec::new(), 0)
        };
        let mut tabs: Vec<Tab> = saved
            .into_iter()
            .enumerate()
            .map(|(i, s)| {
                let launch = Launch {
                    program: s.program,
                    args: Vec::new(),
                    cwd: s.cwd.or_else(|| base.clone()),
                };
                let mut t = Tab::new(i as u64, launch, s.color % TAB_COLORS.len());
                t.claude_id = s.claude_id;
                t.name = s.name;
                if let Some(title) = s.title {
                    t.title = title;
                }
                t.mark = s.mark;
                t
            })
            .collect();
        if tabs.is_empty() {
            let launch = Launch {
                program: self.program.clone(),
                args: self.args.clone(),
                cwd: base.clone(),
            };
            let mut t = Tab::new(0, launch, 0);
            if persist::is_claude(&self.program) {
                t.claude_id = take_claude_id(&mut t.launch.args, base.as_deref(), &[]);
            }
            tabs.push(t);
        }
        let active = saved_active.min(tabs.len() - 1);
        // The child boots in parallel with the GPU.
        start_session(&self.event_proxy, &mut tabs[active], cols, rows, glyphs.cell_w, glyphs.cell_h);
        log_line("pty");
        if tabs[active].session.is_none() {
            event_loop.exit();
            return;
        }
        let next_id = tabs.len() as u64;

        self.state = Some(State {
            proxy: self.event_proxy.clone(),
            window,
            renderer: None,
            gpu: Some(gpu),
            startup,
            glyphs,
            tabs,
            active,
            next_id,
            cols,
            rows,
            sidebar_visible: true,
            sidebar_width: self.config.sidebar_width.clamp(sidebar::MIN_WIDTH, sidebar::MAX_WIDTH),
            resizing: false,
            settings_open: false,
            settings_hover: None,
            quick_hover: false,
            chrome_hover: None,
            last_strip_click: Instant::now() - Duration::from_secs(1),
            list_scroll: 0.0,
            list_scroll_target: 0.0,
            reveal_active: false,
            animate_bg: self.config.animate,
            smooth_scroll: self.config.smooth_scroll,
            color_fade: self.config.color_fade,
            scroll_frac: 0.0,
            cursor_icon: CursorIcon::Default,
            accent_from: to_linear4(TAB_COLORS[0], 1.0),
            accent_to: to_linear4(TAB_COLORS[0], 1.0),
            accent_since: Instant::now() - ACCENT_FADE,
            hover: None,
            menu: None,
            launcher: None,
            links: Vec::new(),
            row_shift: Vec::new(),
            link_hover: None,
            rename: None,
            rename_selected: false,
            last_tab_click: (Instant::now() - Duration::from_secs(1), usize::MAX),
            term_instances: Vec::with_capacity(16 * 1024),
            frame_instances: Vec::with_capacity(16 * 1024),
            cursor_index: 0,
            dirty: true,
            focused: true,
            modifiers: ModifiersState::empty(),
            mouse_px: PhysicalPosition::new(0.0, 0.0),
            mouse_down: None,
            selecting: false,
            last_click: Instant::now() - Duration::from_secs(1),
            cursor_target: [0.0; 4],
            cursor_smooth: [0.0; 4],
            cursor_visible: false,
            snap_cursor: true,
            last_frame: Instant::now(),
            font_pt: self.config.font_size,
            default_pt: self.config.font_size,
            shown: false,
            cloaked,
        });
        self.redraw();
        log_line("resumed");
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        let (id, event) = match event {
            UserEvent::Term(id, event) => (id, event),
            UserEvent::GpuReady => return self.gpu_ready(),
        };
        let Some(st) = self.state.as_mut() else {
            return;
        };
        let Some(index) = st.tabs.iter().position(|t| t.id == id) else {
            return;
        };
        let is_active = index == st.active;
        let Some(session) = st.tabs[index].session.as_ref() else {
            return;
        };
        match event {
            TermEvent::Wakeup => {
                let tab = &mut st.tabs[index];
                let now = Instant::now();
                if now.duration_since(tab.last_output) > ACTIVITY_WINDOW {
                    tab.burst_start = now;
                }
                tab.last_output = now;
                if is_active {
                    st.dirty = true;
                }
                st.window.request_redraw();
            }
            TermEvent::Title(t) => {
                st.tabs[index].title = clean_title(&t);
                if is_active {
                    st.refresh_title();
                }
                st.window.request_redraw();
            }
            TermEvent::ResetTitle => st.tabs[index].title = format!("Session {}", id + 1),
            TermEvent::PtyWrite(s) => session.write(s.into_bytes()),
            TermEvent::ClipboardStore(_, text) => {
                let _ = arboard::Clipboard::new().and_then(|mut c| c.set_text(text));
            }
            TermEvent::ClipboardLoad(_, format) => {
                let text = arboard::Clipboard::new().and_then(|mut c| c.get_text()).unwrap_or_default();
                session.write(format(&text).into_bytes());
            }
            TermEvent::ColorRequest(i, format) => {
                let color = session.term.lock().colors()[i];
                let rgb = color.unwrap_or(self.themes[self.theme].colors[i.min(theme::COLOR_COUNT - 1)]);
                session.write(format(rgb).into_bytes());
            }
            TermEvent::TextAreaSizeRequest(format) => {
                let ws = window_size(st.cols, st.rows, st.glyphs.cell_w, st.glyphs.cell_h);
                session.write(format(ws).into_bytes());
            }
            TermEvent::Bell => {
                if !is_active || !st.focused {
                    st.tabs[index].bell = true;
                    st.window
                        .request_user_attention(Some(winit::window::UserAttentionType::Informational));
                }
            }
            TermEvent::Exit | TermEvent::ChildExit(_) => {
                if !st.close_tab(index) {
                    event_loop.exit();
                }
            }
            _ => {}
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        let ctx = AppCtx {
            proxy: &self.event_proxy,
            program: &self.program,
            args: &self.args,
            cwd: self.config.base_dir.as_deref(),
        };
        let Some(st) = self.state.as_mut() else {
            return;
        };
        match event {
            WindowEvent::CloseRequested => {
                st.persist();
                event_loop.exit();
            }
            WindowEvent::Resized(event_size) => {
                // Resized events can arrive late during a drag: the window's current size is the truth.
                let size = st.window.inner_size();
                log_line(&format!("resized {}x{} (event {}x{})", size.width, size.height, event_size.width, event_size.height));
                if let Some(renderer) = st.renderer.as_mut() {
                    if renderer.resize(size.width, size.height) || renderer.resize(event_size.width, event_size.height) {
                        st.relayout();
                        self.redraw();
                    }
                } else {
                    if let Some(startup) = st.startup.as_mut()
                        && let Err(err) = startup.resize(size.width, size.height)
                    {
                        log_line(&format!("d3d11 startup dropped ({err})"));
                        st.startup = None;
                    }
                    st.relayout();
                    self.redraw();
                }
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                let pt = st.font_pt;
                st.set_font(pt);
            }
            WindowEvent::Focused(f) => {
                st.focused = f;
                if st.mode().contains(TermMode::FOCUS_IN_OUT) {
                    st.session().write(if f { b"\x1b[I".as_slice() } else { b"\x1b[O".as_slice() });
                }
                st.mark_dirty();
            }
            WindowEvent::ModifiersChanged(m) => st.modifiers = m.state(),
            WindowEvent::KeyboardInput { event, .. } => {
                if event.state != ElementState::Pressed {
                    return;
                }
                let m = st.modifiers;
                if st.rename.is_some() {
                    let selected = std::mem::replace(&mut st.rename_selected, false);
                    match &event.logical_key {
                        Key::Named(NamedKey::Enter) => st.commit_rename(),
                        Key::Named(NamedKey::Escape) => st.rename = None,
                        Key::Named(NamedKey::Backspace | NamedKey::Delete) => {
                            if let Some((_, b)) = st.rename.as_mut() {
                                if selected {
                                    b.clear();
                                } else {
                                    b.pop();
                                }
                            }
                        }
                        Key::Character(c) if m.control_key() && c.eq_ignore_ascii_case("a") => st.rename_selected = true,
                        Key::Character(c) if m.control_key() && c.eq_ignore_ascii_case("v") => {
                            let pasted = arboard::Clipboard::new().and_then(|mut c| c.get_text()).unwrap_or_default();
                            if let Some((_, b)) = st.rename.as_mut() {
                                if selected {
                                    b.clear();
                                }
                                b.extend(pasted.chars().filter(|c| !c.is_control()));
                            }
                        }
                        // Arrows drop the selection and leave the caret at the end.
                        Key::Named(NamedKey::ArrowLeft | NamedKey::ArrowRight | NamedKey::Home | NamedKey::End) => {}
                        // Printable input, Space included, replaces a selected name.
                        _ if !m.control_key() && event.text.as_ref().is_some_and(|t| t.chars().any(|c| !c.is_control())) => {
                            if let (Some(t), Some((_, b))) = (event.text.as_ref(), st.rename.as_mut()) {
                                if selected {
                                    b.clear();
                                }
                                b.extend(t.chars().filter(|c| !c.is_control()));
                            }
                        }
                        // Modifier keys alone keep the selection.
                        _ => st.rename_selected = selected,
                    }
                    return st.window.request_redraw();
                }
                if st.launcher.is_some() {
                    if event.logical_key == Key::Named(NamedKey::Escape) {
                        st.launcher = None;
                        st.window.request_redraw();
                    }
                    return;
                }
                if st.menu.is_some() {
                    if event.logical_key == Key::Named(NamedKey::Escape) {
                        st.menu = None;
                        st.window.request_redraw();
                    }
                    return;
                }
                // Ctrl+T: new session, before the child app sees the key.
                if m.control_key() && !m.alt_key() {
                    if let Key::Character(c) = &event.logical_key {
                        if c.eq_ignore_ascii_case("t") && !st.settings_open {
                            return st.spawn_tab(ctx.proxy, ctx.program, ctx.args, ctx.cwd);
                        }
                    }
                }
                if st.settings_open {
                    if event.logical_key == Key::Named(NamedKey::Escape) {
                        st.toggle_settings();
                    }
                    return;
                }
                // Ctrl+C copies a selection, else reaches the app as an interrupt.
                // Ctrl+V pastes clipboard text, else reaches the app (Claude pastes images itself).
                if m.control_key() && !m.shift_key() && !m.alt_key() {
                    if let Key::Character(c) = &event.logical_key {
                        // A terminal selection cannot be removed: cut copies it, like copy.
                        if (c.eq_ignore_ascii_case("c") || c.eq_ignore_ascii_case("x")) && st.copy_selection() {
                            st.session().term.lock().selection = None;
                            return st.mark_dirty();
                        }
                        if c.eq_ignore_ascii_case("v") && st.paste() {
                            return;
                        }
                    }
                }
                // Terminal shortcuts take priority over the child app.
                if m.control_key() && m.shift_key() {
                    if let Key::Character(c) = &event.logical_key {
                        match c.to_ascii_lowercase().as_str() {
                            "v" => {
                                st.paste();
                                return;
                            }
                            "c" => {
                                st.copy_selection();
                                return;
                            }
                            "w" => {
                                let i = st.active;
                                if !st.close_tab(i) {
                                    event_loop.exit();
                                }
                                return;
                            }
                            "b" => {
                                st.sidebar_visible = !st.sidebar_visible;
                                return st.relayout();
                            }
                            _ => {}
                        }
                    }
                }
                // Session navigation follows the sidebar order, groups included.
                if m.control_key() && event.logical_key == Key::Named(NamedKey::Tab) {
                    let order = display_order(&st.tabs);
                    let n = order.len();
                    let pos = order.iter().position(|&i| i == st.active).unwrap_or(0);
                    let next = if m.shift_key() { (pos + n - 1) % n } else { (pos + 1) % n };
                    return st.activate(order[next]);
                }
                if m.alt_key() && !m.control_key() {
                    if let Key::Character(c) = &event.logical_key {
                        if let Some(d) = c.chars().next().and_then(|c| c.to_digit(10)).filter(|d| *d >= 1) {
                            if let Some(&i) = display_order(&st.tabs).get(d as usize - 1) {
                                return st.activate(i);
                            }
                            return;
                        }
                    }
                }
                if m.control_key() && !m.alt_key() {
                    match &event.logical_key {
                        Key::Character(c) if c == "=" || c == "+" => return st.set_font(st.font_pt + 1.0),
                        Key::Character(c) if c == "-" && !m.shift_key() => return st.set_font(st.font_pt - 1.0),
                        Key::Character(c) if c == "0" => return st.set_font(st.default_pt),
                        _ => {}
                    }
                }
                if m.shift_key()
                    && matches!(event.logical_key, Key::Named(NamedKey::PageUp | NamedKey::PageDown))
                    && !st.mode().contains(TermMode::ALT_SCREEN)
                {
                    let page = st.rows as i32 - 1;
                    let delta = if event.logical_key == Key::Named(NamedKey::PageUp) {
                        page
                    } else {
                        -page
                    };
                    st.session().term.lock().scroll_display(Scroll::Delta(delta));
                    return st.mark_dirty();
                }
                if let Some(bytes) = input::encode_key(&event, m, st.mode()) {
                    let mut term = st.session().term.lock();
                    term.scroll_display(Scroll::Bottom);
                    term.selection = None;
                    drop(term);
                    st.session().write(bytes);
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if st.settings_open || st.menu.is_some() {
                    return;
                }
                if (st.mouse_px.x as f32) < st.sidebar_px() {
                    // Session list: one notch moves about one row.
                    let px = match delta {
                        MouseScrollDelta::LineDelta(_, y) => y * st.glyphs.cell_h * 2.2,
                        MouseScrollDelta::PixelDelta(p) => p.y as f32,
                    };
                    let max = st.layout().max_scroll();
                    st.list_scroll_target = (st.list_scroll_target - px).clamp(0.0, max);
                    return st.window.request_redraw();
                }
                let lines = match delta {
                    MouseScrollDelta::LineDelta(_, y) => (y * 3.0).round() as i32,
                    MouseScrollDelta::PixelDelta(p) => (p.y as f32 / st.glyphs.cell_h).round() as i32,
                };
                st.scroll(lines);
            }
            WindowEvent::CursorLeft { .. } => {
                st.hover = None;
                st.chrome_hover = None;
                st.quick_hover = false;
                st.window.request_redraw();
            }
            WindowEvent::CursorMoved { position, .. } => {
                let old = st.cell_at(st.mouse_px);
                st.mouse_px = position;
                if st.resizing {
                    let logical = (position.x as f32 / st.scale()).clamp(sidebar::MIN_WIDTH, sidebar::MAX_WIDTH);
                    if (logical - st.sidebar_width).abs() >= 0.5 {
                        st.sidebar_width = logical;
                        st.relayout();
                    }
                    return;
                }
                if let Some(m) = &st.launcher {
                    let (w, h) = st.surface_size();
                    let l = launcher::Layout::new(m, (w, h), st.scale(), &st.glyphs);
                    let hover = match l.hit(m, position.x as f32, position.y as f32, st.glyphs.cell_h) {
                        launcher::LauncherHit::Action(a) => Some(a),
                        _ => None,
                    };
                    if let Some(m) = st.launcher.as_mut() {
                        if m.hover != hover {
                            m.hover = hover;
                            st.window.request_redraw();
                        }
                    }
                    st.set_cursor_icon(if hover.is_some() {
                        CursorIcon::Pointer
                    } else {
                        CursorIcon::Default
                    });
                    return;
                }
                if let Some(m) = &st.menu {
                    let hover = match st.menu_layout(m).hit(position.x as f32, position.y as f32) {
                        menu::MenuHit::Item(a) => Some(a),
                        _ => None,
                    };
                    if st.menu.as_ref().is_some_and(|m| m.hover != hover) {
                        st.menu.as_mut().unwrap().hover = hover;
                        st.window.request_redraw();
                    }
                    st.set_cursor_icon(if hover.is_some() {
                        CursorIcon::Pointer
                    } else {
                        CursorIcon::Default
                    });
                    return;
                }
                if st.settings_open {
                    let hit = st.settings_layout(self.themes.len()).hit(position.x as f32, position.y as f32);
                    let hover = (!matches!(hit, settings::Hit::Card | settings::Hit::Outside)).then_some(hit);
                    if hover != st.settings_hover {
                        st.settings_hover = hover;
                        st.window.request_redraw();
                    }
                    st.set_cursor_icon(if hover.is_some() {
                        CursorIcon::Pointer
                    } else {
                        CursorIcon::Default
                    });
                    return;
                }
                let chrome_hit = st.chrome().hit(position.x as f32, position.y as f32, st.window.is_maximized());
                if chrome_hit != st.chrome_hover {
                    st.chrome_hover = chrome_hit;
                    st.window.request_redraw();
                }
                match chrome_hit {
                    Some(chrome::Hit::Resize(d)) => return st.set_cursor_icon(resize_cursor(d)),
                    Some(chrome::Hit::Minimize | chrome::Hit::Maximize | chrome::Hit::Close) => {
                        return st.set_cursor_icon(CursorIcon::Default);
                    }
                    _ => {}
                }
                let on_quick = st.on_quick(position.x as f32, position.y as f32);
                if on_quick != st.quick_hover {
                    st.quick_hover = on_quick;
                    st.window.request_redraw();
                }
                if on_quick && st.mouse_down.is_none() && !st.selecting {
                    st.set_cursor_icon(CursorIcon::Pointer);
                    return;
                }
                if chrome_hit == Some(chrome::Hit::Drag) && !st.selecting && st.mouse_down.is_none() {
                    return st.set_cursor_icon(CursorIcon::Default);
                }
                let hover = st.layout().hit(position.x as f32, position.y as f32);
                if hover != st.hover {
                    st.hover = hover;
                    st.window.request_redraw();
                }
                let link = st.link_at(position);
                if link != st.link_hover {
                    st.link_hover = link;
                    st.mark_dirty();
                }
                let icon = match hover {
                    Some(Hit::Resize) => CursorIcon::ColResize,
                    Some(_) => CursorIcon::Pointer,
                    None if link.is_some() => CursorIcon::Pointer,
                    None if (position.x as f32) < st.sidebar_px() => CursorIcon::Default,
                    None => CursorIcon::Text,
                };
                st.set_cursor_icon(icon);
                if st.selecting {
                    let (point, side) = st.grid_point(position);
                    if let Some(sel) = st.session().term.lock().selection.as_mut() {
                        sel.update(point, side);
                    }
                    return st.mark_dirty();
                }
                let mode = st.mode();
                if let Some(b) = st.mouse_down {
                    let cell = st.cell_at(position);
                    if cell != old && mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION) {
                        if let Some(bytes) = input::encode_mouse(b + 32, cell.0, cell.1, true, mode) {
                            st.session().write(bytes);
                        }
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let pressed = state == ElementState::Pressed;
                if let Some(m) = &st.launcher {
                    if !pressed {
                        return;
                    }
                    let (w, h) = st.surface_size();
                    let l = launcher::Layout::new(m, (w, h), st.scale(), &st.glyphs);
                    let cmd = match l.hit(m, st.mouse_px.x as f32, st.mouse_px.y as f32, st.glyphs.cell_h) {
                        launcher::LauncherHit::Action(launcher::Action::Preset(p)) => LaunchCmd::Preset(p),
                        launcher::LauncherHit::Action(launcher::Action::Folder(i)) => {
                            m.folder(i).map_or(LaunchCmd::Nothing, |(p, _)| LaunchCmd::Folder(p.to_string()))
                        }
                        launcher::LauncherHit::Action(launcher::Action::Star(i)) => {
                            m.folder(i).map_or(LaunchCmd::Nothing, |(p, _)| LaunchCmd::Star(p.to_string()))
                        }
                        launcher::LauncherHit::Action(launcher::Action::Choose) => LaunchCmd::Choose,
                        launcher::LauncherHit::Outside => LaunchCmd::Close,
                        launcher::LauncherHit::Inside => LaunchCmd::Nothing,
                    };
                    let base = self.config.base_dir.clone();
                    match cmd {
                        LaunchCmd::Preset(p) => {
                            st.launcher = None;
                            let mut args = self.args.clone();
                            match p {
                                launcher::Preset::New => st.spawn_tab(&self.event_proxy, &self.program, &args, base.as_deref()),
                                launcher::Preset::Continue | launcher::Preset::Resume => {
                                    args.push(
                                        if p == launcher::Preset::Continue {
                                            "--continue"
                                        } else {
                                            "--resume"
                                        }
                                        .into(),
                                    );
                                    st.spawn_tab(&self.event_proxy, &self.program, &args, base.as_deref());
                                }
                                launcher::Preset::Shell => {
                                    st.spawn_tab(&self.event_proxy, "pwsh", &["-NoLogo".to_string()], base.as_deref())
                                }
                            }
                        }
                        LaunchCmd::Folder(path) => {
                            st.launcher = None;
                            st.spawn_tab(&self.event_proxy, &self.program, &self.args, Some(std::path::Path::new(&path)));
                            remember_recent(&mut self.config, &path);
                        }
                        LaunchCmd::Star(path) => {
                            // The launcher stays open and rebuilds its lists around the new favorite.
                            toggle_favorite(&mut self.config, &path);
                            let anchor = m.anchor;
                            st.launcher = Some(launcher::Launcher::new(anchor, &self.config.favorites, &self.config.recents));
                        }
                        LaunchCmd::Choose => {
                            st.launcher = None;
                            if let Some(dir) = pick_folder(&st.window, base.as_deref()) {
                                st.spawn_tab(&self.event_proxy, &self.program, &self.args, Some(&dir));
                                remember_recent(&mut self.config, &dir.to_string_lossy());
                            }
                        }
                        LaunchCmd::Close => st.launcher = None,
                        LaunchCmd::Nothing => {}
                    }
                    return st.window.request_redraw();
                }
                if let Some(m) = &st.menu {
                    if !pressed {
                        return;
                    }
                    let tab = m.tab;
                    match st.menu_layout(m).hit(st.mouse_px.x as f32, st.mouse_px.y as f32) {
                        menu::MenuHit::Item(action) => {
                            st.menu = None;
                            match action {
                                menu::Action::Rename => st.start_rename(tab),
                                menu::Action::Mark(mark) => st.set_mark(tab, mark),
                                menu::Action::Close => {
                                    if !st.close_tab(tab) {
                                        event_loop.exit();
                                    }
                                }
                            }
                        }
                        menu::MenuHit::Outside => st.menu = None,
                        menu::MenuHit::Inside => {}
                    }
                    return st.window.request_redraw();
                }
                // Hit-test at click time: the stored hover can be stale after a layout change.
                let hit = st.layout().hit(st.mouse_px.x as f32, st.mouse_px.y as f32);
                // A click anywhere but the field being edited validates the new name.
                if pressed && st.rename.is_some() && !matches!(hit, Some(Hit::Select(i)) if st.rename.as_ref().is_some_and(|r| r.0 == i)) {
                    st.commit_rename();
                }
                // Window chrome: resize edges, buttons and the drag strip.
                if !st.settings_open && pressed && button == MouseButton::Left {
                    let (x, y) = (st.mouse_px.x as f32, st.mouse_px.y as f32);
                    let maximized = st.window.is_maximized();
                    match st.chrome().hit(x, y, maximized) {
                        Some(chrome::Hit::Resize(d)) => {
                            let _ = st.window.drag_resize_window(d);
                            return;
                        }
                        Some(chrome::Hit::Minimize) => return st.window.set_minimized(true),
                        Some(chrome::Hit::Maximize) => return st.window.set_maximized(!maximized),
                        Some(chrome::Hit::Close) => {
                            st.persist();
                            return event_loop.exit();
                        }
                        Some(chrome::Hit::Drag) if !st.on_quick(x, y) => {
                            let now = Instant::now();
                            if now.duration_since(st.last_strip_click) < DOUBLE_CLICK {
                                st.window.set_maximized(!maximized);
                            } else {
                                let _ = st.window.drag_window();
                            }
                            st.last_strip_click = now;
                            return;
                        }
                        _ => {}
                    }
                }
                // Top-right quick action: advance the active session to its next triage step.
                if !st.settings_open && pressed && button == MouseButton::Left && st.on_quick(st.mouse_px.x as f32, st.mouse_px.y as f32) {
                    let target = quick::next(st.tabs[st.active].mark).0;
                    let active = st.active;
                    st.set_mark(active, target);
                    return st.window.request_redraw();
                }
                if st.settings_open {
                    if !(pressed && button == MouseButton::Left) {
                        return;
                    }
                    let hit = st
                        .settings_layout(self.themes.len())
                        .hit(st.mouse_px.x as f32, st.mouse_px.y as f32);
                    match hit {
                        settings::Hit::Theme(i) => {
                            self.theme = i;
                            let light = self.themes[i].name == "Paper";
                            st.window.set_theme(Some(if light {
                                winit::window::Theme::Light
                            } else {
                                winit::window::Theme::Dark
                            }));
                            config::save("theme", self.themes[i].name);
                            st.mark_dirty();
                        }
                        settings::Hit::FontMinus | settings::Hit::FontPlus => {
                            let step = if hit == settings::Hit::FontPlus { 1.0 } else { -1.0 };
                            st.set_font(st.font_pt.round() + step);
                            st.default_pt = st.font_pt;
                            config::save("font_size", &format!("{}", st.font_pt));
                        }
                        settings::Hit::Animate => {
                            st.animate_bg = !st.animate_bg;
                            config::save("animate", if st.animate_bg { "true" } else { "false" });
                            st.window.request_redraw();
                        }
                        settings::Hit::ColorFade => {
                            st.color_fade = !st.color_fade;
                            config::save("color_fade", if st.color_fade { "true" } else { "false" });
                            st.window.request_redraw();
                        }
                        settings::Hit::SmoothScroll => {
                            st.smooth_scroll = !st.smooth_scroll;
                            config::save("smooth_scroll", if st.smooth_scroll { "true" } else { "false" });
                            st.window.request_redraw();
                        }
                        settings::Hit::Sound => {
                            self.config.sound = !self.config.sound;
                            config::save("sound", if self.config.sound { "true" } else { "false" });
                            st.window.request_redraw();
                        }
                        settings::Hit::SoundWaitAll => {
                            self.config.sound_wait_all = !self.config.sound_wait_all;
                            config::save("sound_wait_all", if self.config.sound_wait_all { "true" } else { "false" });
                            st.window.request_redraw();
                        }
                        settings::Hit::ClearType => {
                            self.config.cleartype = !self.config.cleartype;
                            config::save("cleartype", if self.config.cleartype { "true" } else { "false" });
                            let on = st.renderer.as_ref().is_some_and(|r| r.subpixel) && self.config.cleartype;
                            st.glyphs.set_cleartype(on);
                            st.mark_dirty();
                        }
                        settings::Hit::Folder => {
                            if let Some(dir) = pick_folder(&st.window, self.config.base_dir.as_deref()) {
                                config::save("base_dir", &dir.to_string_lossy());
                                self.config.base_dir = Some(dir);
                            }
                            st.window.request_redraw();
                        }
                        settings::Hit::Close | settings::Hit::Outside => st.toggle_settings(),
                        settings::Hit::Card => {}
                    }
                    return;
                }
                if button == MouseButton::Left && (st.resizing || (pressed && hit == Some(Hit::Resize))) {
                    st.resizing = pressed;
                    if !pressed {
                        config::save("sidebar_width", &format!("{}", st.sidebar_width.round()));
                    }
                    return st.window.request_redraw();
                }
                if (st.mouse_px.x as f32) < st.sidebar_px() && !st.selecting {
                    if pressed && button == MouseButton::Right {
                        if hit == Some(Hit::NewSession) {
                            let anchor = (st.mouse_px.x as f32, st.mouse_px.y as f32);
                            st.launcher = Some(launcher::Launcher::new(anchor, &self.config.favorites, &self.config.recents));
                            st.window.request_redraw();
                            return;
                        }
                        if let Some(Hit::Select(i) | Hit::Close(i)) = hit {
                            let anchor = (st.mouse_px.x as f32, st.mouse_px.y as f32);
                            st.menu = Some(menu::Menu {
                                tab: i,
                                anchor,
                                hover: None,
                            });
                            st.window.request_redraw();
                        }
                        return;
                    }
                    if pressed && button == MouseButton::Left {
                        if let Some(hit) = hit {
                            if !st.sidebar_click(hit, &ctx) {
                                event_loop.exit();
                            }
                        }
                    }
                    return;
                }
                // Links open in the browser; the click does not reach the app.
                if pressed && button == MouseButton::Left && !st.modifiers.shift_key() {
                    if let Some(i) = st.link_at(st.mouse_px) {
                        if st.links[i].copy {
                            st.select_link(i);
                        } else {
                            annotate::open_url(&st.links[i].url);
                        }
                        return;
                    }
                }
                let mode = st.mode();
                // Shift bypasses app mouse reporting, like in other terminals.
                if !mode.intersects(TermMode::MOUSE_MODE) || st.modifiers.shift_key() || st.selecting {
                    match (button, pressed) {
                        (MouseButton::Left, true) => st.start_selection(),
                        (MouseButton::Left, false) if st.selecting => {
                            st.selecting = false;
                            st.copy_selection();
                        }
                        (MouseButton::Right, true) => {
                            st.paste();
                        }
                        _ => {}
                    }
                    return;
                }
                let b = match button {
                    MouseButton::Left => 0,
                    MouseButton::Middle => 1,
                    MouseButton::Right => 2,
                    _ => return,
                };
                st.mouse_down = if pressed { Some(b) } else { None };
                let (col, row) = st.cell_at(st.mouse_px);
                if let Some(bytes) = input::encode_mouse(b, col, row, pressed, mode) {
                    st.session().write(bytes);
                }
            }
            WindowEvent::RedrawRequested => self.redraw(),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let Some(st) = self.state.as_mut() else {
            return;
        };
        let next_pause = st.run_pauses();
        // 60 fps for UI effects, 30 fps for the backdrop alone, otherwise sleep.
        let ui = st.tabs.iter().any(|t| t.working() || t.done || t.bell) || st.rename.is_some() || st.accent_fading();
        let frame = if ui {
            Some(FRAME_UI)
        } else if st.focused && st.animate_bg {
            Some(FRAME_ANIM)
        } else {
            None
        };
        if let Some(frame) = frame {
            event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + frame));
            if st.last_frame.elapsed() >= frame {
                st.window.request_redraw();
            }
        } else if let Some(at) = next_pause {
            event_loop.set_control_flow(ControlFlow::WaitUntil(at));
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }
}

/// Markers a parent Claude session leaves in the environment. Inherited, they make every child Claude
/// a sub-session without transcript, so --resume would have nothing to reopen.
const PARENT_SESSION_VARS: [&str; 11] = [
    "CLAUDECODE",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_PID",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_CHILD_NOTES_DIR",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_VERSION",
    "CLAUDE_CODE_EXECPATH",
];

fn main() {
    let start = *START.get_or_init(Instant::now);
    for var in PARENT_SESSION_VARS {
        // SAFETY: single-threaded here, before any thread or child process exists.
        unsafe { std::env::remove_var(var) };
    }
    let mut argv = std::env::args().skip(1);
    let program = argv.next().unwrap_or_else(|| "claude".to_string());
    let args: Vec<String> = argv.collect();

    config::migrate();
    let config = config::load();
    let themes = Theme::all();
    let theme = Theme::index_of(&themes, &config.theme);

    let event_loop = EventLoop::<UserEvent>::with_user_event().build().expect("event loop");
    let event_proxy = event_loop.create_proxy();
    let mut app = App {
        start,
        config,
        event_proxy,
        program,
        args,
        themes,
        theme,
        state: None,
    };
    let _ = event_loop.run_app(&mut app);
    // Frozen children would survive the console close as suspended zombies.
    if let Some(st) = app.state.as_mut() {
        for t in &mut st.tabs {
            t.set_paused(false);
        }
    }
    // ConPTY teardown can block; the OS reclaims everything.
    std::process::exit(0);
}
