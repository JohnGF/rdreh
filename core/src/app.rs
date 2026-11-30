//! Application state and every user-visible action. The event loop in
//! `main.rs` feeds terminal input, pane output, IPC requests and ticks here.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossterm::event::{
    Event as TermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use ratatui::layout::{Position, Rect};
use serde_json::json;
use tokio::sync::{mpsc::UnboundedSender, oneshot};

use crate::config::{Config, PaneConfig, WorkspaceConfig, expand_tilde};
use crate::desktop::Desktop;
use crate::ipc::{AgentReply, Request, Response};
use crate::keys;
use crate::layout::{self, Dir, Layout};
use crate::links;
use crate::pane::{AgentState, Pane, PaneId, SHELLS, SpawnSpec};
use crate::procinfo;

pub enum Event {
    /// Some pane produced output.
    Redraw,
    CheckLeftBoundary(Instant),
    PaneExited(PaneId),
    Ipc(Request, Option<u32>, oneshot::Sender<Response>),
    /// A terminal attached; frames for it go to `out`.
    Attach { id: u64, cols: u16, rows: u16, out: tokio::sync::mpsc::UnboundedSender<Vec<u8>> },
    /// Input from the attached terminal `id`.
    Input { id: u64, ev: TermEvent },
    /// Terminal `id` disconnected.
    Detached { id: u64 },
}

pub struct Workspace {
    pub index: u8,
    pub name: String,
    pub layout: Layout,
    pub panes: Vec<PaneId>,
    pub focus: usize,
    pub zoomed: bool,
    pub tracked: bool,
}

