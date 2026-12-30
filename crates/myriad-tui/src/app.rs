//! Terminal-independent state: transcript, composer, swarm rail and overlays.
//!
//! The TUI is a pure view. It turns keys into [`Effect`]s and ingests
//! [`UiEvent`]s coming from the session driver and the swarm daemon; nothing
//! here talks to a model or a socket, so every rule is unit-testable.

use std::collections::{HashMap, HashSet};

use myriad_core::ModelInfo;
use myriad_core::session::{SessionSummary, TurnView};
use myriad_core::stream::{TranscriptItem, TurnEvent};
use myriad_swarm::{BoardEvent, SwarmSnapshot, Task, TaskStatus};
use myriad_wire::Usage;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Transcript entries kept before the oldest are dropped.
pub const MAX_ITEMS: usize = 400;
/// Board events kept in the rail ticker.
pub const MAX_BOARD: usize = 200;
/// Worker log lines kept for the inspector.
pub const MAX_LOG: usize = 1000;

/// One-time thinking preprocessing (at ingest/finalize, never per frame):
/// strip `[REDACTED]` markers and split off a leading bolded title block
/// (`"**Inspecting PR workflow**\n\n<body>"`, Responses-summary style).
/// Returns `(title, body)`.
fn process_thinking_text(text: &str) -> (Option<String>, String) {
    let cleaned = text.replace("[REDACTED]", "");
    let trimmed = cleaned.trim_start();
    if let Some(rest) = trimmed.strip_prefix("**")
        && let Some(end) = rest.find("**")
    {
        let after = &rest[end + 2..];
        if after.starts_with("\n\n") || after.starts_with('\n') || after.trim().is_empty() {
            return (
                Some(rest[..end].trim().to_string()),
                after.trim_start().to_string(),
            );
        }
    }
    (None, cleaned)
}

/// History thinking item with title/`[REDACTED]` processing already applied.
fn thinking_from_history(text: String, redacted: bool) -> Item {
    if redacted && text.trim().is_empty() {
        return Item::Thinking {
            text: String::new(),
            title: Some("summary omitted by provider".into()),
            started_ms: 0,
            completed_ms: None,
        };
    }
    let (title, body) = process_thinking_text(&text);
    Item::Thinking {
        text: body,
        title,
        started_ms: 0,
        completed_ms: None,
    }
}

fn model_label(model: &str, effort: Option<&str>) -> String {
    match effort {
        Some(effort) => format!("{model} ({effort})"),
        None => model.to_owned(),
    }
}

fn history_items(items: Vec<TranscriptItem>) -> Vec<Item> {
    let mut out: Vec<Item> = Vec::new();
    for item in items {
        match item {
            TranscriptItem::TurnFooter { text } => {
                if let Some(Item::Assistant { footer, .. }) = out
                    .iter_mut()
                    .rev()
                    .take_while(|item| !matches!(item, Item::User { .. }))
                    .find(|item| matches!(item, Item::Assistant { .. }))
                    && footer.is_none()
                {
                    *footer = Some(text);
                }
            }
            TranscriptItem::User { text } => out.push(Item::User { text }),
            TranscriptItem::Notification { text } => out.push(Item::Notice {
                level: NoticeLevel::Info,
                text,
            }),
            TranscriptItem::Thinking { text, redacted } => {
                out.push(thinking_from_history(text, redacted))
            }
            TranscriptItem::Assistant { text } => out.push(Item::Assistant { text, footer: None }),
            TranscriptItem::Tool {
                id,
                name,
                summary,
                is_error,
                preview,
                diff,
                ..
            } => out.push(Item::Tool {
                expanded: false,
                id,
                name,
                summary,
                state: if is_error {
                    ToolState::Err
                } else {
                    ToolState::Ok
                },
                preview,
                diff,
            }),
            TranscriptItem::Subagent {
                id,
                role,
                model,
                reasoning_effort,
                items,
            } => out.push(Item::Subagent {
                id,
                role,
                model: model.map(|m| model_label(&m, reasoning_effort.as_deref())),
                items: history_items(items),
            }),
        }
    }
    out
}

/// Slash commands offered by the composer palette.
pub const COMMANDS: &[(&str, &str)] = &[
    ("/route", "choose how to work on the next message (F3)"),
    ("/resume", "browse and switch saved sessions (Ctrl+R)"),
    ("/new", "start a fresh session"),
    (
        "/fork",
        "clone conversation up to any turn into a new session",
    ),
    ("/revert", "undo turns and restore workspace files"),
    ("/unrevert", "restore the most recent /revert"),
    ("/rename", "rename current session: /rename <title>"),
    (
        "/agent",
        "switch primary agent (A/B prompts): /agent [name]",
    ),
    ("/cd", "switch workspace directory: /cd <path|none>"),
    (
        "/project",
        "manage/switch projects: /project [name|add|remove|none]",
    ),
    (
        "/orch",
        "dual-model orchestrator: /orch on|off|planner|executor|status|<goal>",
    ),
    (
        "/swarm",
        "launch swarm: /swarm <goal> or /swarm audit <goal>",
    ),
    (
        "/swarm-audit",
        "authorized security Hunt -> Refute -> Verify swarm",
    ),
    ("/plan", "read-only investigation: /plan <goal>"),
    ("/execute", "approve the plan, switch to Execute"),
    ("/model", "hot-swap model: /model <id>"),
    ("/models", "list the live model catalog"),
    ("/login", "save an encrypted key: /login <provider> <key>"),
    ("/mode", "show mode and guardrail counters"),
    (
        "/refine-prompt",
        "propose evidence-backed prompt refinements",
    ),
    ("/compact", "show reversible compaction status"),
    (
        "/free",
        "toggle shell-first free mode (tool policy decoupled from model slots)",
    ),
    (
        "/subagents",
        "list/inspect child subagent sessions of this session",
    ),
    (
        "/subagent",
        "view or continue a child: /subagent <id> [prompt]",
    ),
    (
        "/back",
        "return from a viewed subagent to the parent session",
    ),
    ("/clear", "reset the conversation"),
    ("/help", "show help"),
    ("/exit", "quit"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLevel {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolState {
    Running,
    Stopped,
    Ok,
    Err,
}

/// One entry of the transcript.
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Watchdog {
        report: myriad_core::watchdog::Report,
        expanded: bool,
    },
    Route {
        route: myriad_core::routing::RouteEvent,
        expanded: bool,
    },
    User {
        text: String,
    },
    Assistant {
        text: String,
        /// Dim metadata line under the answer: model, tokens/sec, cache hit.
        footer: Option<String>,
    },
    Thinking {
        /// Body text, already stripped of `[REDACTED]` markers; the bold
        /// title block (when present) lives in `title`, extracted once at
        /// ingest/finalize so rendering never reprocesses the text.
        text: String,
        title: Option<String>,
        /// Wall-clock start (epoch ms); 0 for replayed history of unknown age.
        started_ms: u64,
        completed_ms: Option<u64>,
    },
    Tool {
        id: String,
        name: String,
        summary: String,
        state: ToolState,
        expanded: bool,
        preview: String,
        diff: Option<String>,
    },
    /// Persisted child subagent conversation, grouped under its parent turn.
    Subagent {
        id: String,
        role: String,
        model: Option<String>,
        items: Vec<Item>,
    },
    Notice {
        level: NoticeLevel,
        text: String,
    },
}

/// Which surface owns the keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Focus {
    #[default]
    Composer,
    Rail,
}

/// Lifecycle of one swarm task as shown in the rail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkerStatus {
    #[default]
    Pending,
    Running,
    Waiting,
    Verifying,
    Merged,
    Failed,
}

impl WorkerStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Verifying => "verifying",
            Self::Merged => "merged",
            Self::Failed => "failed",
        }
    }

    fn from_task(status: TaskStatus) -> Self {
        match status {
            TaskStatus::Pending => Self::Pending,
            TaskStatus::Running => Self::Running,
            TaskStatus::Waiting => Self::Waiting,
            TaskStatus::Verifying => Self::Verifying,
            TaskStatus::Merged => Self::Merged,
            TaskStatus::Failed => Self::Failed,
        }
    }
}

/// One row of the swarm rail.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WorkerView {
    pub id: String,
    pub title: String,
    pub status: WorkerStatus,
    pub model: String,
    pub models: Vec<String>,
    pub model_index: usize,
    pub paused: bool,
    pub tokens: u64,
    pub last_message: String,
    pub worktree: Option<String>,
}

impl WorkerView {
    pub fn new(id: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            ..Self::default()
        }
    }

    pub fn from_task(task: &Task) -> Self {
        Self {
            id: task.id.clone(),
            title: task.title.clone(),
            status: WorkerStatus::from_task(task.status),
            worktree: task.worktree.clone(),
            ..Self::default()
        }
    }

    pub fn with_models(mut self, models: Vec<String>) -> Self {
        self.models = models;
        self
    }
}

/// Normalised key events (crossterm is mapped to this in the runner).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiKey {
    Char(char),
    Enter,
    ShiftEnter,
    Backspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    Tab,
    BackTab,
    Esc,
    PageUp,
    PageDown,
    ScrollUp,
    ScrollDown,
    CtrlB,
    CtrlC,
    CtrlD,
    CtrlEnd,
    CtrlF,
    CtrlM,
    CtrlN,
    CtrlO,
    CtrlR,
    CtrlU,
    CtrlW,
    F1,
    F2,
    F3,
    F4,
}

/// Side effects requested by the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Send a line to the session driver (chat turn or slash command).
    Submit(String),
    /// Interrupt an in-flight turn.
    Cancel,
    /// Toggle orchestrator mode (`plan` <-> `execute`).
    ToggleMode,
    /// Cycle primary agent prompt (`build` <-> custom `.md` agents).
    CycleAgent,
    /// Hot-swap the active model from the picker.
    SelectModel {
        model: String,
        effort: Option<String>,
    },
    /// Set Planner or Executor model; effort travels separately, never as a
    /// `model:effort` string.
    SelectOrchModel {
        role: String,
        model: String,
        effort: Option<String>,
    },
    /// Save an encrypted provider key without echoing it to the transcript.
    Login {
        provider: String,
        key: String,
    },
    /// Fetch the live model catalog silently for the picker.
    RequestModels,
    /// Fetch saved workspace sessions for the session picker.
    RequestSessions,
    /// Resume a saved session by id.
    ResumeSession(String),
    /// Start a fresh session.
    NewSession,
    /// Delete a saved session by id.
    DeleteSession(String),
    /// Fetch user turns along the active branch for `/fork` or `/revert`.
    RequestTurns(TurnPickerMode),
    /// Clone conversation up to `node_id` (or current cursor when `None`) into a new session.
    ForkClone(Option<String>),
    RetryInFork(String),
    /// Rewind conversation & restore workspace files to before `node_id`.
    RevertTo(String),
    /// Undo the most recent `/revert`.
    Unrevert,
    /// Add a task to the swarm graph.
    SwarmTask(String),
    Steer {
        worker: String,
        instruction: String,
    },
    Pause {
        worker: String,
    },
    Resume {
        worker: String,
    },
    SwitchModel {
        worker: String,
        model: String,
    },
    Verify {
        worker: String,
    },
    Kill {
        worker: String,
    },
    Quit,
}

/// Events pushed into the UI by the session driver.
#[derive(Debug, Clone, PartialEq)]
pub enum UiEvent {
    Turn(TurnEvent),
    BackgroundTurn {
        parent: String,
        event: TurnEvent,
    },
    Notice {
        level: NoticeLevel,
        text: String,
    },
    Status {
        mode: Option<String>,
        model: Option<String>,
        effort: Option<Option<String>>,
        provider: Option<String>,
        busy: Option<bool>,
    },
    Tokens {
        used: u64,
        budget: Option<u64>,
    },
    Catalog {
        models: Vec<ModelInfo>,
    },
    ContextLimits {
        limits: HashMap<String, u64>,
    },
    ContextUsed(u64),
    OrchSummary(Option<String>),
    OrchSlots {
        planner: String,
        planner_effort: Option<String>,
        executor: String,
        executor_effort: Option<String>,
    },
    SwarmSnapshot(SwarmSnapshot),
    Agent {
        name: String,
        agents: Vec<String>,
    },
    Workspace {
        path: String,
        bound: bool,
        projects: Vec<myriad_core::ProjectEntry>,
    },
    Sessions(Vec<SessionSummary>),
    SessionLoaded {
        id: String,
        title: String,
        items: Vec<TranscriptItem>,
        /// `Some(parent_id)` when `id` is a subagent session being *viewed*
        /// with follow-ups routed via `/subagent`. The driver's active
        /// session remains the parent. `None` for a real session load.
        parent_id: Option<String>,
    },
    Turns {
        mode: Option<TurnPickerMode>,
        turns: Vec<TurnView>,
    },
    PrefillInput(String),
}

/// Multi-line text editor with a char-indexed cursor.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Input {
    pub text: String,
    pub cursor: usize,
}

impl Input {
    fn byte_index(&self) -> usize {
        self.text
            .char_indices()
            .nth(self.cursor)
            .map(|(index, _)| index)
            .unwrap_or(self.text.len())
    }

    pub fn insert(&mut self, text: &str) {
        let index = self.byte_index();
        self.text.insert_str(index, text);
        self.cursor += text.chars().count();
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let index = self.byte_index();
        let previous = self.text[..index].chars().next_back().unwrap_or(' ');
        self.text.remove(index - previous.len_utf8());
        self.cursor -= 1;
    }

    pub fn delete(&mut self) {
        let index = self.byte_index();
        if index >= self.text.len() {
            return;
        }
        self.text.remove(index);
    }

    pub fn delete_word(&mut self) {
        while self.cursor > 0 && self.text[..self.byte_index()].ends_with(' ') {
            self.backspace();
        }
        while self.cursor > 0 && !self.text[..self.byte_index()].ends_with(' ') {
            self.backspace();
        }
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }

    pub fn move_left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn move_right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.text.chars().count());
    }

    pub fn move_home(&mut self) {
        self.cursor = self.text[..self.byte_index()]
            .rfind('\n')
            .map_or(0, |i| self.text[..i].chars().count() + 1);
    }

    pub fn move_end(&mut self) {
        let start = self.byte_index();
        self.cursor = self.text[start..]
            .find('\n')
            .map_or(self.text.chars().count(), |rel| {
                self.cursor + self.text[start..start + rel].chars().count()
            });
    }

    pub fn take(&mut self) -> String {
        self.cursor = 0;
        std::mem::take(&mut self.text)
    }

    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty()
    }

    pub fn line_count(&self) -> usize {
        self.text.lines().count().max(1)
    }
}

/// Slash-command completion popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Palette {
    pub query: String,
    pub selected: usize,
}

/// `@file` workspace path completion popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePicker {
    pub query: String,
    pub selected: usize,
    pub start_char: usize,
}

/// Built-in provider presets offered in the encrypted Vault login modal.
pub const LOGIN_PROVIDERS: &[&str] = &["opencode-go", "deepseek", "anthropic"];

/// Sentinel meaning "send no effort suffix" in the interactive model picker.
pub const DEFAULT_EFFORT: &str = "default";

/// Subcommands offered after typing `/orch `.
pub const ORCH_SUBCOMMANDS: &[(&str, &str, bool)] = &[
    (
        "on",
        "enable dual-model orchestrator (Plan ↔ Execute)",
        true,
    ),
    ("off", "disable orchestrator (single-model mode)", true),
    ("status", "show Planner / Executor slots & guardrails", true),
    (
        "planner",
        "pick or set Planner model (Enter opens picker)",
        true,
    ),
    (
        "executor",
        "pick or set Executor model (Enter opens picker)",
        true,
    ),
    (
        "models",
        "set both: /orch models <planner> <executor>",
        false,
    ),
    ("plan", "enable & enter Plan mode", true),
    ("exec", "approve plan & enter Execute mode", true),
];

/// Which role the interactive model picker applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PickerTarget {
    #[default]
    Active,
    Planner,
    Executor,
}

impl PickerTarget {
    pub fn next(self) -> Self {
        match self {
            Self::Active => Self::Planner,
            Self::Planner => Self::Executor,
            Self::Executor => Self::Active,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Active => "Active",
            Self::Planner => "Planner",
            Self::Executor => "Executor",
        }
    }
}

/// One completion item in the contextual slash-command palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteItem {
    pub label: String,
    pub insert: String,
    pub description: String,
    pub submit_on_enter: bool,
}

/// Scrollable UI regions used to route mouse-wheel events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollZone {
    Transcript,
    RailBoard,
    RailStream,
}

/// Interactive click targets recorded during TUI rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HitAction {
    JumpLatest,
    OpenLogin,
    IncludeFile,
    StartPlan,
    ToggleTool(usize),
    ToggleWatchdog(usize),
    ToggleRoute(usize),
    PickRoute,
    ChooseRoute(usize),
    ToggleMode,
    CycleAgent,
    OpenModelPicker(PickerTarget),
    OpenSessionPicker,
    ToggleHelp,
    ToggleRail,
    SelectPaletteItem(usize),
    SelectFileItem(usize),
    SelectModelItem(usize),
    SelectSessionItem(usize),
    NewSessionAction,
    DeleteSelectedSession,
    SelectTurnItem(usize),
    ForkCurrentLeaf,
    OpenMessageActions(usize),
    SelectMessageAction(usize),
    SetPickerTarget(PickerTarget),
    CyclePickerTarget,
    CycleEffort,
    SelectLoginProvider(usize),
    CycleLoginProvider,
    ConfirmModal,
    ConfirmPalette,
    SelectWorker(usize),
    CloseInspector,
    RailPauseToggle,
    RailCycleModel,
    RailVerify,
    RailKill,
    CloseOverlay,
    FocusComposer,
    Noop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnPickerMode {
    Fork,
    Revert,
}

/// Centered interactive modal overlays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Modal {
    RoutePicker {
        selected: usize,
    },
    ModelPicker {
        query: String,
        selected: usize,
        target: PickerTarget,
        effort_index: usize,
    },
    Login {
        provider_index: usize,
        key: String,
    },
    SessionPicker {
        query: String,
        selected: usize,
    },
    TurnPicker {
        mode: TurnPickerMode,
        query: String,
        selected: usize,
    },
    MessageActions {
        turn_index: usize,
        selected: usize,
    },
}

/// Swarm sidebar: worker rows, board ticker and the single-worker inspector.
#[derive(Debug, Default)]
pub struct Rail {
    pub visible: bool,
    pub workers: Vec<WorkerView>,
    pub models: Vec<String>,
    pub selected: usize,
    pub inspector: bool,
    pub board: Vec<BoardEvent>,
    pub board_cursor: u64,
    pub board_scroll: usize,
    pub log: Vec<String>,
    /// Seq cursor (daemon-side) for the selected worker's log.
    pub log_cursor: u64,
    pub log_scroll: usize,
    pub diff: String,
    pub worker_logs: HashMap<String, Vec<String>>,
    /// Per-worker seq cursors so switching the inspector preserves each
    /// worker's stream position.
    pub log_cursors: HashMap<String, u64>,
    pub worker_diffs: HashMap<String, String>,
}

impl Rail {
    pub fn selected_worker(&self) -> Option<&WorkerView> {
        self.workers.get(self.selected)
    }

    pub fn selected_worker_mut(&mut self) -> Option<&mut WorkerView> {
        self.workers.get_mut(self.selected)
    }

    /// Task id the composer currently targets (inspector open), if any.
    pub fn steer_target(&self) -> Option<String> {
        self.inspector
            .then(|| self.selected_worker().map(|worker| worker.id.clone()))
            .flatten()
    }

    pub fn upsert(&mut self, worker: WorkerView) {
        match self
            .workers
            .iter()
            .position(|existing| existing.id == worker.id)
        {
            Some(index) => {
                let existing = &mut self.workers[index];
                existing.status = worker.status;
                existing.title = worker.title;
                if worker.worktree.is_some() {
                    existing.worktree = worker.worktree;
                }
            }
            None => self.workers.push(worker.with_models(self.models.clone())),
        }
    }

    pub fn select_next(&mut self) {
        if self.selected + 1 < self.workers.len() {
            self.selected += 1;
            self.reset_inspector();
        }
    }

    pub fn select_prev(&mut self) {
        if self.selected > 0 {
            self.selected -= 1;
            self.reset_inspector();
        }
    }

