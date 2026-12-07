//! Terminal-independent application state and key handling.

/// Worker lifecycle as shown in the board.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerStatus {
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerView {
    pub id: String,
    pub status: WorkerStatus,
    pub model: String,
    pub tokens: u64,
    pub last_message: String,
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
    CtrlC,
}

/// TUI application state.
#[derive(Debug, Default)]
pub struct App {
    pub workers: Vec<WorkerView>,
    pub selected: usize,
    pub board: Vec<String>,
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

    /// Append to the swarm board, keeping the last 500 lines.
    pub fn push_board(&mut self, line: impl Into<String>) {
        self.board.push(line.into());
        if self.board.len() > 500 {
            self.board.remove(0);
        }
    }

    /// Handle a key; returns a submitted input line when Enter is pressed.
    pub fn handle_key(&mut self, key: UiKey) -> Option<String> {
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
                (!line.trim().is_empty()).then_some(line)
            }
            UiKey::Up => {
                self.selected = self.selected.saturating_sub(1);
                None
            }
            UiKey::Down => {
                if self.selected + 1 < self.workers.len() {
                    self.selected += 1;
                }
                None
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
        WorkerView {
            id: id.into(),
            status: WorkerStatus::Running,
            model: "m".into(),
            tokens: 0,
            last_message: String::new(),
        }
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
        assert_eq!(app.selected_worker().unwrap().id, "a");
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
        assert_eq!(app.handle_key(UiKey::Enter).as_deref(), Some("steer "));
        assert!(app.input.is_empty());
        assert!(
            app.handle_key(UiKey::Enter).is_none(),
            "empty lines are ignored"
        );
        app.handle_key(UiKey::CtrlC);
        assert!(app.should_quit);
    }
}