impl Workspace {
    pub fn focused(&self) -> Option<PaneId> {
        self.panes.get(self.focus).copied()
    }
    /// Only the focused pane is drawn (Single layout or zoom).
    pub fn monocle(&self) -> bool {
        self.zoomed || self.layout == Layout::Single
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptKind {
    AddProject,
    Rename,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmKind {
    Quit,
    CloseWorkspace,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyState {
    pub pane_id: PaneId,
    pub cursor_abs_row: usize,
    pub cursor_col: u16,
    pub selection_anchor: Option<(usize, u16)>,
    pub line_wise: bool,
    pub mouse_dragging: bool,
    pub search: Option<String>,
    pub search_input: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Prefix,
    GoTo { persistent: bool },
    Leader(LeaderGroup),
    Help,
    Agents { tab: AgentTab, selected: Option<PaneId>, query: Option<String> },
    Prompt { kind: PromptKind, input: String },
    Confirm(ConfirmKind),
    Copy(CopyState),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaderGroup {
    Root,
    Panes,
    Workspaces,
    Find,
}

impl LeaderGroup {
    pub fn menu(self) -> (&'static str, &'static str) {
        match self {
            Self::Root => ("Space", "w    Panes\nTab  Workspaces\nf    Find\n?    Show these keys\nEsc  Back to navigation"),
            Self::Panes => ("Space w · Panes", "-    Add pane below\n|    Add pane to the right\nd    Close focused pane\nm    Toggle zoom\nw    Last pane"),
            Self::Workspaces => ("Space Tab · Workspaces", "Tab  New workspace\n[    Previous workspace\n]    Next workspace\nl    Last workspace"),
            Self::Find => ("Space f · Find", "a    Find an agent by name, directory, or status"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentTab {
    All,
    NeedsYou,
    Working,
    Ready,
    Inactive,
}

impl AgentTab {
    pub const TABS: [Self; 5] = [Self::All, Self::NeedsYou, Self::Working, Self::Ready, Self::Inactive];

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::NeedsYou => "Needs you",
            Self::Working => "Working",
            Self::Ready => "Ready",
            Self::Inactive => "Inactive",
        }
    }
}

fn at_prompt_start(prefix: &str, agent: bool) -> bool {
    let prefix = prefix.trim_start_matches([' ', '│', '┃']);
    if agent {
        matches!(prefix.trim_end(), "❯" | "›" | ">")
    } else {
        prefix.ends_with(' ') && prefix.trim_end().ends_with(['$', '#', '%', '❯', '>'])
    }
}

fn codex_prompt_is_empty(screen: &vt100::Screen) -> bool {
    if screen.hide_cursor() || screen.scrollback() != 0 || !screen.bracketed_paste() {
        return false;
    }
    let (row, col) = screen.cursor_position();
    let mut prefix = (0..col).filter_map(|x| screen.cell(row, x))
        .filter(|cell| !cell.contents().trim().is_empty());
    // Codex dims a disabled prompt marker and the empty-composer placeholder.
    prefix.next().is_some_and(|cell| cell.contents() == "›" && !cell.dim())
        && prefix.next().is_none()
        && (col..screen.size().1.get()).all(|x| {
            screen.cell(row, x).is_some_and(|cell| cell.contents().trim().is_empty() || cell.dim())
        })
}

fn codex_live_status(screen: &vt100::Screen) -> Option<AgentTab> {
    if screen.scrollback() != 0 {
        return None;
    }
    let (rows, cols) = screen.size();
    let mut menu_cursor = false;
    let mut menu_hint = false;
    let mut interrupt_hint = false;
    for row in screen.rows(0, cols.get()).skip(usize::from(rows.get().saturating_sub(8))) {
        let line = row.trim();
        menu_cursor |= line.strip_prefix('›').is_some_and(|option| {
            let option = option.trim_start();
            option.split_once(". ").is_some_and(|(number, label)| {
                !label.is_empty() && number.parse::<u8>().is_ok()
            })
        });
        if !line.is_empty() {
            menu_hint = line.starts_with("Press enter to confirm")
                || line.starts_with("Enter to confirm") || line.starts_with("Enter to select");
        }
        interrupt_hint |= line == "esc to interrupt"
            || line.starts_with("esc to interrupt ·") || line.ends_with(" · esc to interrupt");
    }
    let empty_composer = codex_prompt_is_empty(screen);
    if menu_cursor && menu_hint && !empty_composer {
        Some(AgentTab::NeedsYou)
    } else if interrupt_hint {
        Some(AgentTab::Working)
    } else if empty_composer {
        Some(AgentTab::Ready)
    } else {
        None
    }
}

#[test]
fn codex_status_uses_live_controls() {
    fn status(bytes: &[u8]) -> Option<AgentTab> {
        let mut parser = vt100::Parser::default();
        parser.process(b"\x1b[?2004h\x1b[20;1H");
        parser.process(bytes);
        codex_live_status(parser.screen())
    }
    let menu = "› 1. Yes\r\n  2. No\r\nPress enter to confirm or esc to cancel";
    assert_eq!(status(menu.as_bytes()), Some(AgentTab::NeedsYou));
    assert_eq!(status(format!("{menu}\r\n› ").as_bytes()), Some(AgentTab::Ready));
    assert_eq!(status(format!("{menu}\r\nA subsequent response").as_bytes()), None);
    assert_eq!(status("esc to interrupt\r\n› ".as_bytes()), Some(AgentTab::Working));
    assert_eq!(status("› ".as_bytes()), Some(AgentTab::Ready));
    assert_eq!(status("› 1. An example in a response".as_bytes()), None);
}

#[test]
fn bulk_compaction_requires_an_empty_codex_composer() {
    fn ready(bytes: &[u8]) -> bool {
        let mut parser = vt100::Parser::default();
        parser.process(b"\x1b[?2004h");
        parser.process(bytes);
        codex_prompt_is_empty(parser.screen())
    }

    assert!(ready("› ".as_bytes()));
    assert!(ready("› \x1b[2mAsk Codex\x1b[0m\x1b[3G".as_bytes()));
    assert!(!ready("› draft\x1b[3G".as_bytes()));
    assert!(!ready("› 1. Allow this action".as_bytes()));
    assert!(!ready("› \x1b[?25l".as_bytes()));
    assert!(!ready("\x1b[2m› \x1b[0m".as_bytes()));
    assert!(!ready("$ ".as_bytes()));
}

fn find_scrollback(
    screen: &mut vt100::Screen, query: &str, cursor: (usize, u16), forward: bool,
) -> Option<(usize, u16)> {
    let saved_scroll = screen.scrollback();
    let history = screen.scrollback_len();
    let (height, width) = screen.size();
    let total = history + usize::from(height.get());
    let origin = cursor.0.min(total - 1);
    let mut found = None;
    let mut line = String::new();
    let mut cells = Vec::new();
    for step in 0..=total {
        let row = if forward { (origin + step) % total } else { (origin + total - step) % total };
        screen.set_scrollback(history.saturating_sub(row));
        let visible_row = row.saturating_sub(history) as u16;
        line.clear();
        cells.clear();
        for col in 0..width.get() {
            let Some(cell) = screen.cell(visible_row, col) else { continue };
            if !cell.is_wide_continuation() {
                cells.push((line.len(), col));
                let text = cell.contents();
                line.push_str(if text.is_empty() { " " } else { text });
            }
        }
        let mut matches = line.match_indices(query).filter_map(|(offset, _)| {
            cells.binary_search_by_key(&offset, |&(start, _)| start).ok().map(|i| cells[i].1)
        }).filter(|&col| {
            step != 0 || if forward { col > cursor.1 } else { col < cursor.1 }
        });
        if let Some(col) = if forward { matches.next() } else { matches.last() } {
            found = Some((row, col));
            break;
        }
    }
    screen.set_scrollback(saved_scroll);
    found
}

#[cfg(test)]
#[test]
fn scrollback_search_wraps_and_uses_terminal_columns() {
    let mut parser = vt100::Parser::new(
        std::num::NonZeroU16::new(2).unwrap(),
        std::num::NonZeroU16::new(20).unwrap(),
        10,
    );
    parser.process("界 needle\r\nsecond needle\r\nend".as_bytes());
    let screen = parser.screen_mut();
    assert_eq!(screen.scrollback_len(), 1);
    assert_eq!(find_scrollback(screen, "needle", (2, 0), true), Some((0, 3)));
    assert_eq!(find_scrollback(screen, "needle", (0, 3), true), Some((1, 7)));
    assert_eq!(find_scrollback(screen, "needle", (0, 3), false), Some((1, 7)));
    assert_eq!(find_scrollback(screen, "absent", (1, 0), false), None);
    assert_eq!(screen.scrollback(), 0);
}

#[cfg(test)]
#[test]
fn left_boundary_requires_a_recognizable_prompt() {
    assert!(at_prompt_start("│ › ", true));
    assert!(at_prompt_start("  ❯ ", true));
    assert!(!at_prompt_start("  › draft", true));
    assert!(!at_prompt_start("      ", true));
    assert!(at_prompt_start("john@host ~/git $ ", false));
    assert!(!at_prompt_start("john@host ~/git $ draft", false));
    assert!(!at_prompt_start("", false));
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub total: usize,
    pub busy: usize,
    pub finished: usize,
}

pub struct App {
    pub cfg: Config,
    pub panes: HashMap<PaneId, Pane>,
    pub workspaces: Vec<Workspace>,
    pub active: usize,
    pub mode: Mode,
    pub message: Option<(String, Instant)>,
    pub notifs: bool,
    pub badge: bool,
    pub agents_only: bool,
    pub counts: Counts,
    pub quit: bool,
    /// Ctrl+b d: drop the attached terminal, keep everything running.
    pub detach_requested: bool,
    pub dirty: Arc<AtomicBool>,
    /// Hit-testing data from the last draw.
    pub visible: Vec<(PaneId, Rect)>,
    pub tab_hits: Vec<(u8, Rect)>,
    pub pending_clipboard: Vec<Vec<u8>>,
    mouse_down_pos: Option<(PaneId, u16, u16)>,
    /// A Ctrl+click opened a link: its button release is swallowed too.
    link_click: bool,
    left_boundary: Option<(Instant, PaneId, (u16, u16))>,
    last_focus: Option<(u8, PaneId)>,
    previous_workspace: Option<u8>,
    previous_panes: HashMap<u8, PaneId>,
    commands: HashMap<PaneId, String>,
    next_id: PaneId,
    term_size: (u16, u16),
    events: UnboundedSender<Event>,
    desktop: Desktop,
    socket: PathBuf,
    exe: String,
}

pub fn inner(r: Rect) -> Rect {
    Rect::new(
        r.x.saturating_add(1),
        r.y.saturating_add(1),
        r.width.saturating_sub(2),
        r.height.saturating_sub(2),
    )
}


impl App {
    pub fn new(
        cfg: Config,
        term_size: (u16, u16),
        events: UnboundedSender<Event>,
        desktop: Desktop,
        socket: PathBuf,
    ) -> App {
        let exe = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "rdr".into());
        App {
            notifs: cfg.general.notification_popups,
            badge: cfg.general.taskbar_badge,
            agents_only: cfg.agents_only(),
            cfg,
            panes: HashMap::new(),
            workspaces: Vec::new(),
            active: 0,
            mode: Mode::Normal,
            message: None,
            counts: Counts::default(),
            quit: false,
            detach_requested: false,
            dirty: Arc::new(AtomicBool::new(false)),
            visible: Vec::new(),
            tab_hits: Vec::new(),
            pending_clipboard: Vec::new(),
            mouse_down_pos: None,
            link_click: false,
            left_boundary: None,
            last_focus: None,
            previous_workspace: None,
            previous_panes: HashMap::new(),
            commands: HashMap::new(),
            next_id: 1,
            term_size,
            events,
            desktop,
            socket,
            exe,
        }
    }

    /// Kill every pane, clear the badge and flush D-Bus.
    pub async fn shutdown(self) {
        let App { panes, desktop, .. } = self;
        drop(panes);
        desktop.shutdown().await;
    }

    // ---------------------------------------------------------------- setup

    pub fn bootstrap(&mut self, launch_cwd: &Path, extra_dirs: &[PathBuf], dir_layout: Option<Layout>) {
        let configured: Vec<(u8, WorkspaceConfig)> = self
            .cfg
            .workspaces
            .iter()
            .filter_map(|(k, v)| Some((k.parse().ok()?, v.clone())))
            .collect();
        for (index, wc) in configured {
            let layout = wc.layout.unwrap_or(Layout::Single);
            let ws_cwd = wc.cwd.as_deref().map(expand_tilde).unwrap_or_else(|| launch_cwd.to_path_buf());
            let specs: Vec<PaneConfig> = if wc.panes.is_empty() {
                let n = wc.count.unwrap_or_else(|| layout.min_panes()).max(1);
                vec![PaneConfig { cmd: wc.cmd.clone(), ..Default::default() }; n]
            } else {
                wc.panes.clone()
            };
            let name = wc.name.clone().unwrap_or_else(|| format!("ws{index}"));
            self.create_workspace(index, name, layout, wc.tracked.unwrap_or(true), &ws_cwd, specs);
        }
        let start = self.cfg.general.start_workspace;
        if let Some(pos) = start.and_then(|s| self.workspaces.iter().position(|w| w.index == s)) {
            self.active = pos;
        }
        for dir in extra_dirs {
            self.add_project(dir, dir_layout);
        }
        if self.workspaces.is_empty() {
            let cwd = launch_cwd.to_path_buf();
            self.create_workspace(1, "shell".into(), Layout::Single, true, &cwd, vec![PaneConfig::default()]);
        }
        self.relayout();
        self.refresh_tracking();
        self.on_focus_changed();
    }

    fn free_index(&self) -> Option<u8> {
        (1..=9).chain([0]).find(|i| !self.workspaces.iter().any(|w| w.index == *i))
    }

    fn create_workspace(
        &mut self,
        index: u8,
        name: String,
        layout: Layout,
        tracked: bool,
        cwd: &Path,
        specs: Vec<PaneConfig>,
    ) -> usize {
        let area = self.workspace_area();
        let rects = layout::compute(layout, specs.len(), area);
        let mut ids = Vec::new();
        for (spec, rect) in specs.into_iter().zip(rects) {
            let pane_cwd = spec.cwd.as_deref().map(expand_tilde).unwrap_or_else(|| cwd.to_path_buf());
            if let Some(id) = self.spawn(spec.cmd, None, spec.hold, pane_cwd, spec.title, rect) {
                ids.push(id);
            }
        }
        let ws = Workspace { index, name, layout, panes: ids, focus: 0, zoomed: false, tracked };
        let pos = self.workspaces.partition_point(|w| w.index < index);
        self.workspaces.insert(pos, ws);
        pos
    }

    fn spawn(
        &mut self, cmd: Option<String>, executable: Option<PathBuf>, hold: bool,
        cwd: PathBuf, title: Option<String>, rect: Rect,
    ) -> Option<PaneId> {
        let id = self.next_id;
        self.next_id += 1;
        let clear_on_start = self.cfg.general.clear_on_start
            && executable.is_none() && cmd.as_deref().is_none_or(|c| c.trim().is_empty());
        let spec = SpawnSpec {
            shell: self.cfg.general.default_shell.clone(),
            clear_on_start,
            cmd,
            executable,
            hold,
            cwd,
            title,
            env: vec![
                ("RDR_PANE".into(), id.to_string()),
                ("RDR_SOCKET".into(), self.socket.display().to_string()),
                ("RDR_BIN".into(), self.exe.clone()),
                ("RDR_SESSION".into(), self.cfg.general.session_name.clone()),
            ],
            scrollback: self.cfg.general.scrollback,
            codex_auto_compact_percent: self.cfg.general.codex_auto_compact_percent,
        };
        let r = inner(rect);
        match Pane::spawn(id, spec, r.height, r.width, self.events.clone(), self.dirty.clone()) {
            Ok(p) => {
                self.panes.insert(id, p);
                Some(id)
            }
            Err(e) => {
                self.flash(format!("spawn failed: {e:#}"));
                None
            }
        }
    }

    // --------------------------------------------------------------- layout

    pub fn workspace_area(&self) -> Rect {
        let (w, h) = self.term_size;
        Rect::new(0, 0, w, h.saturating_sub(1))
    }

    pub fn resize(&mut self, w: u16, h: u16) {
        self.term_size = (w, h);
        self.relayout();
    }

    /// Outer rects for every pane of a workspace (hidden ones included).
    pub fn pane_rects(&self, ws: &Workspace) -> Vec<Rect> {
        let area = self.workspace_area();
        let mut rects = layout::compute(ws.layout, ws.panes.len(), area);
        if ws.zoomed && let Some(r) = rects.get_mut(ws.focus) {
            *r = area;
        }
        rects
    }

    pub fn visible_panes(&self, ws: &Workspace) -> Vec<(PaneId, Rect)> {
        let rects = self.pane_rects(ws);
        if ws.monocle() {
            ws.focused().map(|id| vec![(id, rects[ws.focus])]).unwrap_or_default()
        } else {
            ws.panes.iter().copied().zip(rects).collect()
        }
    }

    /// A pane on screen is mid-way through a synchronized frame.
    pub fn visible_mid_frame(&self) -> bool {
        self.ws().is_some_and(|ws| {
            self.visible_panes(ws).iter().any(|(id, _)| self.panes.get(id).is_some_and(|p| p.mid_frame()))
        })
    }

    pub fn relayout(&mut self) {
        let mut sizes = Vec::new();
        for ws in &self.workspaces {
            for (id, rect) in ws.panes.iter().zip(self.pane_rects(ws)) {
                sizes.push((*id, inner(rect)));
            }
        }
        for (id, r) in sizes {
            if let Some(p) = self.panes.get_mut(&id) {
                p.resize(r.height, r.width);
            }
        }
    }

    pub fn ws(&self) -> Option<&Workspace> {
        self.workspaces.get(self.active)
    }

    fn ws_mut(&mut self) -> Option<&mut Workspace> {
        self.workspaces.get_mut(self.active)
    }

    pub fn focused_pane(&self) -> Option<&Pane> {
        self.ws().and_then(Workspace::focused).and_then(|id| self.panes.get(&id))
    }

    fn focused_cwd(&self) -> PathBuf {
        self.focused_pane()
            .and_then(Pane::cwd)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_default()
    }

    pub fn flash(&mut self, msg: impl Into<String>) {
        self.message = Some((msg.into(), Instant::now()));
    }

    pub fn current_message(&self) -> Option<&str> {
        self.message
            .as_ref()
            .filter(|(_, t)| t.elapsed() < Duration::from_secs(3))
            .map(|(m, _)| m.as_str())
    }

    fn on_focus_changed(&mut self) {
        let focus = self.ws().and_then(|ws| ws.focused().map(|id| (ws.index, id)));
        if focus != self.last_focus {
            if let (Some((previous_ws, previous_pane)), Some((workspace, _))) = (self.last_focus, focus) {
                if previous_ws != workspace {
                    self.previous_workspace = Some(previous_ws);
                } else {
                    self.previous_panes.insert(workspace, previous_pane);
                }
            }
            self.last_focus = focus;
        }
        if let Some(id) = self.ws().and_then(Workspace::focused)
            && let Some(p) = self.panes.get_mut(&id)
        {
            p.unseen_finish = false;
        }
    }

    pub fn switch_workspace(&mut self, index: u8) {
        if let Some(pos) = self.workspaces.iter().position(|w| w.index == index) {
            self.active = pos;
            self.on_focus_changed();
        } else {
            self.flash(format!("No workspace {index}"));
        }
    }

    fn agent_tab(&self, pane: &Pane) -> AgentTab {
        if !self.pane_is_agent(pane.id) {
            return AgentTab::Inactive;
        }
        if matches!(pane.agent_reply, Some(AgentReply::Decision { .. })) {
            return AgentTab::NeedsYou;
        }
        let recent_output = pane.recently_active(Duration::from_secs(2));
        if self.command_of(pane.id) == "codex" && !pane.mid_frame()
            && let Some(status) = pane.parser.lock().ok()
                .and_then(|parser| codex_live_status(parser.screen()))
            && (status != AgentTab::Ready || (!recent_output && pane.agent_state == AgentState::Unknown))
        {
            return status;
        }
        match pane.agent_state {
            AgentState::Idle => AgentTab::Ready,
            AgentState::Working => AgentTab::Working,
            AgentState::Unknown if recent_output => AgentTab::Working,
            AgentState::Unknown => AgentTab::Inactive,
        }
    }

    pub fn agent_rows(&self, tab: AgentTab, query: Option<&str>) -> Vec<(&Workspace, usize, &Pane, AgentTab)> {
        let query = query.map(str::to_lowercase);
        let mut rows: Vec<_> = self.workspaces.iter()
            .filter(|ws| !ws.name.eq_ignore_ascii_case("telemetry"))
            .flat_map(|ws| {
            let query = query.as_deref();
            ws.panes.iter().enumerate().filter_map(move |(index, id)| {
                let pane = self.panes.get(id)?;
                let status = self.agent_tab(pane);
                if let Some(query) = query {
                    if !self.pane_is_agent(*id) {
                        return None;
                    }
                    if !query.is_empty() {
                        let cwd = pane.cwd().unwrap_or_default();
                        let title = pane.title.clone().or_else(|| pane.osc_title()).unwrap_or_default();
                        let searchable = format!("{} {} {} {} {}", ws.name, cwd.display(), title,
                            pane.launched_command.as_deref().unwrap_or_else(|| self.command_of(*id)), status.label())
                            .to_lowercase();
                        if !query.split_whitespace().all(|term| searchable.contains(term)) {
                            return None;
                        }
                    }
                }
                (tab == AgentTab::All || status == tab).then_some((ws, index, pane, status))
            })
        }).collect();
        if tab == AgentTab::All {
            rows.sort_by_key(|&(_, _, _, status)| match status {
                AgentTab::NeedsYou => 0,
                AgentTab::Working => 1,
                AgentTab::Ready => 2,
                _ => 3,
            });
        }
        rows
    }

    fn open_agents(&mut self) {
        self.mode = Mode::Agents { tab: AgentTab::All, selected: None, query: None };
    }

    fn agents_key(&mut self, key: KeyEvent, tab: AgentTab, selected: Option<PaneId>, query: Option<String>) {
        if let Some(mut input) = query.clone() {
            match key.code {
                KeyCode::Backspace => { input.pop(); }
                KeyCode::Char(c) if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => input.push(c),
                _ => {
                    self.agents_navigation(key, tab, selected, query);
                    return;
                }
            }
            self.mode = Mode::Agents { tab, selected: None, query: Some(input) };
            return;
        }
        self.agents_navigation(key, tab, selected, query);
    }

    fn agents_navigation(&mut self, key: KeyEvent, tab: AgentTab, selected: Option<PaneId>, query: Option<String>) {
        match key.code {
            KeyCode::Esc if query.is_some() => self.mode = Mode::GoTo { persistent: true },
            KeyCode::Esc | KeyCode::Char('q') => self.mode = Mode::Normal,
            KeyCode::Char('a') if key.modifiers == KeyModifiers::ALT => self.mode = Mode::Normal,
            KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab | KeyCode::Char('h' | 'l')
                if query.is_none() =>
            {
                let index = AgentTab::TABS.iter().position(|&t| t == tab).unwrap_or_default();
                let n = AgentTab::TABS.len();
                let step = if matches!(key.code, KeyCode::Left | KeyCode::BackTab | KeyCode::Char('h')) {
                    n - 1
                } else {
                    1
                };
                self.mode = Mode::Agents { tab: AgentTab::TABS[(index + step) % n], selected: None, query };
            }
            KeyCode::Up | KeyCode::Down | KeyCode::Enter | KeyCode::Char('j' | 'k' | 'y') => {
                let rows = self.agent_rows(tab, query.as_deref());
                let i = rows.iter().position(|(_, _, pane, _)| Some(pane.id) == selected).unwrap_or_default();
                if key.code == KeyCode::Char('y') {
                    let pane = rows.get(i).map(|(_, _, pane, _)| pane.id);
                    self.copy_pane_path(pane);
                } else if key.code == KeyCode::Enter {
                    if let Some((ws, pane_index, _, _)) = rows.get(i) {
                        let (workspace, pane_index) = (ws.index, *pane_index);
                        if let Some(ws) = self.workspaces.iter_mut().find(|ws| ws.index == workspace) {
                            ws.focus = pane_index;
                        }
                        self.switch_workspace(workspace);
                        self.mode = Mode::Normal;
                    }
                } else if !rows.is_empty() {
                    let i = if matches!(key.code, KeyCode::Up | KeyCode::Char('k')) {
                        i.saturating_sub(1)
                    } else {
                        (i + 1).min(rows.len() - 1)
                    };
                    self.mode = Mode::Agents { tab, selected: Some(rows[i].2.id), query };
                }
            }
            _ => {}
        }
    }

    fn copy_pane_path(&mut self, pane_id: Option<PaneId>) {
        let path = pane_id.and_then(|id| self.panes.get(&id)).and_then(Pane::cwd);
        let Some(path) = path else {
            self.flash("Pane working directory unavailable");
            return;
        };
        let Some(path) = path.to_str() else {
            self.flash("Pane working directory is not valid UTF-8");
            return;
        };
        self.pending_clipboard.push(crate::clipboard::copy_to_clipboard(path));
        self.flash(format!("Copied pane path: {path}"));
    }

    fn prompt_cursor(&self) -> Option<(PaneId, (u16, u16))> {
        let pane = self.focused_pane()?;
        let agent = self.pane_is_agent(pane.id);
        let command = self.command_of(pane.id);
        if pane.mid_frame() || (!agent && (command.is_empty() || !SHELLS.contains(&command))) {
            return None;
        }
        let parser = pane.parser.lock().ok()?;
        let screen = parser.screen();
        if screen.hide_cursor() || screen.scrollback() != 0 || (!agent && screen.alternate_screen()) {
            return None;
        }
        let (row, col) = screen.cursor_position();
        let prefix: String = (0..col).filter_map(|x| screen.cell(row, x))
            .filter(|cell| !cell.is_wide_continuation())
            .map(|cell| if cell.contents().is_empty() { " " } else { cell.contents() })
            .collect();
        at_prompt_start(&prefix, agent).then_some((pane.id, (row, col)))
    }

    pub fn check_left_boundary(&mut self, requested: Instant) {
        if let Some((time, id, cursor)) = self.left_boundary
            && time == requested
        {
            self.left_boundary = None;
            if self.mode == Mode::Normal && self.prompt_cursor() == Some((id, cursor)) {
                self.open_agents();
            }
        }
    }

    fn step_workspace(&mut self, forward: bool) {
        let n = self.workspaces.len();
        if n > 1 {
            self.active = if forward { (self.active + 1) % n } else { (self.active + n - 1) % n };
            self.on_focus_changed();
        }
    }

    fn focus_dir(&mut self, dir: Dir) {
        let Some(ws) = self.ws() else { return };
        let (n, focus, monocle) = (ws.panes.len(), ws.focus, ws.monocle());
        let target = if monocle {
            // One visible pane: left/right walk the hidden ones in order.
            match dir {
                Dir::Left if focus > 0 => Some(focus - 1),
                Dir::Right if focus + 1 < n => Some(focus + 1),
                _ => None,
            }
        } else {
            layout::neighbor(&self.pane_rects(ws), focus, dir)
        };
        match (target, dir) {
            (Some(i), _) => {
                if let Some(ws) = self.ws_mut() {
                    ws.focus = i;
                }
                self.on_focus_changed();
            }
            // At the edge, Shift+Left/Right wrap to the previous/next workspace.
            (None, Dir::Left) => self.step_workspace(false),
            (None, Dir::Right) => self.step_workspace(true),
            _ => {}
        }
    }

    fn cycle_pane(&mut self) {
        if let Some(ws) = self.ws_mut()
            && !ws.panes.is_empty()
        {
            ws.focus = (ws.focus + 1) % ws.panes.len();
        }
        self.on_focus_changed();
    }

    fn focus_previous_pane(&mut self) {
        if let Some(ws) = self.ws()
            && let Some(id) = self.previous_panes.get(&ws.index)
            && ws.focused() != Some(*id)
            && let Some(index) = ws.panes.iter().position(|pane| pane == id)
            && let Some(ws) = self.ws_mut()
        {
            ws.focus = index;
            self.on_focus_changed();
        } else {
            self.flash("No previous pane in this workspace");
        }
    }

    pub fn set_layout(&mut self, layout: Layout) {
        let Some(ws) = self.ws() else { return };
        let missing = layout.min_panes().saturating_sub(ws.panes.len());
        let cwd = self.focused_cwd();
        for _ in 0..missing {
            let rect = self.workspace_area();
            if let Some(id) = self.spawn(None, None, true, cwd.clone(), None, rect)
                && let Some(ws) = self.ws_mut()
            {
                ws.panes.push(id);
                if let Some(p) = self.panes.get_mut(&id) {
                    p.auto = true;
                }
            }
        }
        if matches!(layout, Layout::Single | Layout::Dual | Layout::Tri) {
            self.reap_layout_fillers(layout.min_panes());
        }
        if let Some(ws) = self.ws_mut() {
            ws.layout = layout;
            ws.zoomed = false;
        }
        self.relayout();
        self.flash(format!("Layout: {} [Alt+l to cycle]", layout.name()));
    }

    /// Shrinking back after Alt+l: close panes that a layout change spawned
    /// and that were never used (no input, still at the shell prompt), until
    /// `keep` panes remain. The focused pane and anything used stay.
    fn reap_layout_fillers(&mut self, keep: usize) {
        let Some(ws) = self.ws() else { return };
        let focused = ws.focused();
        let excess = ws.panes.len().saturating_sub(keep.max(1));
        let doomed: Vec<PaneId> = ws
            .panes
            .iter()
            .rev()
            .copied()
            .filter(|id| Some(*id) != focused)
            .filter(|id| {
                self.panes.get(id).is_some_and(|p| {
                    p.auto && p.untouched() && SHELLS.contains(&p.current_command().as_str())
                })
            })
            .take(excess)
            .collect();
        if doomed.is_empty() {
            return;
        }
        for id in &doomed {
            self.panes.remove(id); // dropping a Pane kills its process
            self.commands.remove(id);
        }
        if let Some(ws) = self.ws_mut() {
            ws.panes.retain(|id| !doomed.contains(id));
            ws.focus = focused.and_then(|f| ws.panes.iter().position(|id| *id == f)).unwrap_or(0);
        }
    }

    fn cycle_layout(&mut self) {
        if let Some(ws) = self.ws() {
            let cur = if ws.zoomed { Layout::Single } else { ws.layout };
            self.set_layout(cur.next());
        }
    }

    fn toggle_zoom(&mut self) {
        if let Some(ws) = self.ws_mut() {
            ws.zoomed = !ws.zoomed;
        }
        self.relayout();
    }

    fn reset_layout(&mut self) {
        if let Some(ws) = self.ws_mut() {
            ws.zoomed = false;
        }
        self.relayout();
        let name = self.ws().map(|w| w.layout.name()).unwrap_or("");
        self.flash(format!("Panes restored: {name}"));
    }

    fn add_pane(&mut self) {
        self.add_pane_in_layout(None);
    }

    fn add_pane_in_layout(&mut self, layout: Option<Layout>) {
        let cwd = self.focused_cwd();
        let rect = self.workspace_area();
        if let Some(id) = self.spawn(None, None, true, cwd, None, rect)
            && let Some(ws) = self.ws_mut()
        {
            ws.panes.push(id);
            ws.focus = ws.panes.len() - 1;
            ws.zoomed = false;
            ws.layout = layout.unwrap_or(if ws.layout == Layout::Single { Layout::Dual } else { ws.layout });
        }
        self.relayout();
        self.on_focus_changed();
    }

    fn close_pane(&mut self) {
        if let Some(id) = self.ws().and_then(Workspace::focused)
            && let Some(p) = self.panes.get_mut(&id)
        {
            p.kill(); // removal happens when the reader reports exit
        }
    }

    fn close_workspace(&mut self) {
        if let Some(ws) = self.ws() {
            for id in ws.panes.clone() {
                if let Some(p) = self.panes.get_mut(&id) {
                    p.kill();
                }
            }
        }
    }

    pub fn add_project(&mut self, dir: &Path, layout: Option<Layout>) -> Option<u8> {
        let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        if !dir.is_dir() {
            self.flash(format!("Not a directory: {}", dir.display()));
            return None;
        }
        let Some(index) = self.free_index() else {
            self.flash("All 10 workspaces are in use");
            return None;
        };
        let layout = layout.unwrap_or(self.cfg.general.default_layout);
        let name = dir.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "project".into());
        let specs = vec![PaneConfig::default(); layout.min_panes()];
        self.active = self.create_workspace(index, name, layout, true, &dir, specs);
        self.relayout();
        self.on_focus_changed();
        Some(index)
    }

    fn spawn_project_pane(&mut self, dir: PathBuf, executable: Option<String>, index: Option<u8>) -> Response {
        use std::os::unix::fs::PermissionsExt;

        if !dir.is_absolute() || !dir.is_dir() {
            return Response::err("pane directory must be an existing absolute path");
        }
        if let Some(path) = executable.as_deref() {
            let path = Path::new(path);
            if !path.is_absolute()
                || !path.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            {
                return Response::err("expected an absolute executable path");
            }
        }
        let position = index.and_then(|index| self.workspaces.iter().position(|ws| ws.index == index));
        let workspace_index = match (index, position) {
            (Some(index), Some(_)) => index,
            (Some(index), None) => return Response::err(format!("unknown workspace {index}")),
            (None, _) => match self.free_index() {
                Some(index) => index,
                None => return Response::err("All 10 workspaces are in use. Choose an existing workspace."),
            },
        };
        let name = dir.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "project".into());
        let executable = executable.map(PathBuf::from);
        let Some(id) = self.spawn(None, executable, false, dir, None, self.workspace_area()) else {
            return Response::err(self.current_message().unwrap_or("spawn failed"));
        };
        self.active = if let Some(pos) = position {
            let ws = &mut self.workspaces[pos];
            ws.panes.push(id);
            ws.focus = ws.panes.len() - 1;
            ws.zoomed = false;
            if ws.layout == Layout::Single {
                ws.layout = Layout::Dual;
            }
            pos
        } else {
            let pos = self.workspaces.partition_point(|ws| ws.index < workspace_index);
            self.workspaces.insert(pos, Workspace {
                index: workspace_index, name, layout: Layout::Single, panes: vec![id],
                focus: 0, zoomed: false, tracked: true,
            });
            pos
        };
        self.relayout();
        self.refresh_tracking();
        self.on_focus_changed();
        Response::data(json!({ "pane": id, "workspace": workspace_index }))
    }

    pub fn pane_exited(&mut self, id: PaneId) {
        if let Some(mut p) = self.panes.remove(&id) {
            p.reap();
        }
        self.commands.remove(&id);
        for ws in &mut self.workspaces {
            if let Some(i) = ws.panes.iter().position(|p| *p == id) {
                ws.panes.remove(i);
                if ws.focus > i || ws.focus >= ws.panes.len() {
                    ws.focus = ws.focus.saturating_sub(1);
                }
                if ws.panes.len() <= 1 {
                    ws.zoomed = false;
                }
            }
        }
        let before = self.workspaces.len();
        let active_index = self.ws().map(|w| w.index);
        self.workspaces.retain(|w| !w.panes.is_empty());
        if self.workspaces.is_empty() {
            self.quit = true;
            return;
        }
        if self.workspaces.len() != before {
            self.active = active_index
                .and_then(|i| self.workspaces.iter().position(|w| w.index == i))
                .unwrap_or_else(|| self.active.min(self.workspaces.len() - 1));
        }
        self.relayout();
        self.refresh_tracking();
    }

    // ------------------------------------------------------------- tracking

    fn is_agent_command(&self, cmd: &str) -> bool {
        // Claude Code's process title is its version number (e.g. "2.1.3").
        let versionish = cmd.chars().next().is_some_and(|c| c.is_ascii_digit()) && cmd.contains('.');
        versionish || self.cfg.general.agent_commands.iter().any(|a| cmd.starts_with(a.as_str()))
    }

    /// Is this pane currently an agent (process match, or it reported state)?
    pub fn pane_is_agent(&self, id: PaneId) -> bool {
        if self.panes.get(&id).and_then(|p| p.launched_command.as_deref())
            .is_some_and(|name| self.is_agent_command(name))
        {
            return true;
        }
        let cmd = self.commands.get(&id).map(String::as_str).unwrap_or("");
        if SHELLS.contains(&cmd) {
            return false;
        }
        let reported = self.panes.get(&id).is_some_and(|p| {
            p.agent_state != AgentState::Unknown || p.resume_info.is_some()
        });
        reported || self.is_agent_command(cmd)
    }

    fn workspace_counts(&self, ws: &Workspace) -> bool {
        if self.agents_only {
            ws.name == "agents"
        } else {
            ws.tracked
        }
    }

    pub fn compute_counts(&self) -> Counts {
        let mut c = Counts::default();
        for ws in self.workspaces.iter().filter(|w| self.workspace_counts(w)) {
            for id in &ws.panes {
                if !self.pane_is_agent(*id) {
                    continue;
                }
                c.total += 1;
                if self.panes.get(id).is_some_and(|p| {
                    p.agent_state == AgentState::Working
                        || (p.agent_state == AgentState::Unknown && p.recently_active(Duration::from_secs(2)))
                }) {
                    c.busy += 1;
                } else {
                    c.finished += 1;
                }
            }
        }
        c
    }

    pub fn window_title(&self) -> String {
        if self.counts.total == 0 {
            "rdreh".into()
        } else {
            format!("[Finished: {}/{}] rdreh", self.counts.finished, self.counts.total)
        }
    }

    /// Re-read foreground commands, recount, push the badge.
    pub fn refresh_tracking(&mut self) {
        self.commands = self.panes.iter().map(|(id, p)| (*id, p.current_command())).collect();
        // A pane whose agent exited back to the shell is no longer "finished".
        for (id, cmd) in &self.commands {
            if SHELLS.contains(&cmd.as_str())
                && let Some(p) = self.panes.get_mut(id)
                && (p.agent_state != AgentState::Unknown || p.resume_info.is_some())
            {
                p.agent_state = AgentState::Unknown;
                p.agent_reply = None;
                p.resume_info = None;
                p.unseen_finish = false;
            }
        }
        self.counts = self.compute_counts();
        self.desktop.badge(if self.badge { self.counts.finished as i64 } else { 0 });
    }

    fn compact_all(&mut self) -> Response {
        let mut sent = Vec::new();
        let mut skipped = Vec::new();
        for ws in &self.workspaces {
            for id in &ws.panes {
                let Some(pane) = self.panes.get(id) else { continue };
                let eligible = pane.current_command() == "codex"
                    && pane.agent_state == AgentState::Idle
                    && !matches!(pane.agent_reply, Some(AgentReply::Decision { .. }))
                    && !pane.mid_frame()
                    && pane.parser.lock().is_ok_and(|parser| codex_live_status(parser.screen()) == Some(AgentTab::Ready));
                if eligible && pane.try_write(b"\x1b[200~/compact\x1b[201~\r").is_ok() {
                    sent.push(*id);
                } else if self.pane_is_agent(*id) {
                    skipped.push(*id);
                }
            }
        }
        self.flash(format!("Compaction requested in {} panes · {} skipped", sent.len(), skipped.len()));
        Response::data(json!({"sent": sent, "skipped": skipped}))
    }

    pub fn command_of(&self, id: PaneId) -> &str {
        self.commands.get(&id).map(String::as_str).unwrap_or("")
    }

    fn resolve_pane(&self, explicit: Option<u32>, peer_pid: Option<u32>) -> Option<PaneId> {
        if let Some(id) = explicit.filter(|id| self.panes.contains_key(id)) {
            return Some(id);
        }
        let by_pid: HashMap<u32, PaneId> =
            self.panes.iter().filter_map(|(id, p)| Some((p.child_pid()?, *id))).collect();
        peer_pid
            .into_iter()
            .flat_map(procinfo::ancestry)
            .find_map(|pid| by_pid.get(&pid).copied())
    }

    fn set_agent_state(&mut self, id: PaneId, state: AgentState) {
        let focused_visible = self.ws().is_some_and(|w| w.focused() == Some(id));
        let ws_name = self
            .workspaces
            .iter()
            .find(|w| w.panes.contains(&id))
            .map(|w| format!("{}:{}", w.index, w.name))
            .unwrap_or_default();
        let Some(p) = self.panes.get_mut(&id) else { return };
        let was = p.agent_state;
        p.agent_state = state;
        if was == AgentState::Working && state == AgentState::Idle {
            p.unseen_finish = !focused_visible;
            if self.notifs {
                self.desktop.notify("rdreh", format!("Agent finished in {ws_name}"));
            }
        }
        self.refresh_tracking();
    }

    // ---------------------------------------------------------------- input

    pub fn handle_term_event(&mut self, ev: TermEvent) {
        if !matches!(&ev, TermEvent::Key(k) if k.kind == KeyEventKind::Release) {
            self.left_boundary = None;
        }
        match ev {
            TermEvent::Key(k) if k.kind != KeyEventKind::Release => self.handle_key(k),
            TermEvent::Mouse(m) => self.handle_mouse(m),
            TermEvent::Paste(text) => match &mut self.mode {
                Mode::Agents { query: Some(query), selected, .. } => {
                    query.push_str(&crate::paste::one_line(&text));
                    *selected = None;
                }
                Mode::Copy(CopyState { search_input: Some(input), .. }) => {
                    input.push_str(&crate::paste::one_line(&text));
                }
                Mode::Agents { .. } | Mode::Leader(_) | Mode::GoTo { persistent: true } => {}
                _ => self.paste_text(&text, false),
            },
            TermEvent::Resize(w, h) => self.resize(w, h),
            _ => {}
        }
    }

    fn paste_text(&mut self, text: &str, force_one_line: bool) {
        let cwd = self.focused_cwd();
        let files = crate::paste::file_list_in(text, Some(&cwd)).or_else(|| {
            if !text.contains(['\r', '\n']) {
                return None;
            }
            let uri_text = crate::clipboard::read_clipboard_uris()?;
            crate::paste::uris_match_paste(&uri_text, text)
                .then(|| crate::paste::file_list_in(&uri_text, Some(&cwd)))
                .flatten()
        });
        let single_line = (force_one_line || self.cfg.general.paste_single_line)
            && files.is_none()
            && text.contains(['\r', '\n']);
        let flattened = single_line.then(|| crate::paste::one_line(text));
        let text = files.as_deref().or(flattened.as_deref()).unwrap_or(text);

        if let Mode::Prompt { input, .. } = &mut self.mode {
            input.push_str(&crate::paste::one_line(text));
            return;
        }
        if let Some(p) = self.focused_pane() {
            p.reset_scroll();
            let bracketed = p.parser.lock().unwrap().screen().bracketed_paste();
            if bracketed {
                p.write(format!("\x1b[200~{text}\x1b[201~").as_bytes());
            } else {
                p.write(text.replace("\r\n", "\r").replace('\n', "\r").as_bytes());
            }
        }
    }

    fn forward_key(&mut self, key: KeyEvent) {
        if let Some(p) = self.focused_pane() {
            let app_cursor = p.parser.lock().unwrap().screen().application_cursor();
            if let Some(bytes) = keys::encode_key(key, app_cursor) {
                p.reset_scroll();
                p.write(&bytes);
            }
        }
    }

    fn handle_key(&mut self, key: KeyEvent) {
        match self.mode.clone() {
            Mode::Normal => self.normal_key(key),
            Mode::Copy(state) => self.handle_copy_key(key, state),
            Mode::Prefix => {
                self.mode = Mode::Normal;
                self.prefix_key(key);
            }
            Mode::GoTo { persistent } => {
                if !persistent {
                    self.mode = Mode::Normal;
                }
                match key.code {
                    KeyCode::Char('g') if !persistent => self.mode = Mode::GoTo { persistent: true },
                    KeyCode::Char('h') | KeyCode::Left => self.focus_dir(Dir::Left),
                    KeyCode::Char('j') | KeyCode::Down => self.focus_dir(Dir::Down),
                    KeyCode::Char('k') | KeyCode::Up => self.focus_dir(Dir::Up),
                    KeyCode::Char('l') | KeyCode::Right => self.focus_dir(Dir::Right),
                    KeyCode::Char('[') => self.step_workspace(false),
                    KeyCode::Char(']') => self.step_workspace(true),
                    KeyCode::Char('y') if persistent => self.copy_pane_path(self.ws().and_then(Workspace::focused)),
                    KeyCode::Char(' ') if persistent => self.mode = Mode::Leader(LeaderGroup::Root),
                    KeyCode::Esc | KeyCode::Char('i' | 'q') if persistent => self.mode = Mode::Normal,
                    _ => {}
                }
            }
            Mode::Help => self.mode = Mode::Normal,
            Mode::Agents { tab, selected, query } => self.agents_key(key, tab, selected, query),
            Mode::Leader(group) => self.leader_key(group, key),
            Mode::Confirm(kind) => {
                self.mode = Mode::Normal;
                if matches!(key.code, KeyCode::Char('y' | 'Y')) {
                    match kind {
                        ConfirmKind::Quit => self.quit = true,
                        ConfirmKind::CloseWorkspace => self.close_workspace(),
                    }
                }
            }
            Mode::Prompt { kind, mut input } => match key.code {
                KeyCode::Esc => self.mode = Mode::Normal,
                KeyCode::Enter => {
                    self.mode = Mode::Normal;
                    self.submit_prompt(kind, input.trim());
                }
                KeyCode::Backspace => {
                    input.pop();
                    self.mode = Mode::Prompt { kind, input };
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    input.push(c);
                    self.mode = Mode::Prompt { kind, input };
                }
                _ => self.mode = Mode::Prompt { kind, input },
            },
        }
    }

    fn leader_key(&mut self, group: LeaderGroup, key: KeyEvent) {
        if key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
            return;
        }
        self.mode = Mode::GoTo { persistent: true };
        match (group, key.code) {
            (LeaderGroup::Root, KeyCode::Char('w')) => self.mode = Mode::Leader(LeaderGroup::Panes),
            (LeaderGroup::Root, KeyCode::Tab) => self.mode = Mode::Leader(LeaderGroup::Workspaces),
            (LeaderGroup::Root, KeyCode::Char('f')) => self.mode = Mode::Leader(LeaderGroup::Find),
            (LeaderGroup::Root, KeyCode::Char('?')) => self.mode = Mode::Leader(LeaderGroup::Root),
            (LeaderGroup::Panes, KeyCode::Char('-')) => self.add_pane_in_layout(Some(Layout::Rows)),
            (LeaderGroup::Panes, KeyCode::Char('|')) => self.add_pane_in_layout(Some(Layout::Dual)),
            (LeaderGroup::Panes, KeyCode::Char('d')) => self.close_pane(),
            (LeaderGroup::Panes, KeyCode::Char('m')) => self.toggle_zoom(),
            (LeaderGroup::Panes, KeyCode::Char('w')) => self.focus_previous_pane(),
            (LeaderGroup::Workspaces, KeyCode::Tab) => {
                let cwd = self.focused_cwd();
                self.add_project(&cwd, Some(Layout::Single));
            }
            (LeaderGroup::Workspaces, KeyCode::Char('[')) => self.step_workspace(false),
            (LeaderGroup::Workspaces, KeyCode::Char(']')) => self.step_workspace(true),
            (LeaderGroup::Workspaces, KeyCode::Char('l')) => {
                if let Some(index) = self.previous_workspace {
                    self.switch_workspace(index);
                } else {
                    self.flash("No previous workspace");
                }
            }
            (LeaderGroup::Find, KeyCode::Char('a')) => {
                self.mode = Mode::Agents { tab: AgentTab::All, selected: None, query: Some(String::new()) };
            }
            _ => {}
        }
    }

    fn normal_key(&mut self, key: KeyEvent) {
        let m = key.modifiers;
        let shift_only = m == KeyModifiers::SHIFT;
        let alt = m.contains(KeyModifiers::ALT) && !m.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('b') if m == KeyModifiers::CONTROL => self.mode = Mode::Prefix,
            KeyCode::Left if m.is_empty() && key.kind == KeyEventKind::Press => {
                if let Some((id, cursor)) = self.prompt_cursor() {
                    let requested = Instant::now();
                    self.left_boundary = Some((requested, id, cursor));
                    let events = self.events.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(160)).await;
                        let _ = events.send(Event::CheckLeftBoundary(requested));
                    });
                }
                self.forward_key(key);
            }
            KeyCode::Left if shift_only => self.focus_dir(Dir::Left),
            KeyCode::Right if shift_only => self.focus_dir(Dir::Right),
            KeyCode::Up if shift_only => self.focus_dir(Dir::Up),
            KeyCode::Down if shift_only => self.focus_dir(Dir::Down),
            KeyCode::PageUp if shift_only => self.scroll_focused(true),
            KeyCode::PageDown if shift_only => self.scroll_focused(false),
            KeyCode::Char(c) if alt => match c {
                '0'..='9' => self.switch_workspace(c as u8 - b'0'),
                '`' => self.cycle_pane(),
                'l' => self.cycle_layout(),
                'z' => self.toggle_zoom(),
                'v' => self.enter_copy_mode(),
                '=' | 'r' => self.reset_layout(),
                't' => self.toggle_tracked(),
                'f' => self.toggle_scope(),
                'n' => self.toggle_notifs(),
                'a' => self.open_agents(),
                'y' => self.copy_pane_path(self.ws().and_then(Workspace::focused)),
                _ => self.forward_key(key),
            },
            _ => self.forward_key(key),
        }
    }

    fn prefix_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('b') => self.forward_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL)),
            KeyCode::Char('h' | '?') => self.mode = Mode::Help,
            KeyCode::Char('g') => self.mode = Mode::GoTo { persistent: false },
            KeyCode::Char('m') => self.mode = Mode::GoTo { persistent: true },
            KeyCode::Char('w') => self.open_agents(),
            KeyCode::Char('y') => self.copy_pane_path(self.ws().and_then(Workspace::focused)),
            KeyCode::Char('[' | 'v') => self.enter_copy_mode(),
            KeyCode::Char('p' | ']') => {
                if let Some(text) = crate::clipboard::read_clipboard() {
                    self.paste_text(&text, false);
                }
            }
            KeyCode::Char('P') => {
                if let Some(text) = crate::clipboard::read_clipboard() {
                    self.paste_text(&text, true);
                }
            }
            KeyCode::Char('c') => {
                let cwd = self.focused_cwd();
                self.add_project(&cwd, Some(Layout::Single));
            }
            KeyCode::Char('%' | '|' | '"' | '-' | 'n') => self.add_pane(),
            KeyCode::Char('x') => self.close_pane(),
            KeyCode::Char('&') => self.mode = Mode::Confirm(ConfirmKind::CloseWorkspace),
            KeyCode::Char(',') => {
                let input = self.ws().map(|w| w.name.clone()).unwrap_or_default();
                self.mode = Mode::Prompt { kind: PromptKind::Rename, input };
            }
            KeyCode::Char('a') => {
                let input = format!("{}/", self.focused_cwd().display());
                self.mode = Mode::Prompt { kind: PromptKind::AddProject, input };
            }
            KeyCode::Char('d') => self.detach_requested = true,
            KeyCode::Char('q') => self.mode = Mode::Confirm(ConfirmKind::Quit),
            KeyCode::Char('o') => self.cycle_pane(),
            KeyCode::Char('=') => self.reset_layout(),
            KeyCode::Char(' ') => self.cycle_layout(),
            KeyCode::Char('z') => self.toggle_zoom(),
            KeyCode::Char(c @ '0'..='9') => self.switch_workspace(c as u8 - b'0'),
            KeyCode::Left => self.focus_dir(Dir::Left),
            KeyCode::Right => self.focus_dir(Dir::Right),
            KeyCode::Up => self.focus_dir(Dir::Up),
            KeyCode::Down => self.focus_dir(Dir::Down),
            _ => {}
        }
    }

    pub fn enter_copy_mode(&mut self) {
        let (pane_id, cursor_abs_row, cursor_col) = {
            let Some(pane) = self.focused_pane() else { return };
            let pane_id = pane.id;
            let parser = pane.parser.lock().unwrap();
            let screen = parser.screen();
            let total_history = screen.scrollback_len();
            let sb = screen.scrollback();
            let (rows, cols) = {
                let (r, c) = screen.size();
                (r.get(), c.get())
            };
            let top_abs = total_history.saturating_sub(sb);
            let (cur_row, cur_col) = screen.cursor_position();
            let (cursor_abs_row, cursor_col) = if cur_row < rows && cur_col < cols {
                (top_abs + cur_row as usize, cur_col)
            } else {
                (top_abs + rows.saturating_sub(1) as usize, 0)
            };
            (pane_id, cursor_abs_row, cursor_col)
        };

        self.mode = Mode::Copy(CopyState {
            pane_id,
            cursor_abs_row,
            cursor_col,
            selection_anchor: None,
            line_wise: false,
            mouse_dragging: false,
            search: None,
            search_input: None,
        });
        self.dirty.store(true, Ordering::Release);
    }

    pub fn exit_copy_mode(&mut self) {
        if let Mode::Copy(state) = &self.mode
            && let Some(pane) = self.panes.get(&state.pane_id)
        {
            pane.reset_scroll();
        }
        self.mode = Mode::Normal;
        self.dirty.store(true, Ordering::Release);
    }

    pub fn copy_selection(&mut self) {
        let Mode::Copy(state) = &self.mode else { return };
        let pane_id = state.pane_id;
        let Some(pane) = self.panes.get(&pane_id) else {
            self.mode = Mode::Normal;
            return;
        };

        let cols = {
            let p = pane.parser.lock().unwrap();
            p.screen().size().1.get()
        };

        let (start_abs, start_col, end_abs, end_col) = match state.selection_anchor {
            Some((a_row, a_col)) => {
                let (sr, sc, er, ec) = if a_row < state.cursor_abs_row
                    || (a_row == state.cursor_abs_row && a_col <= state.cursor_col)
                {
                    (a_row, a_col, state.cursor_abs_row, state.cursor_col)
                } else {
                    (state.cursor_abs_row, state.cursor_col, a_row, a_col)
                };
                if state.line_wise {
                    (sr, 0, er, cols.saturating_sub(1))
                } else {
                    (sr, sc, er, ec)
                }
            }
            None => (state.cursor_abs_row, 0, state.cursor_abs_row, cols.saturating_sub(1)),
        };

        let text = pane.extract_text(start_abs, start_col, end_abs, end_col);
        pane.reset_scroll();
        if !text.is_empty() {
            let lines = text.lines().count().max(1);
            let chars = text.chars().count();
            let osc52 = crate::clipboard::copy_to_clipboard(&text);
            self.pending_clipboard.push(osc52);
            self.flash(format!("Copied {chars} chars ({lines} lines) to clipboard"));
        }
        self.mode = Mode::Normal;
        self.dirty.store(true, Ordering::Release);
    }

    fn copy_move_cursor(&mut self, mut state: CopyState, delta_row: isize, delta_col: isize) {
        let Some(pane) = self.panes.get(&state.pane_id) else { return };
        let mut p = pane.parser.lock().unwrap();
        let screen = p.screen_mut();
        let total_history = screen.scrollback_len();
        let (rows, cols) = {
            let (r, c) = screen.size();
            (r.get(), c.get())
        };
        let total_rows = total_history + rows as usize;
        if total_rows == 0 {
            return;
        }

        let cur_abs = state.cursor_abs_row as isize + delta_row;
        let new_abs = cur_abs.clamp(0, (total_rows - 1) as isize) as usize;
        let cur_col = state.cursor_col as isize + delta_col;
        let new_col = cur_col.clamp(0, (cols.saturating_sub(1)) as isize) as u16;

        state.cursor_abs_row = new_abs;
        state.cursor_col = new_col;

        let mut cur_sb = screen.scrollback();
        let top_abs = total_history.saturating_sub(cur_sb);
        let bottom_abs = top_abs + (rows as usize).saturating_sub(1);

        if new_abs < top_abs {
            cur_sb = total_history.saturating_sub(new_abs);
            screen.set_scrollback(cur_sb);
        } else if new_abs > bottom_abs {
            let top_needed = new_abs.saturating_sub((rows as usize).saturating_sub(1));
            cur_sb = total_history.saturating_sub(top_needed);
            screen.set_scrollback(cur_sb);
        }

        self.mode = Mode::Copy(state);
        self.dirty.store(true, Ordering::Release);
    }

    fn copy_find(&mut self, state: CopyState, forward: bool) {
        let Some(query) = state.search.as_deref() else {
            self.mode = Mode::Copy(state);
            self.flash("Use / to search scrollback");
            return;
        };
        let Some(pane) = self.panes.get(&state.pane_id) else { return };
        let found = {
            let Ok(mut parser) = pane.parser.lock() else { return };
            let screen = parser.screen_mut();
            find_scrollback(screen, query, (state.cursor_abs_row, state.cursor_col), forward)
        };
        if let Some((row, col)) = found {
            let row_delta = row as isize - state.cursor_abs_row as isize;
            let col_delta = col as isize - state.cursor_col as isize;
            self.copy_move_cursor(state, row_delta, col_delta);
        } else {
            self.mode = Mode::Copy(state);
            self.flash("No scrollback match");
        }
    }

    fn handle_copy_key(&mut self, key: KeyEvent, mut state: CopyState) {
        let m = key.modifiers;
        let ctrl = m.contains(KeyModifiers::CONTROL);

        if let Some(mut input) = state.search_input.take() {
            match key.code {
                KeyCode::Esc => self.mode = Mode::Copy(state),
                KeyCode::Enter => {
                    if !input.is_empty() {
                        state.search = Some(input);
                    }
                    self.copy_find(state, true);
                }
                _ => {
                    match key.code {
                        KeyCode::Backspace => { input.pop(); }
                        KeyCode::Char(c) if !ctrl && !m.contains(KeyModifiers::ALT) => input.push(c),
                        _ => {}
                    }
                    state.search_input = Some(input);
                    self.mode = Mode::Copy(state);
                }
            }
            return;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.exit_copy_mode(),
            KeyCode::Char('c') if ctrl => self.exit_copy_mode(),
            KeyCode::Char('/') => {
                state.search_input = Some(String::new());
                self.mode = Mode::Copy(state);
            }
            KeyCode::Char('n' | 'N') => self.copy_find(state, key.code == KeyCode::Char('n')),
            KeyCode::Char('v') => {
                if state.selection_anchor.is_some() && !state.line_wise {
                    state.selection_anchor = None;
                } else {
                    state.selection_anchor = Some((state.cursor_abs_row, state.cursor_col));
                    state.line_wise = false;
                }
                self.mode = Mode::Copy(state);
                self.dirty.store(true, Ordering::Release);
            }
            KeyCode::Char('V') => {
                if state.selection_anchor.is_some() && state.line_wise {
                    state.selection_anchor = None;
                } else {
                    state.selection_anchor = Some((state.cursor_abs_row, 0));
                    state.line_wise = true;
                }
                self.mode = Mode::Copy(state);
                self.dirty.store(true, Ordering::Release);
            }
            KeyCode::Char(' ') => {
                if state.selection_anchor.is_none() {
                    state.selection_anchor = Some((state.cursor_abs_row, state.cursor_col));
                    state.line_wise = false;
                    self.mode = Mode::Copy(state);
                    self.dirty.store(true, Ordering::Release);
                }
            }
            KeyCode::Char('y') | KeyCode::Enter => self.copy_selection(),
            KeyCode::Up | KeyCode::Char('k') => self.copy_move_cursor(state, -1, 0),
            KeyCode::Down | KeyCode::Char('j') => self.copy_move_cursor(state, 1, 0),
            KeyCode::Left | KeyCode::Char('h') => self.copy_move_cursor(state, 0, -1),
            KeyCode::Right | KeyCode::Char('l') => self.copy_move_cursor(state, 0, 1),
            KeyCode::Home | KeyCode::Char('0') | KeyCode::Char('^') => {
                state.cursor_col = 0;
                self.mode = Mode::Copy(state);
                self.dirty.store(true, Ordering::Release);
            }
            KeyCode::End | KeyCode::Char('$') => {
                if let Some(pane) = self.panes.get(&state.pane_id) {
                    let cols = pane.parser.lock().unwrap().screen().size().1.get();
                    state.cursor_col = cols.saturating_sub(1);
                    self.mode = Mode::Copy(state);
                    self.dirty.store(true, Ordering::Release);
                }
            }
            KeyCode::PageUp | KeyCode::PageDown | KeyCode::Char('u' | 'b' | 'd' | 'f')
                if ctrl || matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) =>
            {
                if let Some(pane) = self.panes.get(&state.pane_id) {
                    let rows = pane.parser.lock().unwrap().screen().size().0.get();
                    let step = (rows as isize / 2).max(1);
                    let up = matches!(key.code, KeyCode::PageUp | KeyCode::Char('u' | 'b'));
                    let step = if up { -step } else { step };
                    self.copy_move_cursor(state, step, 0);
                }
            }
            KeyCode::Char('g') => {
                if let Some(pane) = self.panes.get(&state.pane_id) {
                    let mut p = pane.parser.lock().unwrap();
                    let screen = p.screen_mut();
                    let total_history = screen.scrollback_len();
                    screen.set_scrollback(total_history);
                    state.cursor_abs_row = 0;
                    state.cursor_col = 0;
                    self.mode = Mode::Copy(state);
                    self.dirty.store(true, Ordering::Release);
                }
            }
            KeyCode::Char('G') => {
                if let Some(pane) = self.panes.get(&state.pane_id) {
                    let mut p = pane.parser.lock().unwrap();
                    let screen = p.screen_mut();
                    let total_history = screen.scrollback_len();
                    let rows = screen.size().0.get() as usize;
                    screen.set_scrollback(0);
                    state.cursor_abs_row = (total_history + rows).saturating_sub(1);
                    self.mode = Mode::Copy(state);
                    self.dirty.store(true, Ordering::Release);
                }
            }
            _ => {}
        }
    }

    fn submit_prompt(&mut self, kind: PromptKind, input: &str) {
        if input.is_empty() {
            return;
        }
        match kind {
            PromptKind::Rename => {
                if let Some(ws) = self.ws_mut() {
                    ws.name = input.to_string();
                }
            }
            PromptKind::AddProject => {
                if let Some(i) = self.add_project(&expand_tilde(input), None) {
                    self.flash(format!("Added workspace {i}"));
                }
            }
        }
    }

    fn scroll_focused(&mut self, up: bool) {
        if let Some(p) = self.focused_pane() {
            let rows = p.parser.lock().unwrap().screen().size().0.get() as isize;
            p.scroll(if up { rows / 2 } else { -rows / 2 });
        }
    }

    /// Ctrl+click: opens the URL or file under (`col`, `row`) of pane `id`,
    /// resolving relative paths against the pane's cwd. Returns false when
    /// there is no word there, so the click is handled as usual.
    fn open_link_at(&mut self, id: PaneId, col: u16, row: u16) -> bool {
        let Some(p) = self.panes.get(&id) else { return false };
        let parsed = {
            let parser = p.parser.lock().unwrap();
            links::line_at(parser.screen(), row, col).and_then(|(line, idx)| links::split_token_at(&line, idx))
        };
        let Some((tok, line)) = parsed else { return false };
        let cwd = p.cwd().or_else(|| std::env::current_dir().ok()).unwrap_or_default();
        let label = match line {
            Some(l) => format!("{tok}:{l}"),
            None => tok.clone(),
        };
        match links::resolve(&tok, line, &cwd) {
            Some(target) => match links::open(&target, self.cfg.general.terminal.as_deref()) {
                Ok(()) => self.flash(format!("Opening {label}")),
                Err(e) => self.flash(format!("Could not open {label}: {e}")),
            },
            None => self.flash(format!("Not a link or existing file: {tok} (cwd: {})", cwd.display())),
        }
        true
    }

    fn handle_mouse(&mut self, m: MouseEvent) {
        if matches!(self.mode, Mode::Agents { .. } | Mode::Leader(_)) {
            return;
        }
        if self.link_click {
            match m.kind {
                MouseEventKind::Drag(MouseButton::Left) => return,
                MouseEventKind::Up(MouseButton::Left) => {
                    self.link_click = false;
                    return;
                }
                MouseEventKind::Down(_) => self.link_click = false,
                _ => {}
            }
        }
        let pos = Position::new(m.column, m.row);
        let tab_hit = if let MouseEventKind::Down(MouseButton::Left) = m.kind {
            self.tab_hits.iter().find(|(_, r)| r.contains(pos)).map(|(idx, _)| *idx)
        } else {
            None
        };
        if let Some(index) = tab_hit {
            if matches!(self.mode, Mode::Copy(_)) {
                self.exit_copy_mode();
            }
            self.switch_workspace(index);
            return;
        }

        let Some((id, rect)) = self.visible.iter().find(|(_, r)| r.contains(pos)).copied() else {
            if matches!(self.mode, Mode::Copy(_)) && matches!(m.kind, MouseEventKind::Down(_)) {
                self.exit_copy_mode();
            }
            return;
        };

        let inner_rect = inner(rect);
        let in_inner = inner_rect.contains(pos);
        let (col, row) = if in_inner {
            (m.column - inner_rect.x, m.row - inner_rect.y)
        } else {
            (0, 0)
        };

        if in_inner
            && matches!(m.kind, MouseEventKind::Down(MouseButton::Left))
            && m.modifiers.contains(KeyModifiers::CONTROL)
            && self.open_link_at(id, col, row)
        {
            self.link_click = true;
            return;
        }

        if let Mode::Copy(mut state) = self.mode.clone() {
            if state.pane_id == id && in_inner {
                let Some(p) = self.panes.get(&id) else { return };
                let (total_history, sb) = {
                    let parser = p.parser.lock().unwrap();
                    let s = parser.screen();
                    (s.scrollback_len(), s.scrollback())
                };
                let top_abs = total_history.saturating_sub(sb);
                let abs_row = top_abs + row as usize;

                match m.kind {
                    MouseEventKind::Down(MouseButton::Left) => {
                        state.cursor_abs_row = abs_row;
                        state.cursor_col = col;
                        state.selection_anchor = Some((abs_row, col));
                        state.line_wise = false;
                        state.mouse_dragging = true;
                        self.mode = Mode::Copy(state);
                        self.dirty.store(true, Ordering::Release);
                        return;
                    }
                    MouseEventKind::Drag(MouseButton::Left) => {
                        state.cursor_abs_row = abs_row;
                        state.cursor_col = col;
                        self.mode = Mode::Copy(state);
                        self.dirty.store(true, Ordering::Release);
                        return;
                    }
                    MouseEventKind::Up(MouseButton::Left) => {
                        if state.mouse_dragging {
                            state.mouse_dragging = false;
                            if let Some((a_row, a_col)) = state.selection_anchor
                                && (a_row != abs_row || a_col != col)
                            {
                                state.cursor_abs_row = abs_row;
                                state.cursor_col = col;
                                self.mode = Mode::Copy(state);
                                self.copy_selection();
                                return;
                            }
                            self.mode = Mode::Copy(state);
                            self.dirty.store(true, Ordering::Release);
                        }
                        return;
                    }
                    MouseEventKind::ScrollUp => {
                        self.copy_move_cursor(state, -3, 0);
                        return;
                    }
                    MouseEventKind::ScrollDown => {
                        self.copy_move_cursor(state, 3, 0);
                        return;
                    }
                    _ => {}
                }
            } else if matches!(m.kind, MouseEventKind::Down(_)) {
                self.exit_copy_mode();
            }
        }

        if let MouseEventKind::Down(_) = m.kind
            && let Some(ws) = self.ws_mut()
            && let Some(i) = ws.panes.iter().position(|p| *p == id)
            && ws.focus != i
        {
            ws.focus = i;
            self.on_focus_changed();
            return; // focusing click is not forwarded
        }

        let Some(p) = self.panes.get(&id) else { return };
        let (mode, enc, alt_screen) = {
            let parser = p.parser.lock().unwrap();
            let s = parser.screen();
            (s.mouse_protocol_mode(), s.mouse_protocol_encoding(), s.alternate_screen())
        };

        if mode != vt100::MouseProtocolMode::None {
            if in_inner
                && let Some(bytes) = keys::encode_mouse(&m, col, row, mode, enc)
            {
                p.write(&bytes);
            }
            return;
        }

        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if in_inner {
                    self.mouse_down_pos = Some((id, m.column, m.row));
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if in_inner
                    && let Some((down_id, down_x, down_y)) = self.mouse_down_pos
                    && down_id == id
                    && (m.column != down_x || m.row != down_y)
                {
                    let parser = p.parser.lock().unwrap();
                    let s = parser.screen();
                    let total_history = s.scrollback_len();
                    let sb = s.scrollback();
                    let top_abs = total_history.saturating_sub(sb);
                    let start_col = down_x.saturating_sub(inner_rect.x);
                    let start_row = down_y.saturating_sub(inner_rect.y);
                    let anchor_abs = top_abs + start_row as usize;
                    let cur_abs = top_abs + row as usize;
                    self.mode = Mode::Copy(CopyState {
                        pane_id: id,
                        cursor_abs_row: cur_abs,
                        cursor_col: col,
                        selection_anchor: Some((anchor_abs, start_col)),
                        line_wise: false,
                        mouse_dragging: true,
                        search: None,
                        search_input: None,
                    });
                    self.mouse_down_pos = None;
                    self.dirty.store(true, Ordering::Release);
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                self.mouse_down_pos = None;
            }
            MouseEventKind::ScrollUp => {
                if alt_screen {
                    p.write(b"\x1b[A\x1b[A\x1b[A");
                } else {
                    p.scroll(3);
                }
            }
            MouseEventKind::ScrollDown => {
                if alt_screen {
                    p.write(b"\x1b[B\x1b[B\x1b[B");
                } else {
                    p.scroll(-3);
                }
            }
            _ => {}
        }
    }

    // -------------------------------------------------------------- toggles

    fn toggle_tracked(&mut self) {
        let Some(ws) = self.ws_mut() else { return };
        ws.tracked = !ws.tracked;
        let msg = format!(
            "Workspace {} ({}): {} [Alt+t]",
            ws.index,
            ws.name,
            if ws.tracked { "INCLUDED in agent math" } else { "EXCLUDED from agent math" }
        );
        self.flash(msg);
        self.refresh_tracking();
    }

    fn toggle_scope(&mut self) {
        self.agents_only = !self.agents_only;
        self.flash(if self.agents_only {
            "Finish tracking: AGENTS WORKSPACE ONLY [Alt+f]"
        } else {
            "Finish tracking: ALL TRACKED WORKSPACES [Alt+f]"
        });
        self.refresh_tracking();
    }

    fn apply_toggle(cur: bool, action: &str) -> bool {
        match action {
            "on" | "enable" => true,
            "off" | "disable" | "mute" => false,
            _ => !cur,
        }
    }

    fn toggle_notifs(&mut self) {
        self.set_notifs("toggle");
    }

    fn set_notifs(&mut self, action: &str) -> String {
        self.notifs = Self::apply_toggle(self.notifs, action);
        let msg = format!("Desktop notifications: {}", if self.notifs { "ENABLED" } else { "MUTED" });
        self.flash(msg.clone());
        msg
    }

    fn set_badge(&mut self, action: &str) -> String {
        self.badge = Self::apply_toggle(self.badge, action);
        self.refresh_tracking();
        let msg = format!("Taskbar badge: {}", if self.badge { "ENABLED" } else { "MUTED" });
        self.flash(msg.clone());
        msg
    }

    // ------------------------------------------------------------------ IPC

    pub fn handle_ipc(&mut self, req: Request, peer_pid: Option<u32>) -> Response {
        match req {
            Request::State { state, pane, reply } => {
                let st = match state.as_str() {
                    "working" | "busy" => AgentState::Working,
                    "idle" | "done" | "finished" => AgentState::Idle,
                    "reset" | "none" => AgentState::Unknown,
                    other => return Response::err(format!("unknown state {other:?}")),
                };
                if reply.as_ref().is_some_and(|reply| st != AgentState::Idle || !reply.is_valid()) {
                    return Response::err("expected a valid reply or decision with idle state");
                }
                match self.resolve_pane(pane, peer_pid) {
                    Some(id) => {
                        if let Some(p) = self.panes.get_mut(&id) {
                            p.agent_reply = reply;
                            if st == AgentState::Unknown {
                                p.resume_info = None;
                            }
                        }
                        self.set_agent_state(id, st);
                        Response::ok(format!("pane {id}: {state}"))
                    }
                    None => Response::err("caller is not inside an rdr pane"),
                }
            }
            Request::ResumeInfo { pane, info } => {
                if info.command().is_none() {
                    return Response::err("invalid resume locator for this harness");
                }
                match self.resolve_pane(pane, peer_pid).and_then(|id| self.panes.get_mut(&id)) {
                    Some(p) => {
                        p.resume_info = Some(info);
                        Response { ok: true, ..Response::default() }
                    }
                    None => Response::err("caller is not inside an rdr pane"),
                }
            }
            Request::List => Response::data(self.list_json()),
            Request::Counts => Response::data(json!({
                "total": self.counts.total,
                "busy": self.counts.busy,
                "finished": self.counts.finished,
                "title": self.window_title(),
            })),
            Request::SyncBadge { count } => {
                self.refresh_tracking();
                if let Some(c) = count {
                    self.desktop.badge(c);
                }
                Response::ok("badge synced")
            }
            Request::Notif { action } => Response::ok(self.set_notifs(&action)),
            Request::Badge { action } => Response::ok(self.set_badge(&action)),
            Request::Layout { preset } => match preset.as_str() {
                "cycle" | "next" => {
                    self.cycle_layout();
                    Response::ok("layout cycled")
                }
                "zoom" => {
                    self.toggle_zoom();
                    Response::ok("zoom toggled")
                }
                "reset" => {
                    self.reset_layout();
                    Response::ok("layout reset")
                }
                p => match Layout::parse(p) {
                    Some(l) => {
                        self.set_layout(l);
                        Response::ok(format!("layout {}", l.name()))
                    }
                    None => Response::err(format!("unknown layout {p:?}")),
                },
            },
            Request::Add { dir, layout } => {
                let layout = layout.as_deref().and_then(Layout::parse);
                match self.add_project(Path::new(&dir), layout) {
                    Some(i) => Response::ok(format!("added workspace {i}")),
                    None => Response::err(self.current_message().unwrap_or("add failed").to_string()),
                }
            }
            Request::Spawn { dir, executable, workspace } => {
                self.spawn_project_pane(PathBuf::from(dir), executable, workspace)
            }
            Request::CompactAll => self.compact_all(),
            Request::Send { pane, text, enter } => match self.panes.get(&pane) {
                Some(p) => {
                    if !text.is_empty() {
                        p.write(text.as_bytes());
                    }
                    if enter {
                        p.write(b"\r");
                    }
                    Response::ok(format!("sent to pane {pane}"))
                }
                None => Response::err(format!("unknown pane {pane}")),
            },
            Request::Tail { pane, lines, history } => match self.panes.get(&pane) {
                Some(p) => {
                    let n = if history { usize::MAX } else { lines.unwrap_or(40).clamp(1, 500) };
                    Response::data(json!({
                        "pane": pane, "text": p.tail_text(n), "agent_reply": p.agent_reply,
                        "history": history,
                    }))
                }
                None => Response::err(format!("unknown pane {pane}")),
            },
            Request::Restore { workspaces, replace } => {
                if workspaces.is_empty() {
                    return Response::err("no workspaces to restore");
                }
                let is_static_config = |ws: &Workspace| -> bool {
                    self.cfg.workspaces.get(&ws.index.to_string()).is_some_and(|wc| {
                        wc.tracked == Some(false)
                            && wc.name.as_deref().is_none_or(|n| n == ws.name)
                            && (wc.cmd.is_some() || wc.panes.iter().any(|p| p.cmd.is_some()))
                    })
                };
                if replace {
                    let mut kept = Vec::new();
                    for ws in self.workspaces.drain(..) {
                        if is_static_config(&ws) {
                            kept.push(ws);
                        } else {
                            for id in ws.panes {
                                self.panes.remove(&id);
                            }
                        }
                    }
                    self.workspaces = kept;
                    self.active = 0;
                }
                let mut restored = 0usize;
                let mut active_index = None;
                for ws in workspaces {
                    if replace && self.workspaces.iter().any(|w| w.index == ws.index) {
                        if ws.active {
                            active_index = Some(ws.index);
                        }
                        continue;
                    }
                    let Some(idx) = (if replace || !self.workspaces.iter().any(|w| w.index == ws.index) {
                        Some(ws.index)
                    } else {
                        self.free_index()
                    }) else {
                        break;
                    };
                    let layout = Layout::parse(&ws.layout).unwrap_or(Layout::Quad);
                    let first_cwd = ws
                        .panes
                        .first()
                        .map(|p| p.cwd.clone())
                        .filter(|c| !c.is_empty())
                        .unwrap_or_else(|| ".".into());
                    let resumes: Vec<_> = ws.panes.iter().map(|p| p.resume.clone()).collect();
                    let specs: Vec<PaneConfig> = ws
                        .panes
                        .into_iter()
                        .map(|p| PaneConfig {
                            hold: p.hold.unwrap_or(p.cmd.is_some()),
                            cmd: p.cmd,
                            title: p.title,
                            cwd: if p.cwd.is_empty() { None } else { Some(p.cwd) },
                        })
                        .collect();
                    if specs.is_empty() {
                        continue;
                    }
                    let tracked = ws.tracked.or_else(|| self
                        .cfg
                        .workspaces
                        .get(&idx.to_string())
                        .filter(|wc| wc.name.as_deref().is_none_or(|n| n == ws.name))
                        .and_then(|wc| wc.tracked))
                        .unwrap_or(true);
                    let pos = self.create_workspace(idx, ws.name, layout, tracked, Path::new(&first_cwd), specs);
                    self.workspaces[pos].focus = ws.focus.min(self.workspaces[pos].panes.len().saturating_sub(1));
                    self.workspaces[pos].zoomed = ws.zoomed && self.workspaces[pos].panes.len() > 1;
                    if ws.active {
                        active_index = Some(idx);
                    }
                    let ids = &self.workspaces[pos].panes;
                    if ids.len() == resumes.len() {
                        for (id, resume) in ids.iter().zip(resumes) {
                            if let Some(pane) = self.panes.get_mut(id) {
                                pane.resume_info = resume;
                            }
                        }
                    }
                    restored += 1;
                }
                if let Some(idx) = active_index
                    && let Some(pos) = self.workspaces.iter().position(|w| w.index == idx)
                {
                    self.active = pos;
                }
                self.relayout();
                self.refresh_tracking();
                self.on_focus_changed();
                Response::ok(format!("restored {restored} workspaces"))
            }
            Request::Kill => {
                self.quit = true;
                Response::ok("shutting down")
            }
            Request::RestartIfIdle { expected } => {
                self.refresh_tracking();
                if self.panes.values().any(|p| self.agent_tab(p) == AgentTab::NeedsYou) {
                    return Response::err("agents need input; resolve their decisions before restarting");
                }
                if self.panes.values().any(|p| {
                    p.agent_state == AgentState::Working || self.agent_tab(p) == AgentTab::Working
                }) {
                    return Response::err("agents are still working; wait before restarting");
                }
                if self.list_json() != expected {
                    return Response::err("pane state changed; check the update preview again");
                }
                self.quit = true;
                Response::ok("restarting rdreh")
            }
            Request::Attach { .. } => Response::err("attach is handled by the connection"),
        }
    }

    fn list_json(&self) -> serde_json::Value {
        let workspaces: Vec<_> = self
            .workspaces
            .iter()
            .enumerate()
            .map(|(pos, ws)| {
                let panes: Vec<_> = ws
                    .panes
                    .iter()
                    .enumerate()
                    .filter_map(|(i, id)| {
                        let p = self.panes.get(id)?;
                        let center_status = match self.agent_tab(p) {
                            AgentTab::NeedsYou => "needs_input",
                            AgentTab::Working => "working",
                            AgentTab::Ready => "ready",
                            _ => "inactive",
                        };
                        Some(json!({
                            "id": id,
                            "center_status": center_status,
                            "focused": i == ws.focus,
                            "pid": p.child_pid(),
                            "command": self.command_of(*id),
                            "launcher": p.launched_command,
                            "codex_auto_compact_percent": p.codex_auto_compact_percent,
                            "resume": p.resume_info,
                            "needs_input": matches!(p.agent_reply, Some(AgentReply::Decision { .. })),
                            "title": p.title.clone().or_else(|| p.osc_title()),
                            "agent": self.pane_is_agent(*id),
                            "state": p.agent_state,
                            "recent_output": p.recently_active(Duration::from_secs(2)),
                            "cwd": p.cwd(),
                        }))
                    })
                    .collect();
                json!({
                    "index": ws.index,
                    "name": ws.name,
                    "layout": ws.layout.name(),
                    "zoomed": ws.zoomed,
                    "tracked": ws.tracked,
                    "active": pos == self.active,
                    "panes": panes,
                })
            })
            .collect();
        json!({
            "session": self.cfg.general.session_name,
            "counts": { "total": self.counts.total, "busy": self.counts.busy, "finished": self.counts.finished },
            "notifications": self.notifs,
            "badge": self.badge,
            "finish_scope": if self.agents_only { "agents" } else { "all" },
            "workspaces": workspaces,
        })
    }
}