    /// Open the session/diff inspector for worker `index`.
    pub fn open_inspector(&mut self, index: usize) {
        if index >= self.workers.len() {
            return;
        }
        self.selected = index;
        self.inspector = true;
        self.log_scroll = 0;
        let id = self.workers[index].id.clone();
        self.log = self.worker_logs.get(&id).cloned().unwrap_or_default();
        self.log_cursor = self.log_cursors.get(&id).copied().unwrap_or(0);
        self.diff = self.worker_diffs.get(&id).cloned().unwrap_or_default();
    }

    /// Close the inspector and return to the worker list + board view.
    pub fn close_inspector(&mut self) {
        self.inspector = false;
        self.log_scroll = 0;
    }

    pub fn scroll_board(&mut self, delta: isize) {
        let max_scroll = self.board.len().saturating_sub(1);
        let next = (self.board_scroll as isize + delta).clamp(0, max_scroll as isize);
        self.board_scroll = next as usize;
    }

    pub fn scroll_log(&mut self, delta: isize) {
        let max_scroll = self.log.len().saturating_sub(1);
        let next = (self.log_scroll as isize + delta).clamp(0, max_scroll as isize);
        self.log_scroll = next as usize;
    }

    fn reset_inspector(&mut self) {
        self.inspector = false;
        self.log.clear();
        self.log_cursor = 0;
        self.log_scroll = 0;
        self.diff.clear();
    }

    /// Merge a live in-process [`SwarmSnapshot`] into the rail.
    pub fn ingest_snapshot(&mut self, snap: SwarmSnapshot) {
        if self.workers.is_empty() && !snap.workers.is_empty() {
            self.visible = true;
        }
        for w in snap.workers {
            let id = w.id.clone();
            self.worker_logs.insert(id.clone(), w.log.clone());
            self.worker_diffs.insert(id.clone(), w.diff.clone());

            match self.workers.iter().position(|e| e.id == id) {
                Some(idx) => {
                    let existing = &mut self.workers[idx];
                    existing.status = WorkerStatus::from_task(w.status);
                    if !w.title.is_empty() {
                        existing.title = w.title;
                    }
                    if !w.model.is_empty() {
                        existing.model = w.model;
                    }
                    existing.paused = w.paused;
                    if w.worktree.is_some() {
                        existing.worktree = w.worktree;
                    }
                }
                None => {
                    let mut view =
                        WorkerView::new(id.clone(), w.title).with_models(self.models.clone());
                    view.status = WorkerStatus::from_task(w.status);
                    view.model = w.model;
                    view.paused = w.paused;
                    view.worktree = w.worktree;
                    self.workers.push(view);
                }
            }

            self.log_cursors.insert(id.clone(), w.log_cursor);
            if self.inspector && self.selected_worker().is_some_and(|sel| sel.id == id) {
                self.log = w.log;
                self.log_cursor = w.log_cursor;
                self.diff = w.diff;
            }
        }

        if !snap.board.is_empty() {
            self.board = snap.board;
            if self.board.len() > MAX_BOARD {
                let excess = self.board.len() - MAX_BOARD;
                self.board.drain(..excess);
            }
            self.board_cursor = self
                .board
                .last()
                .map(|e| e.seq)
                .unwrap_or(self.board_cursor);
        }
    }

    /// Merge an incremental worker log snapshot. `cursor` is the daemon's
    /// seq cursor after these lines — the next poll's `since`.
    pub fn ingest_log(&mut self, lines: Vec<String>, cursor: u64, model: &str, paused: bool) {
        self.log_cursor = cursor;
        if let Some(id) = self.selected_worker().map(|w| w.id.clone()) {
            self.log_cursors.insert(id, cursor);
        }
        self.log.extend(lines);
        if self.log.len() > MAX_LOG {
            let excess = self.log.len() - MAX_LOG;
            self.log.drain(..excess);
        }
        let log_copy = self.log.clone();
        if let Some(worker) = self.selected_worker_mut() {
            worker.paused = paused;
            if !model.is_empty() {
                worker.model = model.to_string();
            }
            let id = worker.id.clone();
            self.worker_logs.insert(id, log_copy);
        }
    }

    /// Merge one daemon board event into the ticker and the matching row.
    pub fn ingest_board_event(&mut self, event: &BoardEvent) {
        self.board_cursor = self.board_cursor.max(event.seq);
        self.board.push(event.clone());
        if self.board.len() > MAX_BOARD {
            let excess = self.board.len() - MAX_BOARD;
            self.board.drain(..excess);
        }
        let Some(task_id) = &event.task_id else {
            return;
        };
        if !self.workers.iter().any(|worker| worker.id == *task_id) {
            self.workers
                .push(WorkerView::new(task_id.clone(), "").with_models(self.models.clone()));
        }
        let Some(worker) = self.workers.iter_mut().find(|worker| worker.id == *task_id) else {
            return;
        };
        worker.last_message = event.message.clone();
        if worker.title.is_empty() && event.kind == "task.added" {
            worker.title = event.message.clone();
        }
        match event.kind.as_str() {
            "worker.spawned" => worker.status = WorkerStatus::Running,
            "worker.killed" | "verify.failed" => {
                worker.status = WorkerStatus::Failed;
                worker.paused = false;
            }
            "verify.merged" => {
                worker.status = WorkerStatus::Merged;
                worker.paused = false;
            }
            _ => {}
        }
    }
}

/// Per-stream counters. The kernel reports cumulative snapshots, including a
/// final snapshot which can repeat the last tool round on interruption.
#[derive(Debug, Default)]
struct TurnProgress {
    usage: Usage,
    elapsed_ms: u64,
    pending: usize,
    // One entry per assistant block produced by this turn, never history.
    metrics: Vec<Option<String>>,
}

impl TurnProgress {
    fn measure(&mut self, usage: Usage, elapsed_ms: u64) -> Usage {
        let delta = Usage {
            input_tokens: usage.input_tokens.saturating_sub(self.usage.input_tokens),
            output_tokens: usage.output_tokens.saturating_sub(self.usage.output_tokens),
            cache_read_tokens: usage
                .cache_read_tokens
                .saturating_sub(self.usage.cache_read_tokens),
            cache_write_tokens: usage
                .cache_write_tokens
                .saturating_sub(self.usage.cache_write_tokens),
            reasoning_tokens: usage
                .reasoning_tokens
                .saturating_sub(self.usage.reasoning_tokens),
        };
        let ms = elapsed_ms.saturating_sub(self.elapsed_ms);
        self.usage = usage;
        self.elapsed_ms = elapsed_ms;
        let mut parts = Vec::new();
        if ms > 0 && delta.output_tokens > 0 {
            parts.push(format!(
                "{:.1} tok/s",
                delta.output_tokens as f64 * 1000.0 / ms as f64
            ));
        }
        if let Some(rate) = delta.cache_hit_rate() {
            parts.push(format!("cache {:.0}%", rate * 100.0));
        }
        if delta.reasoning_tokens > 0 {
            parts.push(format!("{} think", delta.reasoning_tokens));
        }
        let metrics = (!parts.is_empty()).then(|| parts.join(" · "));
        self.metrics
            .extend(std::iter::repeat_n(metrics, self.pending));
        self.pending = 0;
        delta
    }

    fn label(&self, items: &mut [Item], model: Option<&str>, count: usize) {
        let answers = items.iter_mut().rev().filter_map(|item| match item {
            Item::Assistant { footer, .. } => Some(footer),
            _ => None,
        });
        for (slot, metrics) in answers.zip(self.metrics.iter().rev()).take(count) {
            *slot = match (model, metrics) {
                (Some(m), Some(stats)) => Some(format!("{m} · {stats}")),
                (Some(m), None) => Some(m.to_owned()),
                (None, stats) => stats.clone(),
            };
        }
    }
}

#[derive(Debug, Default)]
struct ChildProgress {
    turn: TurnProgress,
    context_used: u64,
    model: Option<String>,
    effort: Option<String>,
}

/// TUI application state.
#[derive(Debug, Default)]
pub struct App {
    pub workspace: String,
    pub workspace_dir: Option<std::path::PathBuf>,
    pub projects: Vec<myriad_core::ProjectEntry>,
    pub session_id: String,
    pub session_title: String,
    /// `(viewed subagent id, parent session id)` while the transcript shows a
    /// child conversation; `session_id` remains the parent throughout.
    pub viewing_subagent: Option<(String, String)>,
    pub sessions: Vec<SessionSummary>,
    pub turns: Vec<TurnView>,
    pub provider: String,
    pub model: String,
    pub effort: Option<String>,
    pub adaptive: bool,
    pub next_route: Option<usize>,
    pub route: Option<myriad_core::routing::RouteEvent>,
    pub mode: String,
    pub agent_name: String,
    pub agents: Vec<String>,
    pub orch_summary: Option<String>,
    pub orch_planner: String,
    pub orch_planner_effort: Option<String>,
    pub orch_executor: String,
    pub orch_executor_effort: Option<String>,
    pub toast: Option<(NoticeLevel, String, usize)>,
    pub busy: bool,
    pub tokens_used: u64,
    turn: TurnProgress,
    children: HashMap<String, ChildProgress>,
    pub(crate) cancel_deadline: Option<std::time::Instant>,
    pub token_budget: Option<u64>,
    pub context_used: u64,
    pub context_limit: Option<u64>,
    pub model_context_limits: HashMap<String, u64>,
    pub model_efforts: HashMap<String, Vec<String>>,
    pub items: Vec<Item>,
    /// Child subagent ids already announced in the transcript.
    pub subagents_seen: HashSet<String>,
    pub scroll: usize,
    pub verbose: bool,
    pub input: Input,
    pub history: Vec<String>,
    pub history_index: Option<usize>,
    pub draft: String,
    session_drafts: HashMap<String, (Input, Option<usize>)>,
    pub palette: Option<Palette>,
    pub palette_dismissed: bool,
    pub file_picker: Option<FilePicker>,
    pub workspace_files: Vec<String>,
    pub modal: Option<Modal>,
    pub rail: Rail,
    pub focus: Focus,
    pub help: bool,
    pub should_quit: bool,
    pub tick: usize,
    pub busy_ticks: usize,
    pub ctrl_c_ticks: usize,
}

impl App {
    pub fn new(workspace: impl Into<String>, model: impl Into<String>) -> Self {
        let workspace = workspace.into();
        let workspace_dir = {
            let p = std::path::PathBuf::from(&workspace);
            p.is_dir().then_some(p)
        };
        let model = model.into();
        let context_limit = default_context_limit(&model);
        Self {
            workspace,
            workspace_dir,
            model,
            adaptive: true,
            next_route: None,
            route: None,
            mode: "execute".into(),
            agent_name: "build".into(),
            context_limit,
            ..Self::default()
        }
    }

    pub(crate) fn has_draft(&self, id: &str) -> bool {
        self.session_drafts.contains_key(id)
    }

    fn switch_draft(&mut self, id: &str) {
        let current = self
            .viewing_subagent
            .as_ref()
            .map_or(self.session_id.as_str(), |(child, _)| child.as_str());
        if current.is_empty() || current == id {
            return;
        }
        if !self.input.text.is_empty() || self.next_route.is_some() {
            self.session_drafts.insert(
                current.to_owned(),
                (std::mem::take(&mut self.input), self.next_route.take()),
            );
        }
        (self.input, self.next_route) = self.session_drafts.remove(id).unwrap_or_default();
        if self.mode == "free" || (self.mode == "plan" && self.orch_summary.is_none()) {
            self.next_route = None;
        }
        self.history_index = None;
        self.draft.clear();
        self.palette = None;
        self.palette_dismissed = false;
        self.file_picker = None;
    }

    fn resolve_context_limit(&self, model: &str) -> Option<u64> {
        self.model_context_limits
            .get(model)
            .copied()
            .or_else(|| default_context_limit(model))
    }

    pub(crate) fn child_model_label(&self, id: &str) -> Option<String> {
        let child = self.children.get(id)?;
        Some(model_label(
            child.model.as_deref()?,
            child.effort.as_deref(),
        ))
    }

    pub(crate) fn visible_context(&self) -> (u64, Option<u64>) {
        if let Some((id, _)) = &self.viewing_subagent {
            let Some(child) = self.children.get(id) else {
                return (0, None);
            };
            return (
                child.context_used,
                child
                    .model
                    .as_deref()
                    .and_then(|m| self.resolve_context_limit(m)),
            );
        }
        (self.context_used, self.context_limit)
    }

    pub(crate) fn cancel_pending(&self) -> bool {
        self.cancel_deadline
            .is_some_and(|end| std::time::Instant::now() < end)
    }

    /// Fraction of the token budget consumed, clamped to `[0, 1]`.
    pub fn budget_ratio(&self) -> f64 {
        match self.token_budget {
            Some(budget) if budget > 0 => (self.tokens_used as f64 / budget as f64).clamp(0.0, 1.0),
            _ => 0.0,
        }
    }

    pub fn push_item(&mut self, item: Item) {
        Self::finalize_thinking(&mut self.items);
        Self::push_scoped(&mut self.items, item);
    }

    pub fn push_notice(&mut self, level: NoticeLevel, text: impl Into<String>) {
        self.push_item(Item::Notice {
            level,
            text: text.into(),
        });
    }

    /// Show a transient footer toast (~3s).
    pub fn set_toast(&mut self, level: NoticeLevel, text: impl Into<String>) {
        self.toast = Some((level, text.into(), 50));
    }

    /// Merge one driver event.
    pub fn ingest(&mut self, event: UiEvent) {
        match event {
            UiEvent::Turn(turn) => self.ingest_turn(turn),
            UiEvent::BackgroundTurn { parent, event } => {
                if self.session_id == parent {
                    self.ingest_turn(event);
                }
            }
            UiEvent::Notice { level, text } => self.push_notice(level, text),
            UiEvent::Status {
                mode,
                model,
                effort,
                provider,
                busy,
            } => {
                if let Some(mode) = mode
                    && mode != self.mode
                {
                    self.mode = mode.clone();
                    if mode == "free"
                        || (mode == "plan"
                            && !busy.unwrap_or(self.busy)
                            && self.orch_summary.is_none())
                    {
                        self.next_route = None;
                    }
                    let label = if mode == "free" {
                        "Free mode"
                    } else if mode == "plan" {
                        "Permission \u{2192} PLAN (read-only)"
                    } else {
                        "Permission \u{2192} EXECUTE (full write)"
                    };
                    self.set_toast(
                        if mode == "plan" {
                            NoticeLevel::Warn
                        } else {
                            NoticeLevel::Info
                        },
                        label,
                    );
                    self.push_notice(NoticeLevel::Info, format!("mode \u{2192} {mode}"));
                }
                if let Some(model) = model {
                    self.model = model;
                    self.context_limit = self.resolve_context_limit(&self.model);
                }
                if let Some(effort) = effort {
                    self.effort = effort;
                }
                if let Some(provider) = provider {
                    self.provider = provider;
                }
                if let Some(busy) = busy {
                    if !busy {
                        self.cancel_deadline = None;
                    }
                    self.busy = busy;
                }
            }
            UiEvent::Tokens { used, budget } => {
                self.tokens_used = used;
                if budget.is_some() {
                    self.token_budget = budget;
                }
            }
            UiEvent::Catalog { models } => self.set_model_catalog(models),
            UiEvent::ContextLimits { limits } => {
                self.model_context_limits = limits;
                self.context_limit = self.resolve_context_limit(&self.model);
            }
            UiEvent::ContextUsed(used) => {
                if let Some((id, _)) = &self.viewing_subagent {
                    self.children.entry(id.clone()).or_default().context_used = used;
                } else {
                    self.context_used = used;
                }
            }
            UiEvent::OrchSummary(summary) => self.orch_summary = summary,
            UiEvent::OrchSlots {
                planner,
                planner_effort,
                executor,
                executor_effort,
            } => {
                self.orch_planner = planner;
                self.orch_planner_effort = planner_effort;
                self.orch_executor = executor;
                self.orch_executor_effort = executor_effort;
            }
            UiEvent::SwarmSnapshot(snap) => self.rail.ingest_snapshot(snap),
            UiEvent::Agent { name, agents } => {
                if name != self.agent_name {
                    self.set_toast(NoticeLevel::Info, format!("Agent \u{2192} {name}"));
                }
                self.agent_name = name;
                self.agents = agents;
            }
            UiEvent::Workspace {
                path,
                bound,
                projects,
            } => {
                self.workspace = if bound {
                    path.clone()
                } else {
                    "standalone (no workspace)".into()
                };
                self.workspace_dir = bound.then(|| std::path::PathBuf::from(path));
                self.projects = projects;
                self.workspace_files.clear();
            }
            UiEvent::Sessions(list) => {
                self.sessions = list;
                if let Some(Modal::SessionPicker { query, selected }) = &mut self.modal {
                    let q = query.to_lowercase();
                    let count = self
                        .sessions
                        .iter()
                        .filter(|s| {
                            q.is_empty()
                                || s.title.to_lowercase().contains(&q)
                                || s.id.to_lowercase().contains(&q)
                                || s.preview.to_lowercase().contains(&q)
                        })
                        .count();
                    if count == 0 {
                        *selected = 0;
                    } else {
                        *selected = (*selected).min(count - 1);
                    }
                }
            }
            UiEvent::SessionLoaded {
                id,
                title,
                items,
                parent_id,
            } => {
                self.switch_draft(&id);
                self.turns.clear();
                self.route = None;
                self.cancel_deadline = None;
                self.turn = TurnProgress::default();
                match parent_id {
                    Some(parent) => {
                        self.children.entry(id.clone()).or_default().turn = TurnProgress::default();
                        self.viewing_subagent = Some((id, parent.clone()));
                        self.session_id = parent;
                    }
                    None => {
                        if self.viewing_subagent.is_none() || self.session_id != id {
                            self.context_used = 0;
                            self.children.clear();
                        }
                        self.viewing_subagent = None;
                        self.session_id = id;
                        self.session_title = title.clone();
                    }
                }
                self.items.clear();
                self.subagents_seen.clear();
                self.scroll = 0;
                self.rail.workers.clear();
                self.rail.board.clear();
                self.rail.board_cursor = 0;
                self.rail.board_scroll = 0;
                self.rail.worker_logs.clear();
                self.rail.worker_diffs.clear();
                self.rail.inspector = false;
                for item in history_items(items) {
                    self.push_item(item);
                }
                let label = if title.is_empty() {
                    self.session_id.as_str()
                } else {
                    title.as_str()
                };
                self.set_toast(NoticeLevel::Info, format!("Session: {label}"));
            }
            UiEvent::Turns { mode: _, turns } => {
                self.turns = turns;
                if let Some(Modal::TurnPicker {
                    query, selected, ..
                }) = &mut self.modal
                {
                    let q = query.to_lowercase();
                    let count = self
                        .turns
                        .iter()
                        .filter(|t| {
                            q.is_empty()
                                || t.prompt.to_lowercase().contains(&q)
                                || t.node_id.to_lowercase().contains(&q)
                        })
                        .count();
                    if count == 0 {
                        *selected = 0;
                    } else {
                        *selected = (*selected).min(count - 1);
                    }
                }
            }
            UiEvent::PrefillInput(text) => {
                if !self.input.text.is_empty() {
                    return;
                }
                self.input.text = text;
                self.input.cursor = self.input.text.chars().count();
                self.focus = Focus::Composer;
                self.palette = None;
                self.file_picker = None;
            }
        }
    }

    /// Close out the trailing thinking item in `items`: stamp completion and
    /// run the one-time title/`[REDACTED]` processing over its full text.
    fn finalize_thinking(items: &mut [Item]) {
        if let Some(Item::Thinking {
            text,
            title,
            started_ms,
            completed_ms,
        }) = items.last_mut()
            && *started_ms > 0
            && completed_ms.is_none()
        {
            *completed_ms = Some(now_ms());
            let (extracted, body) = process_thinking_text(text);
            *title = extracted;
            *text = body;
        }
    }

    fn push_scoped(items: &mut Vec<Item>, item: Item) {
        items.push(item);
        if items.len() > MAX_ITEMS {
            let excess = items.len() - MAX_ITEMS;
            items.drain(..excess);
        }
    }

    fn ingest_turn(&mut self, turn: TurnEvent) {
        let mut items = std::mem::take(&mut self.items);
        if let Some((viewed, _)) = &self.viewing_subagent {
            match turn {
                TurnEvent::Subagent { id, event, .. } if id == *viewed => {
                    self.ingest_turn_into(*event, &mut items, Some(&id));
                }
                TurnEvent::Done { .. } | TurnEvent::Error { .. } => self.finish_turn(),
                // Parent and sibling text belongs to the parent transcript,
                // which the driver reloads on /back.
                _ => {}
            }
        } else {
            self.ingest_turn_into(turn, &mut items, None);
        }
        self.items = items;
    }

