//! Terminal-independent state: transcript, composer, swarm rail and overlays.
//!
//! The TUI is a pure view. It turns keys into [`Effect`]s and ingests
//! [`UiEvent`]s coming from the session driver and the swarm daemon; nothing
//! here talks to a model or a socket, so every rule is unit-testable.

use std::collections::HashMap;

use myriad_core::session::{SessionSummary, TurnView};
use myriad_core::stream::{TranscriptItem, TurnEvent};
use myriad_swarm::{BoardEvent, SwarmSnapshot, Task, TaskStatus};

/// Transcript entries kept before the oldest are dropped.
pub const MAX_ITEMS: usize = 400;
/// Board events kept in the rail ticker.
pub const MAX_BOARD: usize = 200;
/// Worker log lines kept for the inspector.
pub const MAX_LOG: usize = 1000;

/// Slash commands offered by the composer palette.
pub const COMMANDS: &[(&str, &str)] = &[
    ("/resume", "browse and switch saved sessions (Ctrl+R)"),
    ("/new", "start a fresh session"),
    ("/fork", "clone conversation up to any turn into a new session"),
    ("/revert", "undo turns and restore workspace files"),
    ("/unrevert", "restore the most recent /revert"),
    ("/rename", "rename current session: /rename <title>"),
    ("/agent", "switch primary agent (A/B prompts): /agent [name]"),
    ("/orch", "dual-model orchestrator: /orch on|off|planner|executor|status|<goal>"),
    ("/swarm", "launch swarm: /swarm <goal> or /swarm audit <goal>"),
    ("/swarm-audit", "authorized security Hunt -> Refute -> Verify swarm"),
    ("/plan", "read-only investigation: /plan <goal>"),
    ("/execute", "approve the plan, switch to Execute"),
    ("/model", "hot-swap model: /model <id>"),
    ("/models", "list the live model catalog"),
    ("/login", "save an encrypted key: /login <provider> <key>"),
    ("/mode", "show mode and guardrail counters"),
    ("/refine-prompt", "propose evidence-backed prompt refinements"),
    ("/compact", "show reversible compaction status"),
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
    Ok,
    Err,
}

