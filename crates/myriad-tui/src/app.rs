//! Terminal-independent application state, hotkeys and event ingestion.

use myriad_swarm::BoardEvent;

use crate::client::WorkerLogUpdate;

/// Worker lifecycle as shown in the board.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkerStatus {
    #[default]
    Idle,
    Running,
    Waiting,
    Verifying,
    Merged,
    Failed,
}

impl WorkerStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Verifying => "verifying",
            Self::Merged => "merged",
            Self::Failed => "failed",
        }
    }
}

/// One row of the worker board.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WorkerView {
    pub id: String,
    pub status: WorkerStatus,
    pub model: String,
    pub models: Vec<String>,
    pub model_index: usize,
    pub paused: bool,
    pub tokens: u64,
    pub last_message: String,
}

impl WorkerView {
    pub fn new(id: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            model: model.into(),
            ..Self::default()
        }
    }

    pub fn with_models(mut self, models: Vec<String>) -> Self {
        self.models = models;
        self.model_index = 0;
        self
    }
}

/// Normalised key events (crossterm is mapped to this in the runner).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiKey {
    Char(char),
    Enter,
    Backspace,
    Esc,
    Up,
    Down,
    F2,
    F3,
    F4,
    CtrlC,
}

/// Side effects requested by the UI; the runner forwards them to myriadd.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppAction {
    Submit(String),
    Steer { worker: String, instruction: String },
    Pause { worker: String },
    Resume { worker: String },
    SwitchModel { worker: String, model: String },
}

/// TUI application state.
#[derive(Debug, Default)]
pub struct App {
    pub workers: Vec<WorkerView>,
    pub selected: usize,
    pub board: Vec<String>,
    pub board_cursor: u64,
    pub diff: String,
    pub token_budget: Option<u64>,
    pub tokens_used: u64,
    pub worker_log: Vec<String>,
    pub log_cursor: usize,
    pub input: String,
    pub should_quit: bool,
}

impl App {
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert or update a worker row.
    pub fn upsert_worker(&mut self, worker: WorkerView) {
        match self
            .workers
            .iter()
            .position(|existing| existing.id == worker.id)
        {
            Some(index) => self.workers[index] = worker,
            None => self.workers.push(worker),
        }
    }

    pub fn selected_worker(&self) -> Option<&WorkerView> {
        self.workers.get(self.selected)
    }

    pub fn selected_worker_mut(&mut self) -> Option<&mut WorkerView> {
        self.workers.get_mut(self.selected)
    }

    pub fn set_budget(&mut self, budget: u64) {
        self.token_budget = Some(budget);
    }

    /// Fraction of the token budget consumed, clamped to `[0, 1]`.
    pub fn budget_ratio(&self) -> f64 {
        match self.token_budget {
            Some(budget) if budget > 0 => (self.tokens_used as f64 / budget as f64).clamp(0.0, 1.0),
            _ => 0.0,
        }
    }

    pub fn budget_label(&self) -> String {
        match self.token_budget {
            Some(budget) => format!("{} / {} tokens", self.tokens_used, budget),
            None => format!("{} tokens", self.tokens_used),
        }
    }

    /// Merge an incremental log snapshot for the selected worker.
    pub fn ingest_worker_log(&mut self, update: WorkerLogUpdate) {
        self.log_cursor += update.lines.len();
        self.worker_log.extend(update.lines);
        if self.worker_log.len() > 2000 {
            let excess = self.worker_log.len() - 2000;
            self.worker_log.drain(..excess);
        }
        if let Some(worker) = self.selected_worker_mut() {
            worker.paused = update.paused;
            if !update.model.is_empty() {
                worker.model = update.model;
            }
        }
    }

    fn reset_log(&mut self) {
        self.worker_log.clear();
        self.log_cursor = 0;
    }

    /// Replace the diff pane content (unified diff text).
    pub fn set_diff(&mut self, diff: impl Into<String>) {
        self.diff = diff.into();
    }

    /// Append to the swarm board, keeping the last 500 lines.
    pub fn push_board(&mut self, line: impl Into<String>) {
        self.board.push(line.into());
        if self.board.len() > 500 {
            self.board.remove(0);
        }
    }