    fn finish_turn(&mut self) {
        self.busy = false;
        self.busy_ticks = 0;
        self.cancel_deadline = None;
        self.turn = TurnProgress::default();
    }

    fn progress(&mut self, scope: Option<&str>) -> &mut TurnProgress {
        match scope {
            Some(id) => &mut self.children.entry(id.to_owned()).or_default().turn,
            None => &mut self.turn,
        }
    }

    fn ingest_turn_into(&mut self, turn: TurnEvent, items: &mut Vec<Item>, scope: Option<&str>) {
        if !matches!(
            turn,
            TurnEvent::Thinking { .. } | TurnEvent::ThinkingRedacted | TurnEvent::Subagent { .. }
        ) {
            Self::finalize_thinking(items);
        }
        // A broken stream may never deliver ToolFinished. Preserve partial output
        // and stop animating only the current turn in this conversation.
        if matches!(&turn, TurnEvent::Error { .. })
            || matches!(&turn,TurnEvent::Done{stop_reason,..} if stop_reason=="interrupted")
        {
            for item in items
                .iter_mut()
                .rev()
                .take_while(|i| !matches!(i, Item::User { .. }))
            {
                if let Item::Tool {
                    state: state @ ToolState::Running,
                    ..
                } = item
                {
                    *state = ToolState::Stopped;
                }
            }
        }
        match turn {
            TurnEvent::Thinking { text } => {
                // Strip per chunk here; finalize re-strips the joined text so
                // markers split across deltas are caught too.
                let text = text.replace("[REDACTED]", "");
                match items.last_mut() {
                    Some(Item::Thinking {
                        text: existing,
                        started_ms,
                        completed_ms: None,
                        ..
                    }) if *started_ms != 0 => existing.push_str(&text),
                    _ => Self::push_scoped(
                        items,
                        Item::Thinking {
                            text,
                            title: None,
                            started_ms: now_ms(),
                            completed_ms: None,
                        },
                    ),
                }
            }
            TurnEvent::ThinkingRedacted => {
                if !matches!(
                    items.last(),
                    Some(Item::Thinking {
                        title: Some(t),
                        ..
                    }) if t == "summary omitted by provider"
                ) {
                    Self::push_scoped(
                        items,
                        Item::Thinking {
                            text: String::new(),
                            title: Some("summary omitted by provider".into()),
                            started_ms: 0,
                            completed_ms: Some(now_ms()),
                        },
                    );
                }
            }
            TurnEvent::Text { text } => {
                let progress = self.progress(scope);
                if progress.pending > 0
                    && let Some(Item::Assistant { text: existing, .. }) = items.last_mut()
                {
                    existing.push_str(&text);
                } else if !text.is_empty() {
                    progress.pending += 1;
                    Self::push_scoped(items, Item::Assistant { text, footer: None });
                }
            }
            TurnEvent::ToolStarted {
                id, name, summary, ..
            } => {
                Self::push_scoped(
                    items,
                    Item::Tool {
                        expanded: false,
                        id,
                        name,
                        summary,
                        state: ToolState::Running,
                        preview: String::new(),
                        diff: None,
                    },
                );
            }
            TurnEvent::ToolOutput { id, chunk } => {
                if let Some(Item::Tool { preview, .. }) = items.iter_mut().rev().find(|item| {
                    matches!(item, Item::Tool { id: item_id, state: ToolState::Running, .. } if *item_id == id)
                }) {
                    preview.push_str(&chunk);
                    // Keep rolling tail bounded to ~8 lines / 600 chars.
                    const MAX_LIVE_CHARS: usize = 600;
                    const MAX_LIVE_LINES: usize = 8;
                    if preview.chars().count() > MAX_LIVE_CHARS {
                        let skip = preview.chars().count() - MAX_LIVE_CHARS;
                        *preview = preview.chars().skip(skip).collect();
                    }
                    let lines: Vec<&str> = preview.lines().collect();
                    if lines.len() > MAX_LIVE_LINES {
                        *preview = lines[lines.len() - MAX_LIVE_LINES..].join("\n");
                    }
                }
            }
            TurnEvent::ToolFinished {
                id,
                name,
                summary,
                is_error,
                preview,
                diff,
                ..
            } => {
                let state = if is_error {
                    ToolState::Err
                } else {
                    ToolState::Ok
                };
                // Scoped to the current group only: a parent tool with the
                // same id must never absorb a subagent's finish (or vice versa).
                let index = items.iter().rposition(
                    |item| matches!(item, Item::Tool { id: item_id, state: ToolState::Running, .. } if *item_id == id),
                );
                match index.and_then(|index| items.get_mut(index)) {
                    Some(Item::Tool {
                        state: item_state,
                        preview: item_preview,
                        diff: item_diff,
                        summary: item_summary,
                        ..
                    }) => {
                        *item_state = state;
                        *item_preview = preview;
                        *item_diff = diff;
                        *item_summary = summary;
                    }
                    _ => Self::push_scoped(
                        items,
                        Item::Tool {
                            expanded: false,
                            id,
                            name,
                            summary,
                            state,
                            preview,
                            diff,
                        },
                    ),
                }
            }
            TurnEvent::Subagent { id, role, event } => {
                self.subagents_seen.insert(id.clone());
                // Live events land in a nested group (same shape the history
                // path builds), never flattened into the parent items.
                let group_idx = match items
                    .iter()
                    .rposition(|item| matches!(item, Item::Subagent { id: gid, .. } if *gid == id))
                {
                    Some(idx) => idx,
                    None => {
                        Self::push_scoped(
                            items,
                            Item::Subagent {
                                id: id.clone(),
                                role,
                                model: None,
                                items: Vec::new(),
                            },
                        );
                        items.len() - 1
                    }
                };
                if let Item::Subagent {
                    items: child,
                    model,
                    ..
                } = &mut items[group_idx]
                {
                    if let TurnEvent::Done {
                        model: Some(m),
                        reasoning_effort,
                        ..
                    } = &*event
                    {
                        *model = Some(model_label(m, reasoning_effort.as_deref()));
                    }
                    self.ingest_turn_into(*event, child, Some(&id));
                }
            }
            TurnEvent::Watchdog { report } => {
                use myriad_core::watchdog::Stage;
                let level = if matches!(report.stage, Stage::Paused | Stage::Recovering) {
                    NoticeLevel::Warn
                } else {
                    NoticeLevel::Info
                };
                if report.details.is_empty() {
                    Self::push_scoped(
                        items,
                        Item::Notice {
                            level,
                            text: report.message,
                        },
                    );
                } else {
                    Self::push_scoped(
                        items,
                        Item::Watchdog {
                            report,
                            expanded: false,
                        },
                    );
                }
            }
            TurnEvent::Routing { route } => {
                if scope.is_none() {
                    Self::push_scoped(
                        items,
                        Item::Route {
                            route: route.clone(),
                            expanded: false,
                        },
                    );
                    self.route = Some(route);
                }
            }
            TurnEvent::Mode { .. } if scope.is_some() => {}
            TurnEvent::Mode { mode } => {
                if mode != self.mode {
                    let label = if mode == "free" {
                        "Free mode"
                    } else if mode == "plan" {
                        "Permission \u{2192} PLAN (read-only)"
                    } else {
                        "Permission \u{2192} EXECUTE (full write)"
                    };
                    self.set_toast(
                        if mode == "plan" {
                            NoticeLevel::Warn
                        } else {
                            NoticeLevel::Info
                        },
                        label,
                    );
                    Self::push_scoped(
                        items,
                        Item::Notice {
                            level: NoticeLevel::Info,
                            text: format!("mode \u{2192} {mode}"),
                        },
                    );
                    self.mode = mode;
                }
            }
            TurnEvent::Usage {
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
                reasoning_tokens,
                elapsed_ms,
            } => {
                let usage = Usage {
                    input_tokens,
                    output_tokens,
                    cache_read_tokens,
                    cache_write_tokens,
                    reasoning_tokens,
                };
                let label = match scope {
                    Some(id) => self.child_model_label(id),
                    None => Some(model_label(&self.model, self.effort.as_deref())),
                };
                let progress = self.progress(scope);
                let count = progress.pending;
                let delta = progress.measure(usage, elapsed_ms);
                progress.label(items, label.as_deref(), count);
                self.tokens_used = self.tokens_used.saturating_add(delta.total());
                if delta.input_tokens > 0 {
                    match scope {
                        Some(id) => {
                            self.children.get_mut(id).unwrap().context_used = delta.input_tokens
                        }
                        None => self.context_used = delta.input_tokens,
                    }
                }
            }
            TurnEvent::Done {
                model,
                reasoning_effort,
                ..
            } => {
                let mut progress = std::mem::take(self.progress(scope));
                if let Some(m) = &model {
                    let label = model_label(m, reasoning_effort.as_deref());
                    progress
                        .metrics
                        .extend(std::iter::repeat_n(None, progress.pending));
                    progress.label(items, Some(&label), progress.metrics.len());
                    if let Some(id) = scope {
                        let child = self.children.get_mut(id).unwrap();
                        child.model = model;
                        child.effort = reasoning_effort;
                    }
                }
                if scope.is_none() {
                    self.finish_turn();
                }
            }
            TurnEvent::Error { message } => {
                if scope.is_none() {
                    self.finish_turn();
                } else {
                    *self.progress(scope) = TurnProgress::default();
                }
                Self::push_scoped(
                    items,
                    Item::Notice {
                        level: NoticeLevel::Error,
                        text: message,
                    },
                );
            }
        }
    }

    /// Advance animations and timers (~60ms/tick).
    pub fn tick(&mut self) {
        self.tick = self.tick.wrapping_add(1);
        if self.busy {
            self.busy_ticks = self.busy_ticks.saturating_add(1);
        } else {
            self.busy_ticks = 0;
        }
        self.ctrl_c_ticks = self.ctrl_c_ticks.saturating_sub(1);
        if let Some((_, _, ticks)) = &mut self.toast {
            *ticks = ticks.saturating_sub(1);
            if *ticks == 0 {
                self.toast = None;
            }
        }
    }

    /// Scan `self.workspace_dir` for up to 400 relative file paths used by `@file` completion.
    pub fn load_workspace_files(&mut self) {
        let Some(root) = self.workspace_dir.clone() else {
            self.workspace_files.clear();
            return;
        };
        let mut files = Vec::new();
        collect_workspace_files(&root, &root, &mut files, 400);
        files.sort();
        self.workspace_files = files;
    }

    /// Open the interactive model picker modal, requesting live catalog if empty.
    pub fn open_model_picker(&mut self) -> Option<Effect> {
        let default_target = if self.orch_summary.is_some() {
            if self.mode == "plan" {
                PickerTarget::Planner
            } else {
                PickerTarget::Executor
            }
        } else {
            PickerTarget::Active
        };
        self.open_model_picker_for(default_target)
    }

    /// Current `(model, effort)` recorded for `target`.
    fn target_slot_selection(&self, target: PickerTarget) -> (&str, Option<&str>) {
        match target {
            PickerTarget::Active => (self.model.as_str(), self.effort.as_deref()),
            PickerTarget::Planner => (
                self.orch_planner.as_str(),
                self.orch_planner_effort.as_deref(),
            ),
            PickerTarget::Executor => (
                self.orch_executor.as_str(),
                self.orch_executor_effort.as_deref(),
            ),
        }
    }

    /// Resolve initial `(selected, effort_index)` for `target` against `query`.
    fn picker_selection_for(
        &self,
        target: PickerTarget,
        query: &str,
        fallback_selected: usize,
    ) -> (usize, usize) {
        let (slot_model, slot_effort) = self.target_slot_selection(target);
        let matches = self.model_picker_matches_for(query);
        let Some(selected) = matches.iter().position(|id| id == slot_model).or_else(|| {
            matches.iter().position(|id| {
                id.rsplit_once('/')
                    .is_some_and(|(_, name)| name == slot_model)
            })
        }) else {
            return (fallback_selected.min(matches.len().saturating_sub(1)), 0);
        };
        let levels = self.picker_effort_levels(query, selected);
        let effort_index = slot_effort
            .and_then(|eff| levels.iter().position(|level| level == eff))
            .unwrap_or(0);
        (selected, effort_index)
    }
    /// Open the interactive model picker modal pre-targeted at `Active`, `Planner`, or `Executor`.
    pub fn open_model_picker_for(&mut self, target: PickerTarget) -> Option<Effect> {
        self.palette = None;
        self.file_picker = None;
        let (selected, effort_index) = self.picker_selection_for(target, "", 0);
        self.modal = Some(Modal::ModelPicker {
            query: String::new(),
            selected,
            target,
            effort_index,
        });
        self.rail.models.is_empty().then_some(Effect::RequestModels)
    }

    /// Open the encrypted Vault login modal.
    pub fn open_login_modal(&mut self) {
        self.palette = None;
        self.file_picker = None;
        let provider_index = LOGIN_PROVIDERS
            .iter()
            .position(|p| *p == self.provider)

            .unwrap_or(0);
        self.modal = Some(Modal::Login {
            provider_index,
            key: String::new(),
        });
    }
    /// Open the interactive session picker modal and request the latest session list.
    pub fn open_session_picker(&mut self) -> Option<Effect> {
        self.palette = None;
        self.file_picker = None;
        self.modal = Some(Modal::SessionPicker {
            query: String::new(),
            selected: 0,
        });

        Some(Effect::RequestSessions)
    }

    /// Saved sessions matching the active `Modal::SessionPicker` query.
    pub fn filtered_sessions(&self) -> Vec<&SessionSummary> {
        let query = match &self.modal {
            Some(Modal::SessionPicker { query, .. }) => query.to_lowercase(),
            _ => return Vec::new(),
        };
        self.sessions
            .iter()
            .filter(|s| {
                query.is_empty()
                    || s.title.to_lowercase().contains(&query)

                    || s.id.to_lowercase().contains(&query)
                    || s.preview.to_lowercase().contains(&query)
            })
            .collect()
    }
    /// Open the interactive `/fork` or `/revert` turn picker modal.
    pub fn open_turn_picker(&mut self, mode: TurnPickerMode) -> Option<Effect> {
        self.palette = None;
        self.file_picker = None;
        self.modal = Some(Modal::TurnPicker {
            mode,
            query: String::new(),
            selected: 0,
        });

        Some(Effect::RequestTurns(mode))
    }

    /// User turns matching the active `Modal::TurnPicker` query (newest first).
    pub fn filtered_turns(&self) -> Vec<&TurnView> {
        let query = match &self.modal {
            Some(Modal::TurnPicker { query, .. }) => query.to_lowercase(),
            _ => return Vec::new(),
        };

        self.turns
            .iter()
            .rev()
            .filter(|t| {
                query.is_empty()
                    || t.prompt.to_lowercase().contains(&query)
                    || t.node_id.to_lowercase().contains(&query)
            })
            .collect()
    }

    /// Models matching the active `Modal::ModelPicker` query.
    pub fn model_picker_matches(&self) -> Vec<String> {
        let query = match &self.modal {

            Some(Modal::ModelPicker { query, .. }) => query.clone(),

            _ => return Vec::new(),
        };
        self.model_picker_matches_for(&query)
    }

    /// Models matching an explicit picker query.
    pub fn model_picker_matches_for(&self, query: &str) -> Vec<String> {
        let query = query.to_lowercase();
        let mut list = self.rail.models.clone();
        if !self.model.is_empty()
            && self.model != "unconfigured"
            && !list.iter().any(|m| m == &self.model)
        {
            list.insert(0, self.model.clone());
        }
        list.into_iter()
            .filter(|m| query.is_empty() || m.to_lowercase().contains(&query))
            .collect()
    }

    /// Workspace files matching the active `@file` query (capped at 12).
    pub fn file_picker_matches(&self) -> Vec<String> {
        let Some(picker) = &self.file_picker else {
            return Vec::new();
        };
        let query = picker.query.to_lowercase();
        self.workspace_files
            .iter()
            .filter(|path| query.is_empty() || path.to_lowercase().contains(&query))
            .take(12)
            .cloned()
            .collect()
    }

    /// Seed the rail from the daemon's task list.
    pub fn seed_tasks(&mut self, tasks: &[Task]) {
        for task in tasks {
            self.rail.upsert(WorkerView::from_task(task));
        }
    }

    /// Publish the models a worker may be hot-swapped to.
    pub fn set_model_catalog(&mut self, mut models: Vec<ModelInfo>) {
        models.retain(ModelInfo::supports_chat);
        let first_load = self.rail.models.is_empty();
        let previous = match &self.modal {
            Some(Modal::ModelPicker {
                query,
                target,
                selected,
                effort_index,
            }) => {
                let id = self.model_picker_matches_for(query).get(*selected).cloned();
                let levels = self.picker_effort_levels(query, *selected);
                Some((query.clone(), *target, id, levels, *effort_index))
            }
            _ => None,
        };
        self.model_efforts = models
            .iter()
            .map(|model| (model.id.clone(), model.normalized_reasoning_efforts()))
            .collect();
        let ids: Vec<String> = models.into_iter().map(|model| model.id).collect();
        for worker in &mut self.rail.workers {
            if worker.models.is_empty() {
                worker.models = ids.clone();
            }
        }
        self.rail.models = ids;
        if let Some((query, target, id, levels, old_index)) = previous {
            let matches = self.model_picker_matches_for(&query);
            let (selected, effort_index) = match matches.iter().position(|m| Some(m) == id.as_ref())
            {
                Some(i)
                    if !first_load
                        && (levels.len() > 1
                            || id.as_deref() != Some(self.target_slot_selection(target).0)) =>
                {
                    (
                        i,
                        self.reconcile_picker_effort(&query, i, old_index, &levels),
                    )
                }
                _ => self.picker_selection_for(target, &query, 0),
            };
            self.modal = Some(Modal::ModelPicker {
                query,
                target,
                selected,
                effort_index,
            });
        }
    }

    /// Canonical effort levels advertised by `model` (empty when it has no
    /// reasoning capability).
    pub fn efforts_for_model(&self, model: &str) -> Vec<String> {
        self.model_efforts.get(model).cloned().unwrap_or_default()
    }

    /// Levels offered by the picker for the currently selected model:
    /// the no-suffix sentinel first, then the model's advertised levels.
    pub fn picker_effort_levels(&self, query: &str, selected: usize) -> Vec<String> {
        let mut levels = vec![DEFAULT_EFFORT.to_string()];
        if let Some(model) = self.model_picker_matches_for(query).get(selected) {
            levels.extend(self.efforts_for_model(model));
        }
        levels
    }

    /// Returning to the configured model restores that slot's selection,
    /// including Auto. Only a genuinely different model starts at the last rung.
    fn switch_picker_effort(
        &self,
        target: PickerTarget,
        old: (&str, usize),
        new: (&str, usize),
        effort_index: usize,
        previous_levels: &[String],
    ) -> usize {
        let (query, selected) = new;
        let models = self.model_picker_matches_for(query);
        if self.model_picker_matches_for(old.0).get(old.1) == models.get(selected) {
            return self.reconcile_picker_effort(query, selected, effort_index, previous_levels);
        }
        let (slot, _) = self.target_slot_selection(target);
        if models.get(selected).is_some_and(|id| {
            id == slot
                || (!models.iter().any(|m| m == slot)
                    && id.rsplit_once('/').is_some_and(|(_, name)| name == slot))
        }) {
            return self.picker_selection_for(target, query, selected).1;
        }
        self.picker_effort_levels(query, selected)
            .len()
            .saturating_sub(1)
    }

    /// Keep the highlighted effort when refreshing the catalog for the same
    /// selection, otherwise fall back to the provider default.
    fn reconcile_picker_effort(
        &self,
        query: &str,
        selected: usize,
        effort_index: usize,
        previous_levels: &[String],
    ) -> usize {
        let current = previous_levels
            .get(effort_index)
            .cloned()
            .unwrap_or_else(|| DEFAULT_EFFORT.to_string());
        self.picker_effort_levels(query, selected)
            .iter()
            .position(|level| *level == current)
            .unwrap_or(0)
    }