/// One entry of the transcript.
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    User {
        text: String,
    },
    Assistant {
        text: String,
    },
    Thinking {
        text: String,
    },
    Tool {
        id: String,
        name: String,
        summary: String,
        state: ToolState,
        preview: String,
        diff: Option<String>,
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
    CtrlF,
    CtrlM,
    CtrlN,
    CtrlO,
    CtrlR,
    CtrlU,
    CtrlW,
    F1,
    F2,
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
    SelectModel(String),
    /// Set Planner or Executor model (`role` = "planner" | "executor", `spec` = `model[:effort]`).
    SelectOrchModel {
        role: String,
        spec: String,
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
    Notice {
        level: NoticeLevel,
        text: String,
    },
    Status {
        mode: Option<String>,
        model: Option<String>,
        provider: Option<String>,
        busy: Option<bool>,
    },
    Tokens {
        used: u64,
        budget: Option<u64>,
    },
    Catalog {
        models: Vec<String>,
    },
    ContextLimits {
        limits: HashMap<String, u64>,
    },
    ContextUsed(u64),
    OrchSummary(Option<String>),
    OrchSlots {
        planner: String,
        executor: String,
    },
    SwarmSnapshot(SwarmSnapshot),
    Agent {
        name: String,
        agents: Vec<String>,
    },
    Sessions(Vec<SessionSummary>),
    SessionLoaded {
        id: String,
        title: String,
        items: Vec<TranscriptItem>,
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
        self.cursor = self.text[..self.byte_index()].rfind('\n').map_or(0, |i| {
            self.text[..i].chars().count() + 1
        });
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

/// Reasoning effort levels selectable in the interactive model picker.
pub const EFFORT_LEVELS: &[&str] = &["default", "low", "medium", "high"];

/// Subcommands offered after typing `/orch `.
pub const ORCH_SUBCOMMANDS: &[(&str, &str, bool)] = &[
    ("on", "enable dual-model orchestrator (Plan ↔ Execute)", true),
    ("off", "disable orchestrator (single-model mode)", true),
    ("status", "show Planner / Executor slots & guardrails", true),
    ("planner", "pick or set Planner model (Enter opens picker)", true),
    ("executor", "pick or set Executor model (Enter opens picker)", true),
    ("models", "set both: /orch models <planner> <executor>", false),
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
    pub log_cursor: usize,
    pub log_scroll: usize,
    pub diff: String,
    pub worker_logs: HashMap<String, Vec<String>>,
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
            None => self
                .workers
                .push(worker.with_models(self.models.clone())),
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
        self.log_cursor = self.log.len();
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
                    let mut view = WorkerView::new(id.clone(), w.title)
                        .with_models(self.models.clone());
                    view.status = WorkerStatus::from_task(w.status);
                    view.model = w.model;
                    view.paused = w.paused;
                    view.worktree = w.worktree;
                    self.workers.push(view);
                }
            }

            if self.inspector
                && self.selected_worker().is_some_and(|sel| sel.id == id)
            {
                self.log = w.log;
                self.log_cursor = self.log.len();
                self.diff = w.diff;
            }
        }

        if !snap.board.is_empty() {
            self.board = snap.board;
            if self.board.len() > MAX_BOARD {
                let excess = self.board.len() - MAX_BOARD;
                self.board.drain(..excess);
            }
            self.board_cursor = self.board.last().map(|e| e.seq).unwrap_or(self.board_cursor);
        }
    }

    /// Merge an incremental worker log snapshot.
    pub fn ingest_log(&mut self, lines: Vec<String>, model: &str, paused: bool) {
        self.log_cursor += lines.len();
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

/// TUI application state.
#[derive(Debug, Default)]
pub struct App {
    pub workspace: String,
    pub session_id: String,
    pub session_title: String,
    pub sessions: Vec<SessionSummary>,
    pub turns: Vec<TurnView>,
    pub provider: String,
    pub model: String,
    pub mode: String,
    pub agent_name: String,
    pub agents: Vec<String>,
    pub orch_summary: Option<String>,
    pub orch_planner: String,
    pub orch_executor: String,
    pub toast: Option<(NoticeLevel, String, usize)>,
    pub busy: bool,
    pub tokens_used: u64,
    pub token_budget: Option<u64>,
    pub context_used: u64,
    pub context_limit: Option<u64>,
    pub model_context_limits: HashMap<String, u64>,
    pub items: Vec<Item>,
    pub scroll: usize,
    pub verbose: bool,
    pub input: Input,
    pub history: Vec<String>,
    pub history_index: Option<usize>,
    pub draft: String,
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
        let model = model.into();
        let context_limit = default_context_limit(&model);
        Self {
            workspace: workspace.into(),
            model,
            mode: "execute".into(),
            agent_name: "build".into(),
            context_limit,
            ..Self::default()
        }
    }

    fn resolve_context_limit(&self, model: &str) -> Option<u64> {
        self.model_context_limits
            .get(model)
            .copied()
            .or_else(|| default_context_limit(model))
    }

    /// Fraction of the token budget consumed, clamped to `[0, 1]`.
    pub fn budget_ratio(&self) -> f64 {
        match self.token_budget {
            Some(budget) if budget > 0 => (self.tokens_used as f64 / budget as f64).clamp(0.0, 1.0),
            _ => 0.0,
        }
    }

    pub fn push_item(&mut self, item: Item) {
        self.items.push(item);
        if self.items.len() > MAX_ITEMS {
            let excess = self.items.len() - MAX_ITEMS;
            self.items.drain(..excess);
        }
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
            UiEvent::Notice { level, text } => self.push_notice(level, text),
            UiEvent::Status {
                mode,
                model,
                provider,
                busy,
            } => {
                if let Some(mode) = mode
                    && mode != self.mode
                {
                    self.mode = mode.clone();
                    let label = if mode == "plan" {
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
                if let Some(provider) = provider {
                    self.provider = provider;
                }
                if let Some(busy) = busy {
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
                self.context_used = used;
            }
            UiEvent::OrchSummary(summary) => self.orch_summary = summary,
            UiEvent::OrchSlots { planner, executor } => {
                self.orch_planner = planner;
                self.orch_executor = executor;
            }
            UiEvent::SwarmSnapshot(snap) => self.rail.ingest_snapshot(snap),
            UiEvent::Agent { name, agents } => {
                if name != self.agent_name {
                    self.set_toast(NoticeLevel::Info, format!("Agent \u{2192} {name}"));
                }
                self.agent_name = name;
                self.agents = agents;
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
            UiEvent::SessionLoaded { id, title, items } => {
                self.session_id = id;
                self.session_title = title.clone();
                self.items.clear();
                self.scroll = 0;
                self.context_used = 0;
                self.rail.workers.clear();
                self.rail.board.clear();
                self.rail.board_cursor = 0;
                self.rail.board_scroll = 0;
                self.rail.worker_logs.clear();
                self.rail.worker_diffs.clear();
                self.rail.inspector = false;
                for item in items {
                    let mapped = match item {
                        TranscriptItem::User { text } => Item::User { text },
                        TranscriptItem::Thinking { text } => Item::Thinking { text },
                        TranscriptItem::Assistant { text } => Item::Assistant { text },
                        TranscriptItem::Tool {
                            id,
                            name,
                            summary,
                            is_error,
                            preview,
                            diff,
                            ..
                        } => Item::Tool {
                            id,
                            name,
                            summary,
                            state: if is_error { ToolState::Err } else { ToolState::Ok },
                            preview,
                            diff,
                        },
                    };
                    self.push_item(mapped);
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
                if let Some(Modal::TurnPicker { query, selected, .. }) = &mut self.modal {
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
                self.input.text = text;
                self.input.cursor = self.input.text.chars().count();
                self.focus = Focus::Composer;
                self.palette = None;
                self.file_picker = None;
            }
        }
    }

    fn ingest_turn(&mut self, turn: TurnEvent) {
        match turn {
            TurnEvent::Thinking { text } => match self.items.last_mut() {
                Some(Item::Thinking { text: existing }) => existing.push_str(&text),
                _ => self.push_item(Item::Thinking { text }),
            },
            TurnEvent::Text { text } => match self.items.last_mut() {
                Some(Item::Assistant { text: existing }) => existing.push_str(&text),
                _ => self.push_item(Item::Assistant { text }),
            },
            TurnEvent::ToolStarted { id, name, summary, .. } => {
                self.push_item(Item::Tool {
                    id,
                    name,
                    summary,
                    state: ToolState::Running,
                    preview: String::new(),
                    diff: None,
                });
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
                let state = if is_error { ToolState::Err } else { ToolState::Ok };
                let index = self.items.iter().position(|item| {
                    matches!(item, Item::Tool { id: item_id, .. } if *item_id == id)
                });
                match index.and_then(|index| self.items.get_mut(index)) {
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
                    _ => self.push_item(Item::Tool {
                        id,
                        name,
                        summary,
                        state,
                        preview,
                        diff,
                    }),
                }
            }
            TurnEvent::Mode { mode } => self.ingest(UiEvent::Status {
                mode: Some(mode),
                model: None,
                provider: None,
                busy: None,
            }),
            TurnEvent::Usage {
                input_tokens,
                output_tokens,
            } => {
                self.tokens_used = self.tokens_used.saturating_add(input_tokens + output_tokens);
                if input_tokens > 0 {
                    self.context_used = input_tokens;
                }
            }
            TurnEvent::Done { .. } => {
                self.busy = false;
                self.busy_ticks = 0;
            }
            TurnEvent::Error { message } => {
                self.busy = false;
                self.busy_ticks = 0;
                self.push_notice(NoticeLevel::Error, message);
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

    /// Scan `self.workspace` for up to 400 relative file paths used by `@file` completion.
    pub fn load_workspace_files(&mut self) {
        let root = std::path::PathBuf::from(&self.workspace);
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

    /// Open the interactive model picker modal pre-targeted at `Active`, `Planner`, or `Executor`.
    pub fn open_model_picker_for(&mut self, target: PickerTarget) -> Option<Effect> {
        self.palette = None;
        self.file_picker = None;
        self.modal = Some(Modal::ModelPicker {
            query: String::new(),
            selected: 0,
            target,
            effort_index: 0,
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
            Some(Modal::ModelPicker { query, .. }) => query.to_lowercase(),
            _ => return Vec::new(),
        };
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
    pub fn set_model_catalog(&mut self, models: Vec<String>) {
        for worker in &mut self.rail.workers {
            if worker.models.is_empty() {
                worker.models = models.clone();
            }
        }
        self.rail.models = models;
    }

    pub(crate) fn refresh_palette(&mut self) {
        let text = self.input.text.as_str();
        if text.starts_with('/') && !text.contains('\n') && !self.palette_dismissed {
            let matches = self.palette_matches_for(text);
            if !matches.is_empty() {
                let changed = self
                    .palette
                    .as_ref()
                    .is_none_or(|p| p.query != text);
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
        if q.starts_with("/orch planner ") {
            " /orch planner — models "
        } else if q.starts_with("/orch executor ") {
            " /orch executor — models "
        } else if q.starts_with("/orch ") {
            " /orch subcommands "
        } else if q.starts_with("/agent ") {
            " /agent — primary agents "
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
                        "/orch" | "/agent" | "/swarm" | "/swarm-audit" | "/plan" | "/model" | "/login" | "/rename"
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
        if let Some(worker) = self.rail.steer_target()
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
        match action {
            HitAction::ToggleMode => {
                if self.orch_summary.is_some() {
                    self.set_toast(
                        NoticeLevel::Info,
                        "Orch manages Plan \u{2194} Execute automatically (/orch off for manual mode)",
                    );
                    None
                } else {
                    Some(Effect::ToggleMode)
                }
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
                if self.busy || self.modal.is_some() {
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
                    *selected = idx.min(1);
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
                if let Some(Modal::ModelPicker { selected, .. }) = &mut self.modal {
                    *selected = idx;
                }
                self.handle_modal_key(UiKey::Enter)
            }
            HitAction::SetPickerTarget(new_target) => {
                if let Some(Modal::ModelPicker { target, .. }) = &mut self.modal {
                    *target = new_target;
                }
                None
            }
            HitAction::CyclePickerTarget => {
                if let Some(Modal::ModelPicker { target, .. }) = &mut self.modal {
                    *target = target.next();
                }
                None
            }
            HitAction::CycleEffort => {
                if let Some(Modal::ModelPicker { effort_index, .. }) = &mut self.modal {
                    *effort_index = (*effort_index + 1) % EFFORT_LEVELS.len();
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

    /// Handle a key; returns the side effect the runner must dispatch.
    pub fn handle_key(&mut self, key: UiKey) -> Option<Effect> {
        if key == UiKey::CtrlC {
            if self.modal.take().is_some() {
                return None;
            }
            if self.busy {
                self.busy = false;
                self.busy_ticks = 0;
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
        if key == UiKey::BackTab {
            if self.orch_summary.is_some() {
                self.set_toast(
                    NoticeLevel::Info,
                    "Orch manages Plan \u{2194} Execute automatically (/orch off for manual mode)",
                );
                return None;
            }
            return Some(Effect::ToggleMode);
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
        let Some(modal) = self.modal.take() else {
            return None;
        };
        match modal {
            Modal::ModelPicker {
                mut query,
                mut selected,
                mut target,
                mut effort_index,
            } => match key {
                UiKey::Esc => None,
                UiKey::Tab => {
                    target = target.next();
                    self.modal = Some(Modal::ModelPicker {
                        query,
                        selected,
                        target,
                        effort_index,
                    });
                    None
                }
                UiKey::Right => {
                    effort_index = (effort_index + 1) % EFFORT_LEVELS.len();
                    self.modal = Some(Modal::ModelPicker {
                        query,
                        selected,
                        target,
                        effort_index,
                    });
                    None
                }
                UiKey::Left => {
                    effort_index = (effort_index + EFFORT_LEVELS.len() - 1) % EFFORT_LEVELS.len();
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
                    self.modal = None;
                    picked.map(|id| {
                        let effort = EFFORT_LEVELS[effort_index];
                        let spec = if effort == "default" {
                            id
                        } else {
                            format!("{id}:{effort}")
                        };
                        match target {
                            PickerTarget::Active => Effect::SelectModel(spec),
                            PickerTarget::Planner => Effect::SelectOrchModel {
                                role: "planner".into(),
                                spec,
                            },
                            PickerTarget::Executor => Effect::SelectOrchModel {
                                role: "executor".into(),
                                spec,
                            },
                        }
                    })
                }
                UiKey::Up | UiKey::ScrollUp => {
                    self.modal = Some(Modal::ModelPicker {
                        query: query.clone(),
                        selected,
                        target,
                        effort_index,
                    });
                    let len = self.model_picker_matches().len();
                    if len > 0 {
                        selected = (selected as isize - 1).rem_euclid(len as isize) as usize;
                    }
                    self.modal = Some(Modal::ModelPicker {
                        query,
                        selected,
                        target,
                        effort_index,
                    });
                    None
                }
                UiKey::Down | UiKey::ScrollDown => {
                    self.modal = Some(Modal::ModelPicker {
                        query: query.clone(),
                        selected,
                        target,
                        effort_index,
                    });
                    let len = self.model_picker_matches().len();
                    if len > 0 {
                        selected = (selected + 1) % len;
                    }
                    self.modal = Some(Modal::ModelPicker {
                        query,
                        selected,
                        target,
                        effort_index,
                    });
                    None
                }
                UiKey::Backspace => {
                    query.pop();
                    self.modal = Some(Modal::ModelPicker {
                        query,
                        selected: 0,
                        target,
                        effort_index,
                    });
                    None
                }
                UiKey::CtrlU => {
                    self.modal = Some(Modal::ModelPicker {
                        query: String::new(),
                        selected: 0,
                        target,
                        effort_index,
                    });
                    None
                }
                UiKey::Char(ch) => {
                    query.push(ch);
                    self.modal = Some(Modal::ModelPicker {
                        query,
                        selected: 0,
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
                    provider_index = (provider_index + LOGIN_PROVIDERS.len() - 1) % LOGIN_PROVIDERS.len();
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
                    let picked = self
                        .filtered_sessions()
                        .get(selected)
                        .map(|s| s.id.clone());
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
                    selected = 1 - (selected % 2);
                    self.modal = Some(Modal::MessageActions {
                        turn_index,
                        selected,
                    });
                    None
                }
                UiKey::Enter => {
                    let turn = self.turns.get(turn_index).cloned();
                    if selected == 0 {
                        match turn {
                            Some(t) => Some(Effect::ForkClone(Some(
                                t.reply_node_id.unwrap_or(t.node_id),
                            ))),
                            None => Some(Effect::Submit(format!("/fork {}", turn_index + 1))),
                        }
                    } else {
                        match turn {
                            Some(t) => Some(Effect::RevertTo(t.node_id)),
                            None => Some(Effect::Submit(format!(
                                "/revert --index {}",
                                turn_index + 1
                            ))),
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
            UiKey::Esc => {
                if self.palette.take().is_some() {
                    self.palette_dismissed = true;
                } else if self.file_picker.take().is_some() {
                } else if self.busy {
                    self.busy = false;
                    self.busy_ticks = 0;
                    return Some(Effect::Cancel);
                }
                None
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
    fn streams_text_thinking_and_tool_lifecycle() {
        let mut app = app();
        app.ingest(UiEvent::Status {
            mode: None,
            model: None,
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
        app.ingest(UiEvent::Turn(TurnEvent::ToolFinished {
            id: "c1".into(),
            name: "Read".into(),
            summary: "Read(a.rs)".into(),
            is_error: false,
            preview: "1 line".into(),
            diff: None,
            bytes: 6,
        }));
        app.ingest(UiEvent::Turn(TurnEvent::Text { text: "done".into() }));
        app.ingest(UiEvent::Turn(TurnEvent::Text { text: ".".into() }));
        app.ingest(UiEvent::Turn(TurnEvent::Done {
            stop_reason: "end_turn".into(),
        }));

        assert_eq!(
            app.items,
            vec![
                Item::Thinking { text: "hmm".into() },
                Item::Tool {
                    id: "c1".into(),
                    name: "Read".into(),
                    summary: "Read(a.rs)".into(),
                    state: ToolState::Ok,
                    preview: "1 line".into(),
                    diff: None,
                },
                Item::Assistant {
                    text: "done.".into()
                },
            ]
        );
        assert!(!app.busy);
    }

    #[test]
    fn usage_accumulates_and_errors_stop_the_turn() {
        let mut app = app();
        app.busy = true;
        app.ingest(UiEvent::Turn(TurnEvent::Usage {
            input_tokens: 10,
            output_tokens: 5,
        }));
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
        app.rail.workers.push(
            WorkerView::new("a", "write a").with_models(vec!["m1".into(), "m2".into()]),
        );
        app.rail.workers.push(WorkerView::new("b", "write b"));
        app.handle_key(UiKey::Tab);
        assert_eq!(app.focus, Focus::Rail);
        app.handle_key(UiKey::Char('j'));
        assert_eq!(app.rail.selected_worker().unwrap().id, "b");
        app.handle_key(UiKey::Char('k'));

        assert_eq!(
            app.handle_key(UiKey::Char('p')),
            Some(Effect::Pause {
                worker: "a".into()
            })
        );
        assert_eq!(
            app.handle_key(UiKey::Char('p')),
            Some(Effect::Resume {
                worker: "a".into()
            })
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
            Some(Effect::Verify {
                worker: "a".into()
            })
        );
        assert_eq!(
            app.handle_key(UiKey::Char('x')),
            Some(Effect::Kill {
                worker: "a".into()
            })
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
        assert_eq!(app.handle_key(UiKey::Esc), Some(Effect::Cancel));
        assert!(!app.busy);
        assert_eq!(app.busy_ticks, 0);
    }

    #[test]
    fn model_picker_and_login_modal_flow() {
        let mut app = app();
        app.set_model_catalog(vec!["deepseek-chat".into(), "claude-sonnet-4-5".into()]);
        assert_eq!(app.handle_key(UiKey::CtrlM), None);
        assert!(matches!(app.modal, Some(Modal::ModelPicker { .. })));
        app.handle_key(UiKey::Char('c'));
        app.handle_key(UiKey::Char('l'));
        assert_eq!(app.model_picker_matches(), vec!["claude-sonnet-4-5"]);
        assert_eq!(
            app.handle_key(UiKey::Enter),
            Some(Effect::SelectModel("claude-sonnet-4-5".into()))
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
        app.workspace_files = vec!["Cargo.toml".into(), "src/main.rs".into(), "src/lib.rs".into()];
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
        app.set_model_catalog(vec!["deepseek-reasoner".into(), "deepseek-chat".into()]);
        for ch in "/or".chars() {
            app.handle_key(UiKey::Char(ch));
        }
        assert_eq!(app.palette_matches()[0].label, "/orch");
        app.handle_key(UiKey::Tab);
        assert_eq!(app.input.text, "/orch ");
        assert!(app.palette.is_some(), "level-2 /orch subcommands should appear");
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
        app.set_model_catalog(vec!["claude-sonnet-4-5".into()]);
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
        app.handle_key(UiKey::Right);
        app.handle_key(UiKey::Down);
        assert_eq!(
            app.handle_key(UiKey::Enter),
            Some(Effect::SelectOrchModel {
                role: "planner".into(),
                spec: "claude-sonnet-4-5:low".into(),
            })
        );
    }

    #[test]
    fn wheel_scroll_navigates_palette_and_modals_without_scrolling_transcript() {
        let mut app = app();
        app.set_model_catalog(vec!["m1".into(), "m2".into(), "m3".into()]);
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
                model: Some("claude-sonnet-4-5".into()),
                orch_enabled: true,
                planner: None,
                executor: None,
                mode: Some("plan".into()),
                swarm_active: false,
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
        app.ingest(UiEvent::Turns {
            mode: None,
            turns: vec![TurnView {
                node_id: "u1".into(),
                parent_id: None,
                reply_node_id: Some("a1".into()),
                index: 1,
                prompt: "fix bug".into(),
                timestamp_ms: 1000,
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
            Some(Modal::MessageActions { turn_index: 0, selected: 0 })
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
    }
}