    /// Merge one daemon board event: update the cursor, board and worker row.
    pub fn ingest_board_event(&mut self, event: &BoardEvent) {
        self.board_cursor = self.board_cursor.max(event.seq);
        self.push_board(format!("{} {}: {}", event.seq, event.kind, event.message));
        let Some(task_id) = &event.task_id else {
            return;
        };
        let worker_id = format!("worker-{task_id}");
        let index = self
            .workers
            .iter()
            .position(|worker| worker.id == worker_id || worker.id == *task_id);
        let Some(index) = index else {
            return;
        };
        let worker = &mut self.workers[index];
        worker.last_message = event.message.clone();
        match event.kind.as_str() {
            "worker.spawned" => worker.status = WorkerStatus::Running,
            "worker.killed" => {
                worker.status = WorkerStatus::Failed;
                worker.paused = false;
            }
            "verify.failed" => {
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

    /// Handle a key; returns an action for the runner to dispatch.
    pub fn handle_key(&mut self, key: UiKey) -> Option<AppAction> {
        match key {
            UiKey::Char(c) => {
                self.input.push(c);
                None
            }
            UiKey::Backspace => {
                self.input.pop();
                None
            }
            UiKey::Enter => {
                let line = std::mem::take(&mut self.input);
                (!line.trim().is_empty()).then_some(AppAction::Submit(line))
            }
            UiKey::Up => {
                if self.selected > 0 {
                    self.selected -= 1;
                    self.reset_log();
                }
                None
            }
            UiKey::Down => {
                if self.selected + 1 < self.workers.len() {
                    self.selected += 1;
                    self.reset_log();
                }
                None
            }
            UiKey::F2 => {
                let instruction = std::mem::take(&mut self.input);
                let worker = self.selected_worker()?.id.clone();
                (!instruction.trim().is_empty()).then_some(AppAction::Steer {
                    worker,
                    instruction,
                })
            }
            UiKey::F3 => {
                let worker = self.selected_worker_mut()?;
                worker.paused = !worker.paused;
                if worker.paused {
                    Some(AppAction::Pause {
                        worker: worker.id.clone(),
                    })
                } else {
                    Some(AppAction::Resume {
                        worker: worker.id.clone(),
                    })
                }
            }
            UiKey::F4 => {
                let worker = self.selected_worker_mut()?;
                if worker.models.is_empty() {
                    return None;
                }
                worker.model_index = (worker.model_index + 1) % worker.models.len();
                worker.model = worker.models[worker.model_index].clone();
                Some(AppAction::SwitchModel {
                    worker: worker.id.clone(),
                    model: worker.model.clone(),
                })
            }
            UiKey::Esc | UiKey::CtrlC => {
                self.should_quit = true;
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker(id: &str) -> WorkerView {
        WorkerView::new(id, "m")
    }

    #[test]
    fn upserts_and_navigates() {
        let mut app = App::new();
        app.upsert_worker(worker("a"));
        app.upsert_worker(worker("b"));
        app.upsert_worker(WorkerView {
            status: WorkerStatus::Merged,
            ..worker("a")
        });
        assert_eq!(app.workers.len(), 2);
        assert_eq!(app.workers[0].status, WorkerStatus::Merged);
        app.handle_key(UiKey::Down);
        assert_eq!(app.selected_worker().unwrap().id, "b");
        app.handle_key(UiKey::Down);
        assert_eq!(app.selected, 1, "clamped at the end");
    }

    #[test]
    fn edits_and_submits_input() {
        let mut app = App::new();
        for c in "steer b".chars() {
            app.handle_key(UiKey::Char(c));
        }
        app.handle_key(UiKey::Backspace);
        assert_eq!(
            app.handle_key(UiKey::Enter),
            Some(AppAction::Submit("steer ".into()))
        );
        assert!(app.input.is_empty());
        assert!(
            app.handle_key(UiKey::Enter).is_none(),
            "empty lines are ignored"
        );
    }

    #[test]
    fn hotkeys_steer_pause_and_switch_model() {
        let mut app = App::new();
        app.upsert_worker(
            WorkerView::new("worker-a", "m1").with_models(vec!["m1".into(), "m2".into()]),
        );

        for c in "check tests".chars() {
            app.handle_key(UiKey::Char(c));
        }
        assert_eq!(
            app.handle_key(UiKey::F2),
            Some(AppAction::Steer {
                worker: "worker-a".into(),
                instruction: "check tests".into()
            })
        );
        assert!(app.input.is_empty());

        assert_eq!(
            app.handle_key(UiKey::F3),
            Some(AppAction::Pause {
                worker: "worker-a".into()
            })
        );
        assert!(app.workers[0].paused);
        assert_eq!(
            app.handle_key(UiKey::F3),
            Some(AppAction::Resume {
                worker: "worker-a".into()
            })
        );
        assert!(!app.workers[0].paused);

        assert_eq!(
            app.handle_key(UiKey::F4),
            Some(AppAction::SwitchModel {
                worker: "worker-a".into(),
                model: "m2".into()
            })
        );
        assert_eq!(app.workers[0].model, "m2");
    }

    #[test]
    fn budget_and_log_ingestion() {
        let mut app = App::new();
        app.upsert_worker(WorkerView::new("worker-a", "m1"));
        app.set_budget(200);
        app.tokens_used = 50;
        assert!((app.budget_ratio() - 0.25).abs() < f64::EPSILON);
        assert_eq!(app.budget_label(), "50 / 200 tokens");

        app.ingest_worker_log(WorkerLogUpdate {
            lines: vec!["thinking".into(), "editing".into()],
            model: "m2".into(),
            paused: true,
        });
        assert_eq!(app.log_cursor, 2);
        assert_eq!(app.worker_log.len(), 2);
        assert_eq!(app.workers[0].model, "m2");
        assert!(app.workers[0].paused);

        app.ingest_worker_log(WorkerLogUpdate {
            lines: vec!["more".into()],
            ..Default::default()
        });
        assert_eq!(app.log_cursor, 3);
    }

    #[test]
    fn ingests_board_events_into_worker_and_cursor() {
        let mut app = App::new();
        app.upsert_worker(worker("worker-a"));
        app.ingest_board_event(&BoardEvent {
            seq: 7,
            kind: "verify.merged".into(),
            task_id: Some("a".into()),
            message: "task a merged".into(),
        });
        assert_eq!(app.board_cursor, 7);
        assert_eq!(app.workers[0].status, WorkerStatus::Merged);
        assert_eq!(app.workers[0].last_message, "task a merged");
        assert!(app.board[0].contains("verify.merged"));
    }
}