    /// Paste into the model picker query, reconciling the highlighted effort
    /// for the new selection exactly like typed/backspace edits do.
    /// Returns `false` when no model picker is open.
    pub fn paste_into_picker(&mut self, text: &str) -> bool {
        let (query_snapshot, selected_snapshot, effort_snapshot, target) = match &self.modal {
            Some(Modal::ModelPicker {
                query,
                selected,
                effort_index,
                target,
            }) => (query.clone(), *selected, *effort_index, *target),
            _ => return false,
        };
        let previous_levels = self.picker_effort_levels(&query_snapshot, selected_snapshot);
        let new_query = format!("{query_snapshot}{text}");
        let new_selected = 0;
        let reconciled = self.switch_picker_effort(
            target,
            (&query_snapshot, selected_snapshot),
            (&new_query, new_selected),
            effort_snapshot,
            &previous_levels,
        );
        if let Some(Modal::ModelPicker {
            query,
            selected,
            effort_index,
            ..
        }) = &mut self.modal
        {
            query.push_str(text);
            *selected = 0;
            *effort_index = reconciled;
        }
        true
    }

    pub(crate) fn refresh_palette(&mut self) {
        let text = self.input.text.as_str();
        if text.starts_with('/') && !text.contains('\n') && !self.palette_dismissed {
            let matches = self.palette_matches_for(text);
            if !matches.is_empty() {
                let changed = self.palette.as_ref().is_none_or(|p| p.query != text);
                let selected = if changed {
                    0
                } else {
                    self.palette
                        .as_ref()
                        .map(|p| p.selected.min(matches.len().saturating_sub(1)))
                        .unwrap_or(0)
                };
                self.palette = Some(Palette {
                    query: text.to_string(),
                    selected,
                });
                self.file_picker = None;
                return;
            }
        }
        self.palette = None;
        self.refresh_file_picker();
    }

    fn refresh_file_picker(&mut self) {
        if self.workspace_files.is_empty() {
            self.file_picker = None;
            return;
        }
        let prefix: String = self.input.text.chars().take(self.input.cursor).collect();
        let chars: Vec<char> = prefix.chars().collect();
        let mut idx = chars.len();
        while idx > 0 && !chars[idx - 1].is_whitespace() {
            idx -= 1;
        }
        if idx < chars.len() && chars[idx] == '@' {
            let query: String = chars[idx + 1..].iter().collect();
            self.file_picker = Some(FilePicker {
                query,
                selected: 0,
                start_char: idx,
            });
        } else {
            self.file_picker = None;
        }
    }

    /// Title shown above the active slash-command palette.
    pub fn palette_title(&self) -> &'static str {
        let Some(palette) = &self.palette else {
            return " Commands ";
        };
        let q = palette.query.as_str();
        if q.starts_with("/route ") {
            " /route · one goal "
        } else if q.starts_with("/orch planner ") {
            " /orch planner — models "
        } else if q.starts_with("/orch executor ") {
            " /orch executor — models "
        } else if q.starts_with("/orch ") {
            " /orch subcommands "
        } else if q.starts_with("/agent ") {
            " /agent — primary agents "
        } else if q.starts_with("/cd ") {
            " /cd — workspace directory (Tab to browse) "
        } else if q.starts_with("/project add ") {
            " /project add — directory (Tab to browse) "
        } else if q.starts_with("/project remove ") {
            " /project remove — saved projects "
        } else if q.starts_with("/project ") {
            " /project — projects & actions "
        } else if q.starts_with("/model ") {
            " /model — models "
        } else if q.starts_with("/login ") {
            " /login — providers "
        } else if q.starts_with("/swarm ") {
            " /swarm "
        } else {
            " Commands "
        }
    }

    /// Slash commands or subcommands matching the current palette query.
    pub fn palette_matches(&self) -> Vec<PaletteItem> {
        let Some(palette) = &self.palette else {
            return Vec::new();
        };
        self.palette_matches_for(&palette.query)
    }

    fn palette_matches_for(&self, query: &str) -> Vec<PaletteItem> {
        if !query.starts_with('/') || query.contains('\n') {
            return Vec::new();
        }
        if !query.contains(' ') {
            return COMMANDS
                .iter()
                .filter(|(name, _)| name.starts_with(query))
                .map(|(name, desc)| {
                    let needs_arg = matches!(
                        *name,
                        "/orch"
                            | "/route"
                            | "/agent"
                            | "/cd"
                            | "/project"
                            | "/swarm"
                            | "/swarm-audit"
                            | "/plan"
                            | "/model"
                            | "/login"
                            | "/subagent"
                            | "/rename"
                    );
                    PaletteItem {
                        label: (*name).to_string(),
                        insert: if needs_arg {
                            format!("{name} ")
                        } else {
                            (*name).to_string()
                        },
                        description: (*desc).to_string(),
                        submit_on_enter: !needs_arg,
                    }
                })
                .collect();
        }

        if let Some(rest) = query.strip_prefix("/route ") {
            return myriad_core::routing::CHOICES
                .iter()
                .filter(|(key, _, _)| key.starts_with(rest))
                .map(|(key, label, desc)| PaletteItem {
                    label: key.to_string(),
                    insert: format!("/route {key} "),
                    description: format!("{label} · {desc}"),
                    submit_on_enter: false,
                })
                .collect();
        }

        if let Some(rest) = query.strip_prefix("/orch ") {
            if let Some(spec_q) = rest.strip_prefix("planner ") {
                if spec_q.contains(' ') {
                    return Vec::new();
                }
                return self.model_palette_items("/orch planner", spec_q, "set planner model");
            }
            if let Some(spec_q) = rest.strip_prefix("executor ") {
                if spec_q.contains(' ') {
                    return Vec::new();
                }
                return self.model_palette_items("/orch executor", spec_q, "set executor model");
            }
            if rest.contains(' ') {
                return Vec::new();
            }
            return ORCH_SUBCOMMANDS
                .iter()
                .filter(|(sub, _, _)| sub.starts_with(rest))
                .map(|(sub, desc, submit)| PaletteItem {
                    label: (*sub).to_string(),
                    insert: if *submit {
                        format!("/orch {sub}")
                    } else {
                        format!("/orch {sub} ")
                    },
                    description: (*desc).to_string(),
                    submit_on_enter: *submit,
                })
                .collect();
        }

        if let Some(rest) = query.strip_prefix("/agent ") {
            if rest.contains(' ') {
                return Vec::new();
            }
            let lower = rest.to_lowercase();
            return self
                .agents
                .iter()
                .filter(|name| lower.is_empty() || name.to_lowercase().contains(&lower))
                .map(|name| PaletteItem {
                    label: name.clone(),
                    insert: format!("/agent {name}"),
                    description: if name == &self.agent_name {
                        "active primary agent".into()
                    } else {
                        "switch primary agent".into()
                    },
                    submit_on_enter: true,
                })
                .collect();
        }

        if let Some(rest) = query.strip_prefix("/cd ") {
            if rest.contains(' ') {
                return Vec::new();
            }
            let lower = rest.to_lowercase();
            let mut items = Vec::new();
            let mut seen_paths = HashSet::new();
            if rest.is_empty() || "none".starts_with(&lower) || "standalone".starts_with(&lower) {
                items.push(PaletteItem {
                    label: "none".into(),
                    insert: "/cd none".into(),
                    description: "unbind workspace (standalone mode)".into(),
                    submit_on_enter: true,
                });
            }
            if !rest.starts_with('/') && !rest.starts_with('~') && !rest.starts_with('.') {
                for proj in &self.projects {
                    if lower.is_empty()
                        || proj.name.to_lowercase().contains(&lower)
                        || proj.path.to_lowercase().contains(&lower)
                    {
                        seen_paths.insert(proj.path.clone());
                        items.push(PaletteItem {
                            label: proj.name.clone(),
                            insert: format!("/cd {}", proj.path),
                            description: format!("project · {}", proj.path),
                            submit_on_enter: true,
                        });
                    }
                }
            }
            for dir_item in self.complete_dir_palette("/cd", rest) {
                let raw_path = dir_item
                    .insert
                    .strip_prefix("/cd ")
                    .unwrap_or(&dir_item.insert)
                    .trim_end_matches('/');
                if !seen_paths.contains(raw_path) {
                    items.push(dir_item);
                }
            }
            return items;
        }

        if let Some(rest) = query.strip_prefix("/project ") {
            if let Some(path_q) = rest.strip_prefix("add ") {
                if path_q.contains(' ') {
                    return Vec::new();
                }
                return self.complete_dir_palette("/project add", path_q);
            }
            if let Some(rem_q) = rest.strip_prefix("remove ") {
                let lower = rem_q.trim().to_lowercase();
                return self
                    .projects
                    .iter()
                    .filter(|p| {
                        lower.is_empty()
                            || p.name.to_lowercase().contains(&lower)
                            || p.path.to_lowercase().contains(&lower)
                    })
                    .map(|p| PaletteItem {
                        label: p.name.clone(),
                        insert: format!("/project remove {}", p.name),
                        description: format!("remove {}", p.path),
                        submit_on_enter: true,
                    })
                    .collect();
            }
            if rest.contains(' ') {
                return Vec::new();
            }
            let lower = rest.to_lowercase();
            let active_ws = self
                .workspace_dir
                .as_ref()
                .map(|p| p.display().to_string());
            let mut items: Vec<PaletteItem> = self
                .projects
                .iter()
                .filter(|p| {
                    lower.is_empty()
                        || p.name.to_lowercase().contains(&lower)
                        || p.path.to_lowercase().contains(&lower)
                })
                .map(|p| {
                    let is_active = active_ws.as_deref() == Some(p.path.as_str());
                    let insert = if p.name.contains(' ') {
                        format!("/project {}", p.path)
                    } else {
                        format!("/project {}", p.name)
                    };
                    PaletteItem {
                        label: p.name.clone(),
                        insert,
                        description: if is_active {
                            format!("{} (active)", p.path)
                        } else {
                            p.path.clone()
                        },
                        submit_on_enter: true,
                    }
                })
                .collect();
            for (act, insert, desc, submit) in [
                ("add", "/project add ", "register & switch to a directory", false),
                ("remove", "/project remove ", "remove a saved project", false),
                ("none", "/project none", "unbind workspace (standalone mode)", true),
            ] {
                if lower.is_empty() || act.starts_with(&lower) {
                    items.push(PaletteItem {
                        label: act.into(),
                        insert: insert.into(),
                        description: desc.into(),
                        submit_on_enter: submit,
                    });
                }
            }
            return items;
        }

        if let Some(rest) = query.strip_prefix("/model ") {
            if rest.contains(' ') {
                return Vec::new();
            }
            return self.model_palette_items("/model", rest, "switch active model");
        }

        if let Some(rest) = query.strip_prefix("/login ") {
            if rest.contains(' ') {
                return Vec::new();
            }
            return LOGIN_PROVIDERS
                .iter()
                .filter(|p| p.starts_with(rest))
                .map(|p| PaletteItem {
                    label: (*p).to_string(),
                    insert: format!("/login {p} "),
                    description: "encrypted Vault provider".into(),
                    submit_on_enter: false,
                })
                .collect();
        }

        if let Some(rest) = query.strip_prefix("/swarm ")
            && !rest.contains(' ')
            && "audit".starts_with(rest)
        {
            return vec![PaletteItem {
                label: "audit".into(),
                insert: "/swarm audit ".into(),
                description: "Hunt → Refute → Verify security audit".into(),
                submit_on_enter: false,
            }];
        }

        Vec::new()
    }

    fn model_palette_items(&self, prefix: &str, query: &str, desc: &str) -> Vec<PaletteItem> {
        let lower = query.to_lowercase();
        let mut models = self.rail.models.clone();
        if !self.model.is_empty()
            && self.model != "unconfigured"
            && !models.iter().any(|m| m == &self.model)
        {
            models.insert(0, self.model.clone());
        }
        models
            .into_iter()
            .filter(|m| lower.is_empty() || m.to_lowercase().contains(&lower))
            .take(10)
            .map(|id| PaletteItem {
                description: if id == self.model {
                    format!("{desc} (active)")
                } else {
                    desc.into()
                },
                insert: format!("{prefix} {id}"),
                label: id,
                submit_on_enter: true,
            })
            .collect()
    }

    fn complete_dir_palette(&self, cmd_prefix: &str, raw_query: &str) -> Vec<PaletteItem> {
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        let fallback_base = self
            .workspace_dir
            .clone()
            .or_else(|| home.clone())
            .unwrap_or_else(|| std::path::PathBuf::from("/"));

        let expanded = if let Some(rest) = raw_query.strip_prefix("~/") {
            home.as_ref()
                .map(|h| h.join(rest))
                .unwrap_or_else(|| std::path::PathBuf::from(raw_query))
        } else if raw_query == "~" {
            home.clone().unwrap_or_else(|| std::path::PathBuf::from("~"))
        } else if raw_query.is_empty() {
            fallback_base.clone()
        } else {
            let p = std::path::PathBuf::from(raw_query);
            if p.is_absolute() {
                p
            } else {
                fallback_base.join(p)
            }
        };

        let (parent_dir, name_prefix) = if raw_query.is_empty() || raw_query.ends_with('/') {
            (expanded, String::new())
        } else {
            let parent = expanded
                .parent()
                .map(std::path::Path::to_path_buf)
                .unwrap_or_else(|| fallback_base.clone());
            let prefix = expanded
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            (parent, prefix)
        };

        let lower_prefix = name_prefix.to_lowercase();
        let show_hidden = name_prefix.starts_with('.');
        let Ok(read) = std::fs::read_dir(&parent_dir) else {
            return Vec::new();
        };

        let mut dirs: Vec<(String, std::path::PathBuf)> = read
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                if !path.is_dir() {
                    return None;
                }
                let name = path.file_name()?.to_str()?.to_string();
                if !show_hidden && name.starts_with('.') {
                    return None;
                }
                if !lower_prefix.is_empty() && !name.to_lowercase().starts_with(&lower_prefix) {
                    return None;
                }
                Some((name, path))
            })
            .collect();
        dirs.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));

        dirs.into_iter()
            .take(12)
            .map(|(name, path)| {
                let display = if let Some(h) = &home
                    && let Ok(rel) = path.strip_prefix(h)
                {
                    if rel.as_os_str().is_empty() {
                        "~".to_string()
                    } else {
                        format!("~/{}", rel.display())
                    }
                } else {
                    path.display().to_string()
                };
                let trimmed = display.trim_end_matches('/');
                PaletteItem {
                    label: format!("{name}/"),
                    insert: format!("{cmd_prefix} {trimmed}/"),
                    description: "Tab to browse · Enter to select".into(),
                    submit_on_enter: true,
                }
            })
            .collect()
    }

    fn complete_palette(&mut self) -> Option<PaletteItem> {
        let matches = self.palette_matches();
        let selected = self.palette.as_ref().map(|p| p.selected).unwrap_or(0);
        let item = matches.get(selected).cloned()?;
        self.input.text = item.insert.clone();
        self.input.cursor = self.input.text.chars().count();
        self.palette = None;
        Some(item)
    }

    fn complete_file_picker(&mut self) -> bool {
        let Some(picker) = self.file_picker.clone() else {
            return false;
        };
        let matches = self.file_picker_matches();
        let Some(path) = matches.get(picker.selected) else {
            return false;
        };
        let chars: Vec<char> = self.input.text.chars().collect();
        let start = picker.start_char.min(chars.len());
        let end = self.input.cursor.min(chars.len());
        let mut next: String = chars[..start].iter().collect();
        next.push_str(path);
        next.push(' ');
        let next_cursor = next.chars().count();
        next.extend(chars[end..].iter());
        self.input.text = next;
        self.input.cursor = next_cursor;
        self.file_picker = None;
        true
    }

    fn submit(&mut self) -> Option<Effect> {
        if self.palette.is_some() && !self.palette_matches().is_empty() {
            let matches = self.palette_matches();
            let selected = self.palette.as_ref().map(|p| p.selected).unwrap_or(0);
            let already_typed = matches.get(selected).is_some_and(|item| {
                self.input.text.trim() == item.insert.trim() && item.submit_on_enter
            });
            if let Some(item) = self.complete_palette()
                && !item.submit_on_enter
                && !already_typed
            {
                self.refresh_palette();
                return None;
            }
        }
        if self.file_picker.is_some() && self.complete_file_picker() {
            return None;
        }
        let line = self.input.take();
        self.palette = None;
        self.file_picker = None;
        self.palette_dismissed = false;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        self.history_index = None;
        self.draft.clear();
        self.scroll = 0;

        if trimmed == "/login" {
            self.history.push("/login".into());
            self.open_login_modal();
            return None;
        }
        if let Some(rest) = trimmed.strip_prefix("/login ") {
            let mut parts = rest.split_whitespace();
            if let (Some(provider), Some(key)) = (parts.next(), parts.next()) {
                self.history.push(format!("/login {provider} [redacted]"));
                return Some(Effect::Login {
                    provider: provider.to_string(),
                    key: key.to_string(),
                });
            }
            self.history.push("/login".into());
            self.open_login_modal();
            return None;
        }

        self.history.push(line.clone());

        if trimmed == "/exit" || trimmed == "/quit" {
            self.should_quit = true;
            return Some(Effect::Quit);
        }
        if trimmed == "/resume" {
            return self.open_session_picker();
        }
        if trimmed == "/new" {
            return Some(Effect::NewSession);
        }
        if trimmed == "/fork" {
            return self.open_turn_picker(TurnPickerMode::Fork);
        }
        if trimmed == "/revert" {
            return self.open_turn_picker(TurnPickerMode::Revert);
        }
        if trimmed == "/unrevert" || trimmed == "/redo" {
            return Some(Effect::Unrevert);
        }
        if trimmed == "/model" || trimmed == "/models" {
            return self.open_model_picker();
        }
        if trimmed == "/orch planner" || trimmed == "/orch models" {
            return self.open_model_picker_for(PickerTarget::Planner);
        }
        if trimmed == "/orch executor" {
            return self.open_model_picker_for(PickerTarget::Executor);
        }
        if self.viewing_subagent.is_none()
            && let Some(worker) = self.rail.steer_target()
            && !line.starts_with('/')
        {
            return Some(Effect::Steer {
                worker,
                instruction: line,
            });
        }
        Some(Effect::Submit(line))
    }

    fn recall_history(&mut self, older: bool) {
        if self.history.is_empty() {
            return;
        }
        let index = match (self.history_index, older) {
            (None, true) => {
                self.draft = self.input.text.clone();
                self.history.len() - 1
            }
            (Some(index), true) => index.saturating_sub(1),
            (Some(index), false) => {
                if index + 1 >= self.history.len() {
                    self.history_index = None;
                    self.input.text = std::mem::take(&mut self.draft);
                    self.input.cursor = self.input.text.chars().count();
                    self.refresh_palette();
                    return;
                }
                index + 1
            }
            (None, false) => return,
        };
        self.history_index = Some(index);
        self.input.text = self.history[index].clone();
        self.input.cursor = self.input.text.chars().count();
        self.refresh_palette();
    }

    /// Handle a mouse click hit target.
    pub fn handle_hit(&mut self, action: HitAction) -> Option<Effect> {
        self.cancel_deadline = None;
        match action {
            HitAction::ToggleMode => {
                if self.mode == "free" {
                    self.set_toast(NoticeLevel::Info, "Use /free off before changing access");
                    None
                } else if self.orch_summary.is_some() {
                    self.set_toast(
                        NoticeLevel::Info,
                        "Orch manages Plan \u{2194} Execute automatically (/orch off for manual mode)",
                    );
                    None
                } else {
                    Some(Effect::ToggleMode)
                }
            }
            HitAction::OpenLogin => {
                self.open_login_modal();
                None
            }
            HitAction::IncludeFile => {
                self.focus = Focus::Composer;
                if self.input.text[..self.input.byte_index()]
                    .ends_with(|c: char| !c.is_whitespace())
                {
                    self.input.insert(" ");
                }
                self.input.insert("@");
                self.refresh_palette();
                None
            }
            HitAction::StartPlan => {
                self.focus = Focus::Composer;
                if !self.input.text.trim_start().starts_with('/') {
                    self.input.text.insert_str(0, "/plan ");
                    self.input.cursor += "/plan ".len();
                    self.refresh_palette();
                }
                None
            }
            HitAction::JumpLatest => {
                self.scroll = 0;
                None
            }
            HitAction::ToggleWatchdog(index) => {
                if let Some(Item::Watchdog { expanded, .. }) = self.items.get_mut(index) {
                    *expanded = !*expanded;
                }
                None
            }
            HitAction::ToggleRoute(index) => {
                if let Some(Item::Route { expanded, .. }) = self.items.get_mut(index) {
                    *expanded = !*expanded;
                }
                None
            }
            HitAction::ToggleTool(index) => {
                if let Some(Item::Tool { expanded, .. }) = self.items.get_mut(index) {
                    *expanded = !*expanded;
                }
                None
            }
            HitAction::PickRoute => {
                if self.viewing_subagent.is_some()
                    || self.mode == "free"
                    || (self.mode == "plan" && self.orch_summary.is_none())
                {
                    self.set_toast(
                        NoticeLevel::Info,
                        "Choose a workflow in the main editable session",
                    );
                    return None;
                }
                self.modal = Some(Modal::RoutePicker {
                    selected: self.next_route.unwrap_or(0),
                });
                None
            }
            HitAction::ChooseRoute(index) => {
                if index < myriad_core::routing::CHOICES.len() {
                    self.next_route = if index == 0 && self.adaptive {
                        None
                    } else {
                        Some(index)
                    };
                    self.focus = Focus::Composer;
                    self.modal = None;
                }
                None
            }
            HitAction::CycleAgent => {
                if self.agents.len() <= 1 {
                    self.set_toast(
                        NoticeLevel::Warn,
                        "Only 1 agent (build) — add .myriad/agents/*.md to A/B switch",
                    );
                }
                Some(Effect::CycleAgent)
            }
            HitAction::OpenModelPicker(target) => self.open_model_picker_for(target),
            HitAction::OpenSessionPicker => self.open_session_picker(),
            HitAction::SelectSessionItem(idx) => {
                if let Some(Modal::SessionPicker { selected, .. }) = &mut self.modal {
                    *selected = idx;
                }
                self.handle_modal_key(UiKey::Enter)
            }
            HitAction::NewSessionAction => {
                self.modal = None;
                Some(Effect::NewSession)
            }
            HitAction::DeleteSelectedSession => self.handle_modal_key(UiKey::CtrlD),
            HitAction::SelectTurnItem(idx) => {
                if let Some(Modal::TurnPicker { selected, .. }) = &mut self.modal {
                    *selected = idx;
                }
                self.handle_modal_key(UiKey::Enter)
            }
            HitAction::ForkCurrentLeaf => {
                self.modal = None;
                Some(Effect::ForkClone(None))
            }
            HitAction::OpenMessageActions(turn_index) => {
                if self.busy || self.modal.is_some() || self.viewing_subagent.is_some() {
                    return None;
                }
                self.modal = Some(Modal::MessageActions {
                    turn_index,
                    selected: 0,
                });
                Some(Effect::RequestTurns(TurnPickerMode::Fork))
            }
            HitAction::SelectMessageAction(idx) => {
                if let Some(Modal::MessageActions { selected, .. }) = &mut self.modal {
                    *selected = idx.min(4);
                }
                self.handle_modal_key(UiKey::Enter)
            }
            HitAction::ToggleHelp => {
                self.help = !self.help;
                None
            }
            HitAction::ToggleRail => {
                self.rail.visible = !self.rail.visible;
                if !self.rail.visible {
                    self.focus = Focus::Composer;
                    self.rail.inspector = false;
                }
                None
            }
            HitAction::SelectPaletteItem(idx) => {
                if let Some(p) = self.palette.as_mut() {
                    p.selected = idx;
                }
                self.submit()
            }
            HitAction::SelectFileItem(idx) => {
                if let Some(p) = self.file_picker.as_mut() {
                    p.selected = idx;
                }
                self.complete_file_picker();
                None
            }
            HitAction::SelectModelItem(idx) => {
                // Mouse selection follows the same effort reconciliation as
                // the keyboard path before confirming.
                let reconciled = match &self.modal {
                    Some(Modal::ModelPicker {
                        query,
                        selected,
                        effort_index,
                        target,
                    }) => {
                        let previous_levels = self.picker_effort_levels(query, *selected);
                        Some(self.switch_picker_effort(
                            *target,
                            (query, *selected),
                            (query, idx),
                            *effort_index,
                            &previous_levels,
                        ))
                    }
                    _ => None,
                };
                if let Some(Modal::ModelPicker {
                    selected,
                    effort_index,
                    ..
                }) = &mut self.modal
                {
                    *selected = idx;
                    if let Some(reconciled) = reconciled {
                        *effort_index = reconciled;
                    }
                }
                self.handle_modal_key(UiKey::Enter)
            }
            HitAction::SetPickerTarget(new_target) => {
                if let Some(Modal::ModelPicker {
                    target,
                    query,
                    selected,
                    ..
                }) = &self.modal
                    && *target != new_target
                {
                    let (selected, effort_index) =
                        self.picker_selection_for(new_target, query, *selected);
                    self.modal = Some(Modal::ModelPicker {
                        query: query.clone(),
                        selected,
                        target: new_target,
                        effort_index,
                    });
                }
                None
            }
            HitAction::CyclePickerTarget => self.handle_modal_key(UiKey::Tab),
            HitAction::CycleEffort => {
                let levels = match &self.modal {
                    Some(Modal::ModelPicker {
                        query, selected, ..
                    }) => self.picker_effort_levels(query, *selected),
                    _ => return None,
                };
                if let Some(Modal::ModelPicker { effort_index, .. }) = &mut self.modal {
                    *effort_index = (*effort_index + 1) % levels.len().max(1);
                }
                None
            }
            HitAction::SelectLoginProvider(idx) => {
                if let Some(Modal::Login { provider_index, .. }) = &mut self.modal {
                    *provider_index = idx.min(LOGIN_PROVIDERS.len().saturating_sub(1));
                }
                None
            }
            HitAction::CycleLoginProvider => {
                if let Some(Modal::Login { provider_index, .. }) = &mut self.modal {
                    *provider_index = (*provider_index + 1) % LOGIN_PROVIDERS.len();
                }
                None
            }
            HitAction::ConfirmModal => self.handle_modal_key(UiKey::Enter),
            HitAction::ConfirmPalette => self.submit(),
            HitAction::SelectWorker(idx) => {
                self.focus = Focus::Rail;
                self.rail.open_inspector(idx);
                None
            }
            HitAction::CloseInspector => {
                self.rail.close_inspector();
                None
            }
            HitAction::RailPauseToggle => self.handle_rail_key(UiKey::Char('p')),
            HitAction::RailCycleModel => self.handle_rail_key(UiKey::Char('m')),
            HitAction::RailVerify => self.handle_rail_key(UiKey::Char('v')),
            HitAction::RailKill => self.handle_rail_key(UiKey::Char('x')),
            HitAction::CloseOverlay => {
                if self.palette.is_some() {
                    self.palette_dismissed = true;
                }
                self.help = false;
                self.modal = None;
                self.palette = None;
                self.file_picker = None;
                None
            }
            HitAction::FocusComposer => {
                self.focus = Focus::Composer;
                None
            }
            HitAction::Noop => None,
        }
    }

    pub(crate) fn user_prompts(&self) -> impl DoubleEndedIterator<Item = &str> {
        self.items.iter().filter_map(|item| match item {
            Item::User { text } => Some(text.as_str()),
            _ => None,
        })
    }

    // The transcript is capped at MAX_ITEMS. Match its visible suffix to the branch.
    pub(crate) fn visible_turn(&self, index: usize) -> Option<&TurnView> {
        let offset = self.turns.len().checked_sub(self.user_prompts().count())?;
        self.turns.get(offset + index)
    }

    fn stage_prompt(&mut self, text: &str) {
        if !self.input.text.is_empty() {
            self.input.text.push_str("\n\n");
        }
        self.input.text.push_str(text);
        self.input.cursor = self.input.text.chars().count();
        self.history_index = None;
        self.focus = Focus::Composer;
        self.palette = None;
        self.file_picker = None;
    }

    /// Handle a key; returns the side effect the runner must dispatch.
    pub fn handle_key(&mut self, key: UiKey) -> Option<Effect> {
        let confirm_cancel = self.cancel_pending();
        self.cancel_deadline = None;
        if key == UiKey::CtrlC {
            if self.modal.take().is_some() {
                return None;
            }
            if self.busy {
                // Busy clears on the driver's terminal Done/Error/Status,
                // never optimistically here.
                return Some(Effect::Cancel);
            }
            if self.ctrl_c_ticks > 0 {
                self.should_quit = true;
                return Some(Effect::Quit);
            }
            if !self.input.is_empty() {
                self.input.clear();
                self.palette = None;
                self.file_picker = None;
            }
            self.ctrl_c_ticks = 35;
            return None;
        }
        self.ctrl_c_ticks = 0;

        if key == UiKey::Esc {
            // First priority: an open modal/help/picker is closed by Esc
            // alone — it must not also cancel a running turn.
            if self.modal.is_some() {
                return self.handle_modal_key(key);
            }
            if self.help {
                self.help = false;
                return None;
            }
            if self.palette.take().is_some() {
                self.palette_dismissed = true;
                return None;
            }
            if self.file_picker.take().is_some() {
                return None;
            }
            if self.busy {
                if confirm_cancel {
                    return Some(Effect::Cancel);
                }
                self.cancel_deadline =
                    Some(std::time::Instant::now() + std::time::Duration::from_secs(2));
                return None;
            }
            // Otherwise fall through (rail/composer Esc handling below).
        }
        if self.modal.is_some() {
            return self.handle_modal_key(key);
        }
        if key == UiKey::F1 {
            self.help = !self.help;
            return None;
        }
        if self.help {
            if matches!(key, UiKey::Esc | UiKey::Enter) {
                self.help = false;
            }
            return None;
        }
        if key == UiKey::CtrlEnd {
            return self.handle_hit(HitAction::JumpLatest);
        }
        if key == UiKey::F4 {
            let index = self.user_prompts().count().checked_sub(1)?;
            return self.handle_hit(HitAction::OpenMessageActions(index));
        }
        if key == UiKey::F3 {
            return self.handle_hit(HitAction::PickRoute);
        }
        if key == UiKey::BackTab {
            return self.handle_hit(HitAction::ToggleMode);
        }
        if key == UiKey::CtrlM {
            return self.open_model_picker();
        }
        if key == UiKey::CtrlR {
            return self.open_session_picker();
        }
        if key == UiKey::ScrollUp {
            if self.palette.is_some() {
                self.move_palette(-1);
            } else if self.file_picker.is_some() {
                self.move_file_picker(-1);
            } else {
                self.scroll = self.scroll.saturating_add(3);
            }
            return None;
        }
        if key == UiKey::ScrollDown {
            if self.palette.is_some() {
                self.move_palette(1);
            } else if self.file_picker.is_some() {
                self.move_file_picker(1);
            } else {
                self.scroll = self.scroll.saturating_sub(3);
            }
            return None;
        }
        if matches!(key, UiKey::CtrlB | UiKey::F2) {
            self.rail.visible = !self.rail.visible;
            if !self.rail.visible {
                self.focus = Focus::Composer;
                self.rail.inspector = false;
            }
            return None;
        }
        if key == UiKey::CtrlO {
            self.verbose = !self.verbose;
            self.set_toast(
                NoticeLevel::Info,
                if self.verbose {
                    "Verbose diffs: ON"
                } else {
                    "Verbose diffs: OFF"
                },
            );
            return None;
        }

        match self.focus {
            Focus::Rail => self.handle_rail_key(key),
            Focus::Composer => self.handle_composer_key(key),
        }
    }

    fn handle_modal_key(&mut self, key: UiKey) -> Option<Effect> {
        let modal = self.modal.take()?;
        match modal {
            Modal::RoutePicker { mut selected } => {
                let len = myriad_core::routing::CHOICES.len();
                match key {
                    UiKey::Esc | UiKey::F3 => return None,
                    UiKey::Up | UiKey::ScrollUp | UiKey::BackTab => {
                        selected = (selected + len - 1) % len
                    }
                    UiKey::Down | UiKey::ScrollDown | UiKey::Tab => selected = (selected + 1) % len,
                    UiKey::Enter => return self.handle_hit(HitAction::ChooseRoute(selected)),
                    _ => {}
                }
                self.modal = Some(Modal::RoutePicker { selected });
                None
            }
            Modal::ModelPicker {
                mut query,
                mut selected,
                mut target,
                mut effort_index,
            } => match key {
                UiKey::Esc => None,
                UiKey::Tab => {
                    target = target.next();
                    let (next_selected, next_effort) =
                        self.picker_selection_for(target, &query, selected);
                    self.modal = Some(Modal::ModelPicker {
                        query,
                        selected: next_selected,
                        target,
                        effort_index: next_effort,
                    });
                    None
                }
                UiKey::Right => {
                    let levels = self.picker_effort_levels(&query, selected);
                    let len = levels.len().max(1);
                    effort_index = (effort_index.min(len - 1) + 1) % len;
                    self.modal = Some(Modal::ModelPicker {
                        query,
                        selected,
                        target,
                        effort_index,
                    });
                    None
                }
                UiKey::Left => {
                    let levels = self.picker_effort_levels(&query, selected);
                    let len = levels.len().max(1);
                    effort_index = (effort_index.min(len - 1) + len - 1) % len;
                    self.modal = Some(Modal::ModelPicker {
                        query,
                        selected,
                        target,
                        effort_index,
                    });
                    None
                }
                UiKey::Enter => {
                    self.modal = Some(Modal::ModelPicker {
                        query: query.clone(),
                        selected,
                        target,
                        effort_index,
                    });
                    let matches = self.model_picker_matches();
                    let picked = matches.get(selected).cloned();
                    let effort = self
                        .picker_effort_levels(&query, selected)
                        .get(effort_index)
                        .cloned()
                        .unwrap_or_else(|| DEFAULT_EFFORT.to_string());
                    self.modal = None;
                    picked.map(|id| {
                        let effort = (effort != DEFAULT_EFFORT).then_some(effort);
                        match target {
                            PickerTarget::Active => Effect::SelectModel { model: id, effort },
                            PickerTarget::Planner => Effect::SelectOrchModel {
                                role: "planner".into(),
                                model: id,
                                effort,
                            },
                            PickerTarget::Executor => Effect::SelectOrchModel {
                                role: "executor".into(),
                                model: id,
                                effort,
                            },
                        }
                    })
                }
                UiKey::Up | UiKey::ScrollUp => {
                    let old_selected = selected;
                    let previous_levels = self.picker_effort_levels(&query, selected);
                    let len = self.model_picker_matches_for(&query).len();
                    if len > 0 {
                        selected = (selected as isize - 1).rem_euclid(len as isize) as usize;
                    }
                    effort_index = self.switch_picker_effort(
                        target,
                        (&query, old_selected),
                        (&query, selected),
                        effort_index,
                        &previous_levels,
                    );
                    self.modal = Some(Modal::ModelPicker {
                        query,
                        selected,
                        target,
                        effort_index,
                    });
                    None
                }
                UiKey::Down | UiKey::ScrollDown => {
                    let old_selected = selected;
                    let previous_levels = self.picker_effort_levels(&query, selected);
                    let len = self.model_picker_matches_for(&query).len();
                    if len > 0 {
                        selected = (selected + 1) % len;
                    }
                    effort_index = self.switch_picker_effort(
                        target,
                        (&query, old_selected),
                        (&query, selected),
                        effort_index,
                        &previous_levels,
                    );
                    self.modal = Some(Modal::ModelPicker {
                        query,
                        selected,
                        target,
                        effort_index,
                    });
                    None
                }
                UiKey::Backspace => {
                    let old_query = query.clone();
                    let old_selected = selected;
                    let previous_levels = self.picker_effort_levels(&query, selected);
                    query.pop();
                    selected = 0;
                    effort_index = self.switch_picker_effort(
                        target,
                        (&old_query, old_selected),
                        (&query, selected),
                        effort_index,
                        &previous_levels,
                    );
                    self.modal = Some(Modal::ModelPicker {
                        query,
                        selected,
                        target,
                        effort_index,
                    });
                    None
                }
                UiKey::CtrlU => {
                    let old_query = query.clone();
                    let old_selected = selected;
                    let previous_levels = self.picker_effort_levels(&query, selected);
                    query = String::new();
                    selected = 0;
                    effort_index = self.switch_picker_effort(
                        target,
                        (&old_query, old_selected),
                        (&query, selected),
                        effort_index,
                        &previous_levels,
                    );
                    self.modal = Some(Modal::ModelPicker {
                        query,
                        selected,
                        target,
                        effort_index,
                    });
                    None
                }
                UiKey::Char(ch) => {
                    let old_query = query.clone();
                    let old_selected = selected;
                    let previous_levels = self.picker_effort_levels(&query, selected);
                    query.push(ch);
                    selected = 0;
                    effort_index = self.switch_picker_effort(
                        target,
                        (&old_query, old_selected),
                        (&query, selected),
                        effort_index,
                        &previous_levels,
                    );
                    self.modal = Some(Modal::ModelPicker {
                        query,
                        selected,
                        target,
                        effort_index,
                    });
                    None
                }
                _ => {
                    self.modal = Some(Modal::ModelPicker {
                        query,
                        selected,
                        target,
                        effort_index,
                    });
                    None
                }
            },
            Modal::Login {
                mut provider_index,
                key: mut api_key,
            } => match key {
                UiKey::Esc => None,
                UiKey::Tab | UiKey::Right | UiKey::Down | UiKey::ScrollDown => {
                    provider_index = (provider_index + 1) % LOGIN_PROVIDERS.len();
                    self.modal = Some(Modal::Login {
                        provider_index,
                        key: api_key,
                    });
                    None
                }
                UiKey::Left | UiKey::Up | UiKey::ScrollUp => {
                    provider_index =
                        (provider_index + LOGIN_PROVIDERS.len() - 1) % LOGIN_PROVIDERS.len();
                    self.modal = Some(Modal::Login {
                        provider_index,
                        key: api_key,
                    });
                    None
                }
                UiKey::Enter => {
                    let trimmed = api_key.trim().to_string();
                    if trimmed.is_empty() {
                        self.modal = Some(Modal::Login {
                            provider_index,
                            key: api_key,
                        });
                        return None;
                    }
                    Some(Effect::Login {
                        provider: LOGIN_PROVIDERS[provider_index].to_string(),
                        key: trimmed,
                    })
                }
                UiKey::Backspace => {
                    api_key.pop();
                    self.modal = Some(Modal::Login {
                        provider_index,
                        key: api_key,
                    });
                    None
                }
                UiKey::CtrlU => {
                    self.modal = Some(Modal::Login {
                        provider_index,
                        key: String::new(),
                    });
                    None
                }
                UiKey::Char(ch) => {
                    api_key.push(ch);
                    self.modal = Some(Modal::Login {
                        provider_index,
                        key: api_key,
                    });
                    None
                }
                _ => {
                    self.modal = Some(Modal::Login {
                        provider_index,
                        key: api_key,
                    });
                    None
                }
            },
            Modal::SessionPicker {
                mut query,
                mut selected,
            } => match key {
                UiKey::Esc => None,
                UiKey::CtrlN => Some(Effect::NewSession),
                UiKey::Enter => {
                    self.modal = Some(Modal::SessionPicker {
                        query: query.clone(),
                        selected,
                    });
                    let picked = self.filtered_sessions().get(selected).map(|s| s.id.clone());
                    self.modal = None;
                    picked.map(Effect::ResumeSession)
                }
                UiKey::Delete | UiKey::CtrlD => {
                    self.modal = Some(Modal::SessionPicker {
                        query: query.clone(),
                        selected,
                    });
                    self.filtered_sessions()
                        .get(selected)
                        .map(|s| Effect::DeleteSession(s.id.clone()))
                }
                UiKey::Up | UiKey::ScrollUp => {
                    self.modal = Some(Modal::SessionPicker {
                        query: query.clone(),
                        selected,
                    });
                    let len = self.filtered_sessions().len();
                    if len > 0 {
                        selected = (selected as isize - 1).rem_euclid(len as isize) as usize;
                    }
                    self.modal = Some(Modal::SessionPicker { query, selected });
                    None
                }
                UiKey::Down | UiKey::ScrollDown => {
                    self.modal = Some(Modal::SessionPicker {
                        query: query.clone(),
                        selected,
                    });
                    let len = self.filtered_sessions().len();
                    if len > 0 {
                        selected = (selected + 1) % len;
                    }
                    self.modal = Some(Modal::SessionPicker { query, selected });
                    None
                }
                UiKey::Backspace => {
                    query.pop();
                    self.modal = Some(Modal::SessionPicker { query, selected: 0 });
                    None
                }
                UiKey::CtrlU => {
                    self.modal = Some(Modal::SessionPicker {
                        query: String::new(),
                        selected: 0,
                    });
                    None
                }
                UiKey::Char(ch) => {
                    query.push(ch);
                    self.modal = Some(Modal::SessionPicker { query, selected: 0 });
                    None
                }
                _ => {
                    self.modal = Some(Modal::SessionPicker { query, selected });
                    None
                }
            },
            Modal::TurnPicker {
                mode,
                mut query,
                mut selected,
            } => match key {
                UiKey::Esc => None,
                UiKey::CtrlF if mode == TurnPickerMode::Fork => Some(Effect::ForkClone(None)),
                UiKey::Enter => {
                    self.modal = Some(Modal::TurnPicker {
                        mode,
                        query: query.clone(),
                        selected,
                    });
                    let picked = self
                        .filtered_turns()
                        .get(selected)
                        .map(|t| t.node_id.clone());
                    self.modal = None;
                    picked.map(|node_id| match mode {
                        TurnPickerMode::Fork => Effect::ForkClone(Some(node_id)),
                        TurnPickerMode::Revert => Effect::RevertTo(node_id),
                    })
                }
                UiKey::Up | UiKey::ScrollUp => {
                    self.modal = Some(Modal::TurnPicker {
                        mode,
                        query: query.clone(),
                        selected,
                    });
                    let len = self.filtered_turns().len();
                    if len > 0 {
                        selected = (selected as isize - 1).rem_euclid(len as isize) as usize;
                    }
                    self.modal = Some(Modal::TurnPicker {
                        mode,
                        query,
                        selected,
                    });
                    None
                }
                UiKey::Down | UiKey::ScrollDown => {
                    self.modal = Some(Modal::TurnPicker {
                        mode,
                        query: query.clone(),
                        selected,
                    });
                    let len = self.filtered_turns().len();
                    if len > 0 {
                        selected = (selected + 1) % len;
                    }
                    self.modal = Some(Modal::TurnPicker {
                        mode,
                        query,
                        selected,
                    });
                    None
                }
                UiKey::Backspace => {
                    query.pop();
                    self.modal = Some(Modal::TurnPicker {
                        mode,
                        query,
                        selected: 0,
                    });
                    None
                }
                UiKey::CtrlU => {
                    self.modal = Some(Modal::TurnPicker {
                        mode,
                        query: String::new(),
                        selected: 0,
                    });
                    None
                }
                UiKey::Char(ch) => {
                    query.push(ch);
                    self.modal = Some(Modal::TurnPicker {
                        mode,
                        query,
                        selected: 0,
                    });
                    None
                }
                _ => {
                    self.modal = Some(Modal::TurnPicker {
                        mode,
                        query,
                        selected,
                    });
                    None
                }
            },
            Modal::MessageActions {
                turn_index,
                mut selected,
            } => match key {
                UiKey::Esc => None,
                UiKey::Up
                | UiKey::ScrollUp
                | UiKey::Down
                | UiKey::ScrollDown
                | UiKey::Tab
                | UiKey::BackTab => {
                    let count = if self
                        .visible_turn(turn_index)
                        .is_some_and(|t| t.context.suggestion.is_some())
                    {
                        5
                    } else {
                        4
                    };
                    let back = matches!(key, UiKey::Up | UiKey::ScrollUp | UiKey::BackTab);
                    selected = (selected + if back { count - 1 } else { 1 }) % count;
                    self.modal = Some(Modal::MessageActions {
                        turn_index,
                        selected,
                    });
                    None
                }
                UiKey::Enter => {
                    if selected == 2 {
                        let prompt = self.user_prompts().nth(turn_index)?.to_owned();
                        self.stage_prompt(&prompt);
                        return None;
                    }
                    let Some(turn) = self.visible_turn(turn_index).cloned() else {
                        self.set_toast(
                            NoticeLevel::Info,
                            "Turn unavailable. Reopen actions to refresh.",
                        );
                        return None;
                    };
                    match selected {
                        0 => Some(Effect::ForkClone(Some(
                            turn.reply_node_id.unwrap_or(turn.node_id),
                        ))),
                        1 => Some(Effect::RevertTo(turn.node_id)),
                        3 => Some(Effect::RetryInFork(turn.node_id)),
                        _ => {
                            let (_, prompt) = turn.context.suggestion?;
                            self.stage_prompt(&prompt);
                            None
                        }
                    }
                }
                _ => {
                    self.modal = Some(Modal::MessageActions {
                        turn_index,
                        selected,
                    });
                    None
                }
            },
        }
    }

    fn handle_composer_key(&mut self, key: UiKey) -> Option<Effect> {
        match key {
            UiKey::Char(ch) => {
                self.input.insert(&ch.to_string());
                self.palette_dismissed = false;
                self.refresh_palette();
                None
            }
            UiKey::ShiftEnter => {
                self.input.insert("\n");
                self.refresh_palette();
                None
            }
            UiKey::Enter => self.submit(),
            UiKey::Backspace => {
                self.input.backspace();
                self.refresh_palette();
                None
            }
            UiKey::Delete => {
                self.input.delete();
                self.refresh_palette();
                None
            }
            UiKey::Left => {
                self.input.move_left();
                self.refresh_palette();
                None
            }
            UiKey::Right => {
                self.input.move_right();
                self.refresh_palette();
                None
            }
            UiKey::Home => {
                self.input.move_home();
                None
            }
            UiKey::End => {
                self.input.move_end();
                None
            }
            UiKey::CtrlU => {
                self.input.clear();
                self.refresh_palette();
                None
            }
            UiKey::CtrlW => {
                self.input.delete_word();
                self.refresh_palette();
                None
            }
            UiKey::Up => {
                if self.palette.is_some() {
                    self.move_palette(-1);
                    None
                } else if self.file_picker.is_some() {
                    self.move_file_picker(-1);
                    None
                } else {
                    self.recall_history(true);
                    None
                }
            }
            UiKey::Down => {
                if self.palette.is_some() {
                    self.move_palette(1);
                    None
                } else if self.file_picker.is_some() {
                    self.move_file_picker(1);
                    None
                } else {
                    self.recall_history(false);
                    None
                }
            }
            UiKey::Tab => {
                if self.palette.is_some() && !self.palette_matches().is_empty() {
                    self.complete_palette();
                    self.refresh_palette();
                    None
                } else if self.file_picker.is_some() && self.complete_file_picker() {
                    None
                } else if self.rail.visible {
                    self.focus = Focus::Rail;
                    None
                } else {
                    if self.agents.len() <= 1 {
                        self.set_toast(
                            NoticeLevel::Warn,
                            "Only 1 agent (build) — add .myriad/agents/*.md to A/B switch",
                        );
                    }
                    Some(Effect::CycleAgent)
                }
            }
            UiKey::PageUp => {
                self.scroll = self.scroll.saturating_add(10);
                None
            }
            UiKey::PageDown => {
                self.scroll = self.scroll.saturating_sub(10);
                None
            }
            _ => None,
        }
    }

    fn move_file_picker(&mut self, delta: isize) {
        let matches = self.file_picker_matches().len();
        let Some(picker) = self.file_picker.as_mut() else {
            return;
        };
        if matches == 0 {
            return;
        }
        let next = picker.selected as isize + delta;
        picker.selected = next.rem_euclid(matches as isize) as usize;
    }

    fn move_palette(&mut self, delta: isize) {
        let matches = self.palette_matches().len();
        let Some(palette) = self.palette.as_mut() else {
            return;
        };
        if matches == 0 {
            return;
        }
        let next = palette.selected as isize + delta;
        palette.selected = next.rem_euclid(matches as isize) as usize;
    }

    fn handle_rail_key(&mut self, key: UiKey) -> Option<Effect> {
        match key {
            UiKey::Char('j') | UiKey::Down => {
                self.rail.select_next();
                None
            }
            UiKey::Char('k') | UiKey::Up => {
                self.rail.select_prev();
                None
            }
            UiKey::Enter | UiKey::Char('l') => {
                if self.rail.inspector {
                    self.rail.close_inspector();
                } else {
                    self.rail.open_inspector(self.rail.selected);
                }
                None
            }
            UiKey::PageUp | UiKey::Char('[') => {
                if self.rail.inspector {
                    self.rail.scroll_log(3);
                } else {
                    self.rail.scroll_board(3);
                }
                None
            }
            UiKey::PageDown | UiKey::Char(']') => {
                if self.rail.inspector {
                    self.rail.scroll_log(-3);
                } else {
                    self.rail.scroll_board(-3);
                }
                None
            }
            UiKey::Char('s') => {
                let instruction = self.input.take();
                let worker = self.rail.selected_worker()?.id.clone();
                (!instruction.trim().is_empty()).then_some(Effect::Steer {
                    worker,
                    instruction,
                })
            }
            UiKey::Char('p') => {
                let worker = self.rail.selected_worker_mut()?;
                worker.paused = !worker.paused;
                let id = worker.id.clone();
                Some(if worker.paused {
                    Effect::Pause { worker: id }
                } else {
                    Effect::Resume { worker: id }
                })
            }
            UiKey::Char('m') => {
                let worker = self.rail.selected_worker_mut()?;
                if worker.models.is_empty() {
                    return None;
                }
                worker.model_index = (worker.model_index + 1) % worker.models.len();
                worker.model = worker.models[worker.model_index].clone();
                Some(Effect::SwitchModel {
                    worker: worker.id.clone(),
                    model: worker.model.clone(),
                })
            }
            UiKey::Char('v') => Some(Effect::Verify {
                worker: self.rail.selected_worker()?.id.clone(),
            }),
            UiKey::Char('x') => Some(Effect::Kill {
                worker: self.rail.selected_worker()?.id.clone(),
            }),
            UiKey::Char('n') => {
                let title = self.input.take();
                (!title.trim().is_empty()).then_some(Effect::SwarmTask(title))
            }
            UiKey::Esc | UiKey::Char('h') | UiKey::Tab => {
                if self.rail.inspector && key != UiKey::Tab {
                    self.rail.inspector = false;
                } else {
                    self.focus = Focus::Composer;
                }
                None
            }
            _ => None,
        }
    }
}

/// Fallback context-window limits when `/models` does not advertise `limit.context`.
pub fn default_context_limit(model: &str) -> Option<u64> {
    let lower = model.to_ascii_lowercase();
    if lower.is_empty() || lower == "unconfigured" {
        return None;
    }
    if lower.contains("gemini-2.5") || lower.contains("gpt-4.1") {
        Some(1_000_000)
    } else if lower.contains("claude-")
        || lower.contains("gpt-5")
        || lower.starts_with("o3")
        || lower.starts_with("o4")
    {
        Some(200_000)
    } else if lower.contains("deepseek")
        || lower.contains("qwen")
        || lower.contains("glm")
        || lower.contains("kimi")
        || lower.contains("minimax")
    {
        Some(128_000)
    } else {
        None
    }
}

fn collect_workspace_files(
    root: &std::path::Path,
    dir: &std::path::Path,
    out: &mut Vec<String>,
    limit: usize,
) {
    if out.len() >= limit {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= limit {
            break;
        }
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || name == "target" || name == "node_modules" {
            continue;
        }
        if path.is_dir() {
            collect_workspace_files(root, &path, out, limit);
        } else if let Ok(rel) = path.strip_prefix(root) {
            out.push(rel.to_string_lossy().into_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> App {
        App::new("/tmp/ws", "model-a")
    }

    #[test]
    fn route_picker_preserves_multiline_drafts() {
        let mut draft = app();
        draft.input.insert("重构\n接口");
        draft.handle_key(UiKey::F3);
        draft.handle_key(UiKey::Down);
        draft.handle_key(UiKey::Enter);
        assert_eq!(draft.next_route, Some(1));
        assert_eq!(draft.input.text, "重构\n接口");
        draft.input.insert("!");
        draft.handle_hit(HitAction::PickRoute);
        draft.handle_key(UiKey::Esc);
        assert_eq!(draft.next_route, Some(1));
        assert_eq!(draft.input.text, "重构\n接口!");
    }

    fn snapshot(input: u64, output: u64, elapsed_ms: u64) -> TurnEvent {
        TurnEvent::Usage {
            input_tokens: input,
            output_tokens: output,
            elapsed_ms,
            cache_read_tokens: input / 2,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
        }
    }

    fn done(model: &str) -> TurnEvent {
        TurnEvent::Done {
            stop_reason: "end_turn".into(),
            model: Some(model.into()),
            reasoning_effort: Some("3".into()),
        }
    }

    fn child(id: &str, event: TurnEvent) -> UiEvent {
        UiEvent::Turn(TurnEvent::Subagent {
            id: id.into(),
            role: "scout".into(),
            event: Box::new(event),
        })
    }

    #[test]
    fn cumulative_rounds_label_only_new_text_and_count_deltas() {
        let mut app = app();
        app.ingest(UiEvent::Turn(TurnEvent::Text {
            text: "first".into(),
        }));
        app.ingest(UiEvent::Turn(snapshot(20, 6, 2000)));
        assert!(
            matches!(&app.items[0], Item::Assistant { footer: Some(f), .. }
            if f == "model-a · 3.0 tok/s · cache 50%")
        );
        app.ingest(UiEvent::Turn(TurnEvent::Text {
            text: "second".into(),
        }));
        app.ingest(UiEvent::Turn(snapshot(50, 16, 3000)));
        app.ingest(UiEvent::Turn(snapshot(50, 16, 3000)));
        app.ingest(UiEvent::Turn(done("actual")));
        assert_eq!(app.context_used, 30);
        assert_eq!(app.tokens_used, 66);
        assert!(
            matches!(&app.items[0], Item::Assistant { footer: Some(f), .. }
            if f == "actual (3) · 3.0 tok/s · cache 50%")
        );
        assert!(
            matches!(&app.items[1], Item::Assistant { footer: Some(f), .. }
            if f == "actual (3) · 10.0 tok/s · cache 50%")
        );
        let previous = app.items.clone();
        app.ingest(UiEvent::Turn(snapshot(8, 1, 500)));
        app.ingest(UiEvent::Turn(done("no-text")));
        assert_eq!(app.items, previous);
        assert_eq!(app.tokens_used, 75);
    }

    #[test]
    fn child_snapshots_and_completion_are_isolated_from_parent() {
        let mut app = app();
        app.busy = true;
        app.ingest(UiEvent::Turn(TurnEvent::Text {
            text: "main".into(),
        }));
        app.ingest(UiEvent::Turn(snapshot(20, 5, 1000)));
        app.ingest(child(
            "c",
            TurnEvent::Text {
                text: "child".into(),
            },
        ));
        app.ingest(child("c", snapshot(40, 8, 1000)));
        app.ingest(child("c", done("small")));
        assert!(app.busy);
        assert_eq!(app.context_used, 20);
        assert_eq!(app.tokens_used, 73);
        let Item::Subagent { model, items, .. } = &app.items[1] else {
            panic!()
        };
        assert_eq!(model.as_deref(), Some("small (3)"));
        assert!(matches!(&items[0], Item::Assistant { footer: Some(f), .. }
            if f == "small (3) · 8.0 tok/s · cache 50%"));
        app.ingest(UiEvent::Turn(done("large")));
        assert!(
            matches!(&app.items[0], Item::Assistant { footer: Some(f), .. }
            if f == "large (3) · 5.0 tok/s · cache 50%")
        );
    }

    #[test]
    fn late_child_events_stay_with_their_parent_session() {
        let mut app = app();
        app.session_id = "new".into();
        let before = app.items.len();
        for parent in ["old", "new"] {
            app.ingest(UiEvent::BackgroundTurn {
                parent: parent.into(),
                event: TurnEvent::Subagent {
                    id: "worker".into(),
                    role: "general".into(),
                    event: Box::new(TurnEvent::Text {
                        text: parent.into(),
                    }),
                },
            });
            assert_eq!(app.items.len(), before + usize::from(parent == "new"));
        }
    }

    #[test]
    fn child_view_unwraps_only_its_events_and_restores_parent_context() {
        let mut app = app();
        app.context_used = 321;
        app.model_context_limits.insert("small".into(), 8000);
        app.ingest(UiEvent::SessionLoaded {
            id: "c".into(),
            parent_id: Some("parent".into()),
            title: String::new(),
            items: vec![
                TranscriptItem::Assistant {
                    text: "history".into(),
                },
                TranscriptItem::Notification {
                    text: "notice".into(),
                },
                TranscriptItem::TurnFooter {
                    text: "older".into(),
                },
            ],
        });
        app.ingest(UiEvent::ContextUsed(42));
        assert_eq!(app.visible_context(), (42, None));
        assert_eq!(app.context_used, 321);
        app.ingest(UiEvent::Turn(TurnEvent::Text {
            text: "parent".into(),
        }));
        app.ingest(child(
            "other",
            TurnEvent::Text {
                text: "other".into(),
            },
        ));
        app.ingest(child(
            "c",
            TurnEvent::Text {
                text: "follow-up".into(),
            },
        ));
        app.ingest(child("c", snapshot(80, 4, 2000)));
        app.ingest(child("c", done("small")));
        assert_eq!(app.items.len(), 3);
        assert!(matches!(&app.items[0], Item::Assistant { footer: Some(f), .. } if f == "older"));
        assert!(
            matches!(&app.items[2], Item::Assistant { text, footer: Some(f) }
            if text == "follow-up" && f == "small (3) · 2.0 tok/s · cache 50%")
        );
        assert_eq!(app.visible_context(), (80, Some(8000)));
        assert_eq!(app.handle_hit(HitAction::OpenMessageActions(0)), None);
        app.ingest(UiEvent::SessionLoaded {
            id: "parent".into(),
            parent_id: None,
            title: String::new(),
            items: vec![],
        });
        assert_eq!(app.visible_context().0, 321);
    }

    #[test]
    fn first_catalog_arrival_restores_planner_instead_of_active_fallback() {
        let mut app = app();
        app.orch_planner = "model-b".into();
        app.orch_planner_effort = Some("high".into());
        assert_eq!(
            app.open_model_picker_for(PickerTarget::Planner),
            Some(Effect::RequestModels)
        );
        app.ingest(UiEvent::Catalog {
            models: vec![
                ModelInfo::new("model-a"),
                ModelInfo::new("model-b").with_reasoning_efforts(["low", "high"]),
            ],
        });
        assert_eq!(
            app.handle_key(UiKey::Enter),
            Some(Effect::SelectOrchModel {
                role: "planner".into(),
                model: "model-b".into(),
                effort: Some("high".into()),
            })
        );
    }

    #[test]
    fn escape_confirmation_expires_and_never_crosses_turns_or_edits() {
        let mut app = app();
        app.busy = true;
        assert_eq!(app.handle_key(UiKey::Esc), None);
        assert!(app.cancel_pending());
        app.cancel_deadline = Some(std::time::Instant::now());
        assert_eq!(app.handle_key(UiKey::Esc), None);
        app.handle_key(UiKey::Char('x'));
        assert_eq!(app.handle_key(UiKey::Esc), None);
        app.ingest(UiEvent::Turn(done("first")));
        app.busy = true;
        assert_eq!(app.handle_key(UiKey::Esc), None);
        assert_eq!(app.handle_key(UiKey::Esc), Some(Effect::Cancel));
        assert!(app.busy && !app.cancel_pending());
    }

    #[test]
    fn mouse_target_and_catalog_refresh_preserve_model_and_numeric_effort_by_name() {
        let mut app = app();
        app.orch_planner = "model-b".into();
        app.orch_planner_effort = Some("3".into());
        app.set_model_catalog(vec![
            ModelInfo::new("model-a"),
            ModelInfo::new("provider/model-b").with_reasoning_efforts(["1", "3"]),
        ]);
        app.open_model_picker();
        app.handle_hit(HitAction::SetPickerTarget(PickerTarget::Planner));
        app.set_model_catalog(vec![
            ModelInfo::new("provider/model-b").with_reasoning_efforts(["3", "1"]),
            ModelInfo::new("model-a"),
        ]);
        assert_eq!(
            app.handle_key(UiKey::Enter),
            Some(Effect::SelectOrchModel {
                role: "planner".into(),
                model: "provider/model-b".into(),
                effort: Some("3".into())
            })
        );
    }

    #[test]
    fn input_edits_at_the_cursor() {
        let mut input = Input::default();
        input.insert("hello");
        input.move_left();
        input.insert("X");
        assert_eq!(input.text, "hellXo");
        input.backspace();
        assert_eq!(input.text, "hello");
        input.move_end();
        input.delete_word();
        assert_eq!(input.text, "");
        input.insert("a\nb");
        assert_eq!(input.line_count(), 2);
        input.move_home();
        assert_eq!(input.cursor, 2);
    }

    #[test]
    fn stream_error_stops_tools_but_retains_partial_output() {
        let mut app = app();
        app.ingest(UiEvent::Turn(TurnEvent::ToolStarted {
            id: "a".into(),
            name: "Read".into(),
            summary: "Read(a)".into(),
            arguments: serde_json::json!({}),
        }));
        app.ingest(UiEvent::Turn(TurnEvent::ToolOutput {
            id: "a".into(),
            chunk: "partial".into(),
        }));
        app.ingest(UiEvent::Turn(TurnEvent::Error {
            message: "disconnected".into(),
        }));
        assert!(
            matches!(&app.items[0],Item::Tool{state:ToolState::Stopped,preview,..} if preview=="partial")
        );
        assert!(!app.busy);
    }

    #[test]
    fn streams_text_thinking_and_tool_lifecycle() {
        let mut app = app();
        app.ingest(UiEvent::Status {
            mode: None,
            model: None,
            effort: None,
            provider: None,
            busy: Some(true),
        });
        app.ingest(UiEvent::Turn(TurnEvent::Thinking { text: "hm".into() }));
        app.ingest(UiEvent::Turn(TurnEvent::Thinking { text: "m".into() }));
        app.ingest(UiEvent::Turn(TurnEvent::ToolStarted {
            id: "c1".into(),
            name: "Read".into(),
            summary: "Read(a.rs)".into(),
            arguments: serde_json::json!({}),
        }));
        app.ingest(UiEvent::Turn(TurnEvent::ToolOutput {
            id: "c1".into(),
            chunk: "streaming line 1\n".into(),
        }));
        assert!(matches!(
            app.items.last(),
            Some(Item::Tool { preview, state: ToolState::Running, .. })
                if preview.contains("streaming line 1")
        ));
        app.ingest(UiEvent::Turn(TurnEvent::ToolFinished {
            id: "c1".into(),
            name: "Read".into(),
            summary: "Read(a.rs)".into(),
            is_error: false,
            preview: "1 line".into(),
            diff: None,
            bytes: 6,
        }));
        app.ingest(UiEvent::Turn(TurnEvent::Text {
            text: "done".into(),
        }));
        app.ingest(UiEvent::Turn(TurnEvent::Text { text: ".".into() }));
        app.ingest(UiEvent::Turn(TurnEvent::Done {
            stop_reason: "end_turn".into(),
            model: None,
            reasoning_effort: None,
        }));

        assert!(matches!(&app.items[0], Item::Thinking { text, .. } if text == "hmm"));
        assert!(matches!(&app.items[1], Item::Tool { id, .. } if id == "c1"));
        assert!(matches!(&app.items[2], Item::Assistant { text, .. } if text == "done."));
        assert_eq!(app.items.len(), 3);
        assert!(!app.busy);
    }

    #[test]
    fn usage_accumulates_and_errors_stop_the_turn() {
        let mut app = app();
        app.busy = true;
        app.ingest(UiEvent::Turn(TurnEvent::Text { text: "hi".into() }));
        app.ingest(UiEvent::Turn(TurnEvent::Usage {
            input_tokens: 10,
            output_tokens: 5,
            cache_read_tokens: 6,
            cache_write_tokens: 2,
            reasoning_tokens: 0,
            elapsed_ms: 2000,
        }));
        app.ingest(UiEvent::Turn(TurnEvent::Done {
            stop_reason: "end_turn".into(),
            model: Some("test-model".into()),
            reasoning_effort: None,
        }));
        assert_eq!(
            app.items.first(),
            Some(&Item::Assistant {
                text: "hi".into(),
                footer: Some("test-model \u{00b7} 2.5 tok/s \u{00b7} cache 60%".into())
            })
        );
        app.ingest(UiEvent::Turn(TurnEvent::Error {
            message: "boom".into(),
        }));
        assert_eq!(app.tokens_used, 15);
        assert!(!app.busy);
        assert_eq!(
            app.items.last(),
            Some(&Item::Notice {
                level: NoticeLevel::Error,
                text: "boom".into()
            })
        );
    }

    #[test]
    fn palette_filters_and_completes() {
        let mut app = app();
        for ch in "/pl".chars() {
            app.handle_key(UiKey::Char(ch));
        }
        assert_eq!(app.palette_matches().len(), 1);
        assert_eq!(app.palette_matches()[0].label, "/plan");
        assert_eq!(app.handle_key(UiKey::Enter), None, "first Enter completes");
        assert_eq!(app.input.text, "/plan ");
        assert_eq!(
            app.handle_key(UiKey::Enter),
            Some(Effect::Submit("/plan ".into()))
        );
    }

    #[test]
    fn esc_dismisses_the_palette_until_retyped() {
        let mut app = app();
        app.handle_key(UiKey::Char('/'));
        assert!(app.palette.is_some());
        app.handle_key(UiKey::Esc);
        assert!(app.palette.is_none());
        app.handle_key(UiKey::Backspace);
        app.handle_key(UiKey::Char('/'));
        assert!(app.palette.is_some());
    }

    #[test]
    fn history_recall_restores_the_draft() {
        let mut app = app();
        app.input.insert("first");
        app.handle_key(UiKey::Enter);
        app.input.insert("second");
        app.handle_key(UiKey::Enter);
        app.input.insert("draft");
        app.handle_key(UiKey::Up);
        assert_eq!(app.input.text, "second");
        app.handle_key(UiKey::Up);
        assert_eq!(app.input.text, "first");
        app.handle_key(UiKey::Down);
        app.handle_key(UiKey::Down);
        assert_eq!(app.input.text, "draft");
    }

    #[test]
    fn rail_focus_drives_swarm_effects() {
        let mut app = app();
        app.rail.visible = true;
        app.rail
            .workers
            .push(WorkerView::new("a", "write a").with_models(vec!["m1".into(), "m2".into()]));
        app.rail.workers.push(WorkerView::new("b", "write b"));
        app.handle_key(UiKey::Tab);
        assert_eq!(app.focus, Focus::Rail);
        app.handle_key(UiKey::Char('j'));
        assert_eq!(app.rail.selected_worker().unwrap().id, "b");
        app.handle_key(UiKey::Char('k'));

        assert_eq!(
            app.handle_key(UiKey::Char('p')),
            Some(Effect::Pause { worker: "a".into() })
        );
        assert_eq!(
            app.handle_key(UiKey::Char('p')),
            Some(Effect::Resume { worker: "a".into() })
        );
        assert_eq!(
            app.handle_key(UiKey::Char('m')),
            Some(Effect::SwitchModel {
                worker: "a".into(),
                model: "m2".into()
            })
        );
        assert_eq!(
            app.handle_key(UiKey::Char('v')),
            Some(Effect::Verify { worker: "a".into() })
        );
        assert_eq!(
            app.handle_key(UiKey::Char('x')),
            Some(Effect::Kill { worker: "a".into() })
        );

        app.input.insert("focus on tests");
        assert_eq!(
            app.handle_key(UiKey::Char('s')),
            Some(Effect::Steer {
                worker: "a".into(),
                instruction: "focus on tests".into()
            })
        );
        assert!(app.input.text.is_empty());
    }

    #[test]
    fn composer_steers_the_inspected_worker() {
        let mut app = app();
        app.rail.visible = true;
        app.rail.workers.push(WorkerView::new("a", "write a"));
        app.rail.inspector = true;
        app.input.insert("also update the README");
        assert_eq!(
            app.handle_key(UiKey::Enter),
            Some(Effect::Steer {
                worker: "a".into(),
                instruction: "also update the README".into()
            })
        );
        app.input.insert("/mode");
        assert_eq!(
            app.handle_key(UiKey::Enter),
            Some(Effect::Submit("/mode".into())),
            "slash commands stay local to the session"
        );
    }

    #[test]
    fn swarm_command_routes_to_driver_and_rail_n_adds_task() {
        let mut app = app();
        app.input.insert("/swarm refactor parser");
        assert_eq!(
            app.handle_key(UiKey::Enter),
            Some(Effect::Submit("/swarm refactor parser".into()))
        );
        app.rail.visible = true;
        app.handle_key(UiKey::Tab);
        app.input.insert("quick task");
        assert_eq!(
            app.handle_key(UiKey::Char('n')),
            Some(Effect::SwarmTask("quick task".into()))
        );
    }

    #[test]
    fn board_events_create_and_update_rows() {
        let mut app = app();
        app.rail.ingest_board_event(&BoardEvent {
            seq: 1,
            kind: "task.added".into(),
            task_id: Some("a".into()),
            message: "write a".into(),
        });
        assert_eq!(app.rail.workers.len(), 1);
        assert_eq!(app.rail.workers[0].title, "write a");
        assert_eq!(app.rail.workers[0].status, WorkerStatus::Pending);

        app.rail.ingest_board_event(&BoardEvent {
            seq: 2,
            kind: "verify.merged".into(),
            task_id: Some("a".into()),
            message: "1 file".into(),
        });
        assert_eq!(app.rail.workers[0].status, WorkerStatus::Merged);
        assert_eq!(app.rail.board_cursor, 2);
        assert_eq!(app.rail.board.len(), 2);
    }

    #[test]
    fn seeds_rows_from_daemon_tasks() {
        let mut app = app();
        app.seed_tasks(&[Task {
            id: "a".into(),
            title: "write a".into(),
            deps: vec![],
            status: TaskStatus::Running,
            worker: Some("worker-a".into()),
            worktree: Some("/tmp/wt".into()),
        }]);
        assert_eq!(app.rail.workers[0].status, WorkerStatus::Running);
        assert_eq!(app.rail.workers[0].worktree.as_deref(), Some("/tmp/wt"));
    }

    #[test]
    fn ctrl_keys_toggle_rail_verbosity_and_quit() {
        let mut app = app();
        app.handle_key(UiKey::CtrlB);
        assert!(app.rail.visible);
        app.handle_key(UiKey::CtrlB);
        assert!(!app.rail.visible);
        app.handle_key(UiKey::CtrlO);
        assert!(app.verbose);
        app.handle_key(UiKey::F1);
        assert!(app.help);
        app.handle_key(UiKey::Char('x'));
        assert!(app.help, "help stays open");
        assert!(app.input.text.is_empty(), "help swallows input");
        app.handle_key(UiKey::Esc);
        assert!(!app.help);
        assert_eq!(app.handle_key(UiKey::CtrlC), None, "first Ctrl+C arms quit");
        assert!(app.ctrl_c_ticks > 0);
        assert!(!app.should_quit);
        assert_eq!(app.handle_key(UiKey::CtrlC), Some(Effect::Quit));
        assert!(app.should_quit);
    }

    #[test]
    fn paging_moves_the_scroll_offset() {
        let mut app = app();
        app.handle_key(UiKey::PageUp);
        app.handle_key(UiKey::PageUp);
        assert_eq!(app.scroll, 20);
        app.handle_key(UiKey::PageDown);
        assert_eq!(app.scroll, 10);
        app.handle_key(UiKey::ScrollUp);
        assert_eq!(app.scroll, 13);
        app.handle_key(UiKey::ScrollDown);
        assert_eq!(app.scroll, 10);
    }

    #[test]
    fn shift_tab_toggles_mode_and_esc_cancels_busy_turn() {
        let mut app = app();
        assert_eq!(app.handle_key(UiKey::BackTab), Some(Effect::ToggleMode));
        assert_eq!(app.handle_key(UiKey::Tab), Some(Effect::CycleAgent));
        app.busy = true;
        app.tick();
        assert_eq!(app.busy_ticks, 1);
        assert_eq!(app.handle_key(UiKey::Esc), None);
        assert_eq!(app.handle_key(UiKey::Esc), Some(Effect::Cancel));
        // No optimistic clear: busy survives until the driver's Done lands.
        assert!(app.busy);
        app.ingest(UiEvent::Turn(TurnEvent::Done {
            stop_reason: "interrupted".into(),
            model: None,
            reasoning_effort: None,
        }));
        assert!(!app.busy);
        assert_eq!(app.busy_ticks, 0);
    }

    #[test]
    fn esc_closes_modal_or_help_before_cancelling_a_busy_turn() {
        let mut app = app();
        app.set_model_catalog(vec![ModelInfo::new("m1")]);
        app.busy = true;
        app.handle_key(UiKey::CtrlM);
        assert!(matches!(app.modal, Some(Modal::ModelPicker { .. })));
        assert_eq!(
            app.handle_key(UiKey::Esc),
            None,
            "Esc only closes the modal"
        );
        assert!(app.modal.is_none());
        assert!(
            app.busy,
            "turn must not be cancelled while a modal was open"
        );

        app.help = true;
        assert_eq!(app.handle_key(UiKey::Esc), None);
        assert!(!app.help);
        assert!(app.busy);

        assert_eq!(app.handle_key(UiKey::Esc), None);
        assert_eq!(app.handle_key(UiKey::Esc), Some(Effect::Cancel));
        assert!(app.busy, "busy clears on Done/Error/Status, not on Esc");
    }

    #[test]
    fn subagent_live_events_group_nested_and_scope_tool_finish() {
        let mut app = app();
        // Parent tool with id "t1" is running.
        app.ingest(UiEvent::Turn(TurnEvent::ToolStarted {
            id: "t1".into(),
            name: "Subagent".into(),
            summary: "Subagent(x)".into(),
            arguments: serde_json::json!({}),
        }));
        app.ingest(UiEvent::Turn(TurnEvent::Subagent {
            id: "sub-1".into(),
            role: "scout".into(),
            event: Box::new(TurnEvent::Text {
                text: "child says hi".into(),
            }),
        }));
        app.ingest(UiEvent::Turn(TurnEvent::Subagent {
            id: "sub-1".into(),
            role: "scout".into(),
            event: Box::new(TurnEvent::ToolStarted {
                id: "t1".into(),
                name: "Read".into(),
                summary: "Read(a.rs)".into(),
                arguments: serde_json::json!({}),
            }),
        }));
        app.ingest(UiEvent::Turn(TurnEvent::Subagent {
            id: "sub-1".into(),
            role: "scout".into(),
            event: Box::new(TurnEvent::ToolFinished {
                id: "t1".into(),
                name: "Read".into(),
                summary: "Read(a.rs)".into(),
                is_error: false,
                preview: "contents".into(),
                diff: None,
                bytes: 8,
            }),
        }));
        app.ingest(UiEvent::Turn(TurnEvent::Done {
            stop_reason: "end_turn".into(),
            model: None,
            reasoning_effort: None,
        }));

        assert_eq!(app.items.len(), 2, "{:?}", app.items);
        assert!(
            matches!(
                &app.items[0],
                Item::Tool {
                    state: ToolState::Running,
                    ..
                }
            ),
            "parent tool must not be completed by the child's finish: {:?}",
            app.items[0]
        );
        match &app.items[1] {
            Item::Subagent { id, items, .. } => {
                assert_eq!(id, "sub-1");
                assert_eq!(items.len(), 2, "{items:?}");
                assert!(
                    matches!(&items[0], Item::Assistant { text, .. } if text == "child says hi")
                );
                assert!(
                    matches!(&items[1], Item::Tool { state: ToolState::Ok, preview, .. } if preview == "contents")
                );
            }
            other => panic!("expected subagent group, got {other:?}"),
        }
    }

    #[test]
    fn error_and_session_loaded_clear_answer_footer() {
        let mut app = app();
        app.ingest(UiEvent::Turn(TurnEvent::Text { text: "hi".into() }));
        app.ingest(UiEvent::Turn(TurnEvent::Usage {
            input_tokens: 10,
            output_tokens: 5,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
            elapsed_ms: 1000,
        }));
        assert_eq!(app.turn.metrics.len(), 1);
        app.ingest(UiEvent::Turn(TurnEvent::Error {
            message: "boom".into(),
        }));
        assert!(app.turn.metrics.is_empty());

        app.ingest(UiEvent::Turn(TurnEvent::Usage {
            input_tokens: 10,
            output_tokens: 5,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
            elapsed_ms: 1000,
        }));
        assert_eq!(app.turn.usage.output_tokens, 5);
        app.ingest(UiEvent::SessionLoaded {
            id: "s1".into(),
            title: "t".into(),
            items: vec![],
            parent_id: None,
        });
        assert_eq!(app.turn.usage.total(), 0);
    }

    #[test]
    fn drafts_follow_the_visible_conversation() {
        let mut app = app();
        let load = |id: &str, parent: Option<&str>| UiEvent::SessionLoaded {
            id: id.into(),
            title: String::new(),
            items: vec![],
            parent_id: parent.map(String::from),
        };
        app.ingest(load("a", None));
        app.input.insert("改这里");
        app.input.cursor = 1;
        app.next_route = Some(2);
        app.ingest(load("a", None));
        assert_eq!(app.next_route, Some(2));
        app.ingest(load("child", Some("a")));
        assert_eq!(app.input, Input::default());
        assert_eq!(app.next_route, None);
        app.input.insert("child draft");
        app.ingest(load("b", None));
        assert!(app.input.text.is_empty());
        app.ingest(load("a", None));
        assert_eq!(app.input.text, "改这里");
        assert_eq!(app.input.cursor, 1);
        assert_eq!(app.next_route, Some(2));
        app.ingest(load("child", Some("a")));
        assert_eq!(app.input.text, "child draft");
    }

    #[test]
    fn subagent_view_keeps_parent_session_id_until_back() {
        let mut app = app();
        app.session_id = "parent-1".into();
        app.ingest(UiEvent::SessionLoaded {
            id: "sub-9".into(),
            title: "child".into(),
            items: vec![TranscriptItem::Assistant {
                text: "child view".into(),
            }],
            parent_id: Some("parent-1".into()),
        });
        assert_eq!(app.session_id, "parent-1");
        assert_eq!(
            app.viewing_subagent,
            Some(("sub-9".into(), "parent-1".into()))
        );
        assert_eq!(app.items.len(), 1);

        app.ingest(UiEvent::SessionLoaded {
            id: "parent-1".into(),
            title: "parent".into(),
            items: vec![],
            parent_id: None,
        });
        assert_eq!(app.session_id, "parent-1");
        assert!(app.viewing_subagent.is_none());
    }

    #[test]
    fn browsing_away_and_back_restores_slot_effort() {
        for effort in [None, Some("low".to_owned())] {
            let mut app = app();
            app.model = "a".into();
            app.effort = effort.clone();
            app.set_model_catalog(vec![
                ModelInfo::new("a").with_reasoning_efforts(["low", "high"]),
                ModelInfo::new("b").with_reasoning_efforts(["low", "max"]),
            ]);
            app.open_model_picker_for(PickerTarget::Active);
            app.handle_key(UiKey::Down);
            app.handle_key(UiKey::Up);
            assert_eq!(
                app.handle_key(UiKey::Enter),
                Some(Effect::SelectModel {
                    model: "a".into(),
                    effort
                })
            );
        }
    }

    #[test]
    fn active_model_picker_switches_to_highest_but_same_model_keeps_auto() {
        let mut app = app();
        app.set_model_catalog(vec![
            ModelInfo::new("model-a").with_reasoning_efforts(["low", "high"]),
            ModelInfo::new("model-b").with_reasoning_efforts(["minimal", "max"]),
        ]);
        app.handle_key(UiKey::CtrlM);
        app.handle_key(UiKey::Right); // low
        app.handle_key(UiKey::Right); // high
        app.handle_key(UiKey::Down); // switch to model-b, selecting max
        assert!(matches!(
            app.modal,
            Some(Modal::ModelPicker {
                selected: 1,
                effort_index: 2,
                ..
            })
        ));
        app.handle_key(UiKey::Right); // explicit Auto
        assert_eq!(
            app.handle_key(UiKey::Enter),
            Some(Effect::SelectModel {
                model: "model-b".into(),
                effort: None
            })
        );

        app.model = "model-b".into();
        app.effort = None;
        app.handle_key(UiKey::CtrlM);
        assert_eq!(
            app.handle_hit(HitAction::SelectModelItem(1)),
            Some(Effect::SelectModel {
                model: "model-b".into(),
                effort: None,
            })
        );
    }

    #[test]
    fn planner_and_executor_model_switches_start_at_highest_effort() {
        let mut app = app();
        app.set_model_catalog(vec![
            ModelInfo::new("model-a").with_reasoning_efforts(["low", "high"]),
            ModelInfo::new("model-b").with_reasoning_efforts(["minimal", "max"]),
        ]);
        app.orch_planner = "model-a".into();
        app.orch_planner_effort = Some("low".into());
        app.open_model_picker_for(PickerTarget::Planner);
        app.handle_key(UiKey::Down);
        assert!(matches!(
            app.modal,
            Some(Modal::ModelPicker {
                target: PickerTarget::Planner,
                selected: 1,
                effort_index: 2,
                ..
            })
        ));
        assert_eq!(
            app.handle_key(UiKey::Enter),
            Some(Effect::SelectOrchModel {
                role: "planner".into(),
                model: "model-b".into(),
                effort: Some("max".into()),
            })
        );

        app.orch_executor = "model-a".into();
        app.orch_executor_effort = Some("low".into());
        app.open_model_picker_for(PickerTarget::Executor);
        app.handle_key(UiKey::Down);
        assert_eq!(
            app.handle_key(UiKey::Enter),
            Some(Effect::SelectOrchModel {
                role: "executor".into(),
                model: "model-b".into(),
                effort: Some("max".into()),
            })
        );
    }

    #[test]
    fn mouse_and_paste_model_selection_start_at_highest_effort() {
        let mut app = app();
        app.set_model_catalog(vec![
            ModelInfo::new("model-a").with_reasoning_efforts(["low", "high"]),
            ModelInfo::new("model-b").with_reasoning_efforts(["zero", "one", "two"]),
        ]);
        app.handle_key(UiKey::CtrlM);
        app.handle_key(UiKey::Right);
        app.handle_key(UiKey::Right);
        assert!(matches!(
            app.modal,
            Some(Modal::ModelPicker {
                effort_index: 2,
                ..
            })
        ));
        // Clicking another model starts at its highest advertised level.
        assert_eq!(
            app.handle_hit(HitAction::SelectModelItem(1)),
            Some(Effect::SelectModel {
                model: "model-b".into(),
                effort: Some("two".into())
            })
        );

        app.handle_key(UiKey::CtrlM);
        app.handle_key(UiKey::Right);
        app.handle_key(UiKey::Right);
        assert!(app.paste_into_picker("model-b"));
        assert!(matches!(
            app.modal,
            Some(Modal::ModelPicker {
                effort_index: 3,
                selected: 0,
                ..
            })
        ));
    }

    #[test]
    fn model_picker_and_login_modal_flow() {
        let mut app = app();
        app.set_model_catalog(vec![
            ModelInfo::new("deepseek-chat"),
            ModelInfo::new("claude-sonnet-4-5"),
        ]);
        assert_eq!(app.handle_key(UiKey::CtrlM), None);
        assert!(matches!(app.modal, Some(Modal::ModelPicker { .. })));
        app.handle_key(UiKey::Char('c'));
        app.handle_key(UiKey::Char('l'));
        assert_eq!(app.model_picker_matches(), vec!["claude-sonnet-4-5"]);
        assert_eq!(
            app.handle_key(UiKey::Enter),
            Some(Effect::SelectModel {
                model: "claude-sonnet-4-5".into(),
                effort: None
            })
        );
        assert!(app.modal.is_none());

        app.input.insert("/login");
        assert_eq!(app.handle_key(UiKey::Enter), None);
        assert!(matches!(app.modal, Some(Modal::Login { .. })));
        app.handle_key(UiKey::Tab);
        for ch in "sk-test-123".chars() {
            app.handle_key(UiKey::Char(ch));
        }
        assert_eq!(
            app.handle_key(UiKey::Enter),
            Some(Effect::Login {
                provider: "deepseek".into(),
                key: "sk-test-123".into(),
            })
        );
        assert!(app.modal.is_none());
        assert!(!app.history.iter().any(|h| h.contains("sk-test-123")));
    }

    #[test]
    fn file_picker_completes_at_mentions() {
        let mut app = app();
        app.workspace_files = vec![
            "Cargo.toml".into(),
            "src/main.rs".into(),
            "src/lib.rs".into(),
        ];
        for ch in "check @src/m".chars() {
            app.handle_key(UiKey::Char(ch));
        }
        assert_eq!(app.file_picker_matches(), vec!["src/main.rs"]);
        app.handle_key(UiKey::Tab);
        assert_eq!(app.input.text, "check src/main.rs ");
        assert!(app.file_picker.is_none());
    }

    #[test]
    fn input_move_end_handles_multiline() {
        let mut input = Input::default();
        input.insert("abc\ndef\nghi");
        input.cursor = 4; // start of second line ('d')
        input.move_end();
        assert_eq!(input.cursor, 7); // end of second line (before '\n')
        input.move_home();
        assert_eq!(input.cursor, 4);
    }

    #[test]
    fn slash_palette_suggests_orch_subcommands_and_models() {
        let mut app = app();
        app.set_model_catalog(vec![
            ModelInfo::new("deepseek-reasoner"),
            ModelInfo::new("deepseek-chat"),
        ]);
        for ch in "/or".chars() {
            app.handle_key(UiKey::Char(ch));
        }
        assert_eq!(app.palette_matches()[0].label, "/orch");
        app.handle_key(UiKey::Tab);
        assert_eq!(app.input.text, "/orch ");
        assert!(
            app.palette.is_some(),
            "level-2 /orch subcommands should appear"
        );
        let labels: Vec<String> = app.palette_matches().into_iter().map(|i| i.label).collect();
        assert!(labels.contains(&"on".to_string()));
        assert!(labels.contains(&"off".to_string()));
        assert!(labels.contains(&"planner".to_string()));
        assert!(labels.contains(&"executor".to_string()));

        for ch in "pl".chars() {
            app.handle_key(UiKey::Char(ch));
        }
        assert_eq!(app.palette_matches()[0].label, "planner");
        assert_eq!(app.handle_key(UiKey::Enter), None);
        assert!(matches!(
            app.modal,
            Some(Modal::ModelPicker {
                target: PickerTarget::Planner,
                ..
            })
        ));
    }

    #[test]
    fn model_picker_cycles_orch_target_and_effort() {
        let mut app = app();
        app.set_model_catalog(vec![
            ModelInfo::new("claude-sonnet-4-5").with_reasoning_efforts(["low", "high"]),
        ]);
        app.handle_key(UiKey::CtrlM);
        assert!(matches!(
            app.modal,
            Some(Modal::ModelPicker {
                target: PickerTarget::Active,
                effort_index: 0,
                ..
            })
        ));
        app.handle_key(UiKey::Tab);
        app.handle_key(UiKey::Down);
        // The target starts at high. Right wraps to automatic.
        app.handle_key(UiKey::Right);
        assert_eq!(
            app.handle_key(UiKey::Enter),
            Some(Effect::SelectOrchModel {
                role: "planner".into(),
                model: "claude-sonnet-4-5".into(),
                effort: None,
            })
        );
    }

    #[test]
    fn model_picker_preselects_active_and_orch_slot_efforts() {
        let mut app = app();
        app.set_model_catalog(vec![
            ModelInfo::new("model-a").with_reasoning_efforts(["low", "high"]),
            ModelInfo::new("model-b").with_reasoning_efforts(["minimal", "xhigh"]),
        ]);
        app.ingest(UiEvent::Status {
            mode: None,
            model: Some("model-b".into()),
            effort: Some(Some("xhigh".into())),
            provider: None,
            busy: None,
        });
        app.ingest(UiEvent::OrchSlots {
            planner: "model-a".into(),
            planner_effort: Some("high".into()),
            executor: "model-b".into(),
            executor_effort: Some("minimal".into()),
        });

        app.handle_key(UiKey::CtrlM);
        assert!(matches!(
            app.modal,
            Some(Modal::ModelPicker {
                target: PickerTarget::Active,
                selected: 1,
                effort_index: 2, // ["default", "minimal", "xhigh"]
                ..
            })
        ));
        app.handle_key(UiKey::Tab);
        assert!(matches!(
            app.modal,
            Some(Modal::ModelPicker {
                target: PickerTarget::Planner,
                selected: 0,
                effort_index: 2, // ["default", "low", "high"]
                ..
            })
        ));
        app.handle_key(UiKey::Tab);
        assert!(matches!(
            app.modal,
            Some(Modal::ModelPicker {
                target: PickerTarget::Executor,
                selected: 1,
                effort_index: 1, // ["default", "minimal", "xhigh"]
                ..
            })
        ));
    }

    #[test]
    fn model_picker_effort_follows_selected_model_and_resets_on_switch() {
        let mut app = app(); // active model is `model-a`
        app.set_model_catalog(vec![
            ModelInfo::new("model-a").with_reasoning_efforts(["low", "high"]),
            ModelInfo::new("model-b").with_reasoning_efforts(["max"]),
            ModelInfo::new("model-c"),
        ]);
        app.handle_key(UiKey::CtrlM);
        // model-a: default -> low -> high
        app.handle_key(UiKey::Right);
        app.handle_key(UiKey::Right);
        assert!(matches!(
            app.modal,
            Some(Modal::ModelPicker {
                effort_index: 2,
                ..
            })
        ));
        // model-b only supports max, so select it on entry.
        app.handle_key(UiKey::Down);
        assert!(matches!(
            app.modal,
            Some(Modal::ModelPicker {
                effort_index: 1,
                ..
            })
        ));
        assert_eq!(
            app.handle_key(UiKey::Enter),
            Some(Effect::SelectModel {
                model: "model-b".into(),
                effort: Some("max".into())
            })
        );

        // model-c advertises nothing: the effort row collapses to default only.
        app.handle_key(UiKey::CtrlM);
        app.handle_key(UiKey::Down);
        app.handle_key(UiKey::Down);
        app.handle_key(UiKey::Right);
        assert_eq!(
            app.handle_key(UiKey::Enter),
            Some(Effect::SelectModel {
                model: "model-c".into(),
                effort: None
            })
        );
    }

    #[test]
    fn wheel_scroll_navigates_palette_and_modals_without_scrolling_transcript() {
        let mut app = app();
        app.set_model_catalog(vec![
            ModelInfo::new("m1"),
            ModelInfo::new("m2"),
            ModelInfo::new("m3"),
        ]);
        for ch in "/orch ".chars() {
            app.handle_key(UiKey::Char(ch));
        }
        assert!(app.palette.is_some());
        app.handle_key(UiKey::ScrollDown);
        assert_eq!(app.palette.as_ref().unwrap().selected, 1);
        app.handle_key(UiKey::ScrollUp);
        assert_eq!(app.palette.as_ref().unwrap().selected, 0);
        assert_eq!(app.scroll, 0);

        app.handle_key(UiKey::CtrlM);
        app.handle_key(UiKey::ScrollDown);
        assert!(matches!(
            app.modal,
            Some(Modal::ModelPicker { selected: 1, .. })
        ));
    }

    #[test]
    fn orch_mode_disables_manual_shift_tab_toggle_and_clamps_rail_scroll() {
        let mut app = app();
        app.orch_summary = Some("Plan:a | Exec:b".into());
        assert_eq!(app.handle_key(UiKey::BackTab), None);
        assert!(app.toast.is_some());
        assert_eq!(app.handle_hit(HitAction::ToggleMode), None);

        for seq in 1..=5u64 {
            app.rail.ingest_board_event(&BoardEvent {
                seq,
                kind: "worker.spawned".into(),
                task_id: None,
                message: format!("ev {seq}"),
            });
        }
        // Wheel up increases scroll (moves toward older lines) and clamps to len-1
        app.rail.scroll_board(100);
        assert_eq!(app.rail.board_scroll, 4);
        // Wheel down decreases scroll (moves toward latest) and clamps at 0
        app.rail.scroll_board(-10);
        assert_eq!(app.rail.board_scroll, 0);
    }

    #[test]
    fn session_picker_opens_filters_resumes_deletes_and_hydrates() {
        let mut app = app();
        app.ingest(UiEvent::Sessions(vec![
            SessionSummary {
                id: "s-auth".into(),
                path: "/tmp/ws/.myriad/sessions/s-auth.jsonl".into(),
                title: "Auth refactor".into(),
                preview: "Updated JWT verifier".into(),
                created_at_ms: 1000,
                updated_at_ms: 2000,
                message_count: 4,
                node_count: 4,
                agent: Some("build".into()),
                model: Some(myriad_core::orchestrator::ModelSpec::new(
                    "claude-sonnet-4-5",
                )),
                orch_enabled: true,
                planner: None,
                executor: None,
                mode: Some("plan".into()),
                swarm_active: false,
                workspace: None,
            },
            SessionSummary {
                id: "s-bug".into(),
                path: "/tmp/ws/.myriad/sessions/s-bug.jsonl".into(),
                title: "Fix parser".into(),
                preview: "Parsed edge case".into(),
                created_at_ms: 500,
                updated_at_ms: 1500,
                message_count: 2,
                node_count: 2,
                agent: None,
                model: None,
                orch_enabled: false,
                planner: None,
                executor: None,
                mode: None,
                swarm_active: true,
                workspace: None,
            },
        ]));

        assert_eq!(app.handle_key(UiKey::CtrlR), Some(Effect::RequestSessions));
        assert!(matches!(app.modal, Some(Modal::SessionPicker { .. })));

        app.handle_key(UiKey::Char('p'));
        app.handle_key(UiKey::Char('a'));
        assert_eq!(app.filtered_sessions().len(), 1);
        assert_eq!(app.filtered_sessions()[0].id, "s-bug");
        assert_eq!(
            app.handle_key(UiKey::CtrlD),
            Some(Effect::DeleteSession("s-bug".into()))
        );
        assert_eq!(
            app.handle_key(UiKey::Enter),
            Some(Effect::ResumeSession("s-bug".into()))
        );
        assert!(app.modal.is_none());

        app.ingest(UiEvent::SessionLoaded {
            id: "s-auth".into(),
            title: "Auth refactor".into(),
            items: vec![
                TranscriptItem::User {
                    text: "refactor auth".into(),
                },
                TranscriptItem::Assistant {
                    text: "done".into(),
                },
            ],
            parent_id: None,
        });
        assert_eq!(app.session_id, "s-auth");
        assert_eq!(app.session_title, "Auth refactor");
        assert_eq!(app.items.len(), 2);
    }

    #[test]
    fn turn_picker_supports_fork_revert_and_prefill_input() {
        let mut app = app();
        app.ingest(UiEvent::Turns {
            mode: None,
            turns: vec![
                TurnView {
                    node_id: "n1".into(),
                    parent_id: None,
                    reply_node_id: Some("a1".into()),
                    index: 1,
                    prompt: "first prompt".into(),
                    timestamp_ms: 1000,
                    context: Default::default(),
                    files_changed: 1,
                    has_git_tree: true,
                },
                TurnView {
                    node_id: "n2".into(),
                    parent_id: Some("a1".into()),
                    reply_node_id: Some("a2".into()),
                    index: 2,
                    prompt: "second prompt".into(),
                    timestamp_ms: 2000,
                    context: Default::default(),
                    files_changed: 2,
                    has_git_tree: true,
                },
            ],
        });

        for ch in "/fork".chars() {
            app.handle_key(UiKey::Char(ch));
        }
        assert_eq!(
            app.handle_key(UiKey::Enter),
            Some(Effect::RequestTurns(TurnPickerMode::Fork))
        );
        assert_eq!(
            app.handle_key(UiKey::Enter),
            Some(Effect::ForkClone(Some("n2".into())))
        );

        for ch in "/revert".chars() {
            app.handle_key(UiKey::Char(ch));
        }
        assert_eq!(
            app.handle_key(UiKey::Enter),
            Some(Effect::RequestTurns(TurnPickerMode::Revert))
        );
        app.handle_key(UiKey::Down);
        assert_eq!(
            app.handle_key(UiKey::Enter),
            Some(Effect::RevertTo("n1".into()))
        );

        app.ingest(UiEvent::PrefillInput("edited prompt".into()));
        assert_eq!(app.input.text, "edited prompt");
        assert_eq!(app.input.cursor, "edited prompt".chars().count());
    }

    #[test]
    fn clicking_user_message_opens_action_menu_for_fork_and_revert() {
        let mut app = app();
        app.push_item(Item::User {
            text: "fix bug\n保留换行".into(),
        });
        app.ingest(UiEvent::Turns {
            mode: None,
            turns: vec![TurnView {
                node_id: "u1".into(),
                parent_id: None,
                reply_node_id: Some("a1".into()),
                index: 1,
                prompt: "fix bug".into(),
                timestamp_ms: 1000,
                context: myriad_core::session::TurnContext {
                    files: vec!["Edit  src/main.rs".into()],
                    suggestion: Some(("Verify changes".into(), "Run tests".into())),
                },
                files_changed: 1,
                has_git_tree: true,
            }],
        });

        assert_eq!(
            app.handle_hit(HitAction::OpenMessageActions(0)),
            Some(Effect::RequestTurns(TurnPickerMode::Fork))
        );
        assert!(matches!(
            app.modal,
            Some(Modal::MessageActions {
                turn_index: 0,
                selected: 0
            })
        ));
        assert_eq!(
            app.handle_hit(HitAction::SelectMessageAction(0)),
            Some(Effect::ForkClone(Some("a1".into())))
        );

        app.handle_hit(HitAction::OpenMessageActions(0));
        app.handle_key(UiKey::Down);
        assert_eq!(
            app.handle_key(UiKey::Enter),
            Some(Effect::RevertTo("u1".into()))
        );

        app.handle_key(UiKey::F4);
        assert_eq!(
            app.handle_hit(HitAction::SelectMessageAction(3)),
            Some(Effect::RetryInFork("u1".into()))
        );
        app.input.insert("draft");
        app.handle_key(UiKey::F4);
        assert_eq!(app.handle_hit(HitAction::SelectMessageAction(2)), None);
        assert_eq!(app.input.text, "draft\n\nfix bug\n保留换行");
        app.handle_key(UiKey::F4);
        app.handle_key(UiKey::Up);
        assert_eq!(app.handle_key(UiKey::Enter), None);
        assert!(app.input.text.ends_with("\n\nRun tests"));
        assert_eq!(app.input.cursor, app.input.text.chars().count());
    }

    #[test]
    fn cd_and_project_palettes_offer_secondary_hints_and_dir_completion() {
        let dir = tempfile::tempdir().unwrap();
        let alpha = dir.path().join("alpha-proj");
        let beta = dir.path().join("beta-proj");
        std::fs::create_dir_all(&alpha).unwrap();
        std::fs::create_dir_all(&beta).unwrap();

        let mut app = App::new(dir.path().display().to_string(), "model-a");
        app.ingest(UiEvent::Workspace {
            path: dir.path().display().to_string(),
            bound: true,
            projects: vec![myriad_core::ProjectEntry {
                id: "p1".into(),
                name: "alpha".into(),
                path: alpha.display().to_string(),
                created_at_ms: 1,
                updated_at_ms: 1,
            }],
        });
        assert_eq!(app.workspace_dir.as_deref(), Some(dir.path()));
        assert!(app.workspace_files.is_empty());

        // `/cd ` shows `none`, matching saved project, and directory children.
        app.input.text = "/cd ".into();
        app.input.cursor = app.input.text.chars().count();
        app.refresh_palette();
        let matches = app.palette_matches();
        assert!(matches.iter().any(|m| m.label == "none"));
        assert!(matches.iter().any(|m| m.label == "alpha"));
        assert!(matches.iter().any(|m| m.label == "beta-proj/"));
        assert_eq!(app.palette_title(), " /cd — workspace directory (Tab to browse) ");

        // `/project ` shows saved projects plus `add`, `remove`, `none`.
        app.input.text = "/project ".into();
        app.input.cursor = app.input.text.chars().count();
        app.refresh_palette();
        let p_matches = app.palette_matches();
        assert!(p_matches.iter().any(|m| m.label == "alpha"));
        assert!(p_matches.iter().any(|m| m.label == "add" && !m.submit_on_enter));
        assert!(p_matches.iter().any(|m| m.label == "remove" && !m.submit_on_enter));
        assert!(p_matches.iter().any(|m| m.label == "none" && m.submit_on_enter));

        // `/project add <dir>/al` completes `alpha-proj/`.
        app.input.text = format!("/project add {}/al", dir.path().display());
        app.input.cursor = app.input.text.chars().count();
        app.refresh_palette();
        let add_matches = app.palette_matches();
        assert!(add_matches.iter().any(|m| m.label == "alpha-proj/"));

        // `/project remove ` lists saved projects.
        app.input.text = "/project remove ".into();
        app.input.cursor = app.input.text.chars().count();
        app.refresh_palette();
        let rem_matches = app.palette_matches();
        assert_eq!(rem_matches.len(), 1);
        assert_eq!(rem_matches[0].insert, "/project remove alpha");
    }
}
