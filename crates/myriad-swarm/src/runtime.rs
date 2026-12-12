//! Swarm runtime: concurrent workers in isolated worktrees, wired to the
//! mailbox (steer/kill) and the board, gated by the verifier before merge.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Context;
use tokio::sync::{mpsc::UnboundedReceiver, watch};
use tokio::task::JoinHandle;

use crate::board::{Board, BoardEvent};
use crate::mailbox::{Envelope, Mailbox, MessageKind};
use crate::task::{TaskGraph, TaskStatus};
use crate::verifier::{VerificationReport, Verifier};
use crate::worktree::{Worktree, WorktreePool};

/// Shared, bounded log of a worker's streamed output.
///
/// Lines carry a monotonic seq (starting at 1). `since` cursors are seq
/// values, not retained-vector indices: draining old lines for the bound
/// must not shift what a client's cursor means (the old index semantics
/// permanently dropped a segment after the first drain).
#[derive(Clone, Default)]
pub struct WorkerLog(Arc<Mutex<WorkerLogState>>);

#[derive(Default)]
struct WorkerLogState {
    lines: Vec<(u64, String)>,
    /// Seq of the most recently pushed line (0 = nothing pushed yet).
    last_seq: u64,
}

impl WorkerLog {
    pub fn push(&self, line: impl Into<String>) {
        let mut state = self.0.lock().unwrap();
        state.last_seq += 1;
        let seq = state.last_seq;
        state.lines.push((seq, line.into()));
        if state.lines.len() > 2000 {
            state.lines.drain(..500);
        }
    }

    /// Lines with seq greater than `since` (0 returns everything retained).
    pub fn snapshot(&self, since: u64) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .lines
            .iter()
            .filter(|(seq, _)| *seq > since)
            .map(|(_, line)| line.clone())
            .collect()
    }

    /// Like [`Self::snapshot`], plus the cursor to pass as `since` next time.
    pub fn snapshot_with_cursor(&self, since: u64) -> (Vec<String>, u64) {
        let state = self.0.lock().unwrap();
        let lines = state
            .lines
            .iter()
            .filter(|(seq, _)| *seq > since)
            .map(|(_, line)| line.clone())
            .collect();
        (lines, state.last_seq.max(since))
    }

    /// Seq of the latest pushed line (0 when empty).
    pub fn cursor(&self) -> u64 {
        self.0.lock().unwrap().last_seq
    }

    pub fn len(&self) -> usize {
        self.0.lock().unwrap().lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Everything a worker needs to run in its isolated worktree.
pub struct WorkerContext {
    pub task_id: String,
    pub worktree: Worktree,
    pub mailbox: UnboundedReceiver<Envelope>,
    pub kill: watch::Receiver<bool>,
    pub pause: watch::Receiver<bool>,
    pub model: watch::Receiver<String>,
    pub log: WorkerLog,
}

/// Runtime-side record of a spawned worker.
#[derive(Clone)]
struct WorkerHandle {
    branch: String,
    path: PathBuf,
    kill: watch::Sender<bool>,
    pause: watch::Sender<bool>,
    model: watch::Sender<String>,
    log: WorkerLog,
}

/// Coordinates tasks, workers, the board and the verifier gate.
pub struct SwarmRuntime {
    graph: Mutex<TaskGraph>,
    mailbox: Mailbox,
    board: Board,
    pool: WorktreePool,
    verifier: Verifier,
    workers: Mutex<HashMap<String, WorkerHandle>>,
    finished: Arc<Mutex<HashSet<String>>>,
}

impl SwarmRuntime {
    pub fn new(repo: impl Into<PathBuf>, verifier: Verifier) -> anyhow::Result<Self> {
        Ok(Self {
            graph: Mutex::new(TaskGraph::new()),
            mailbox: Mailbox::new(),
            board: Board::new(),
            pool: WorktreePool::new(repo),
            verifier,
            workers: Mutex::new(HashMap::new()),
            finished: Arc::new(Mutex::new(HashSet::new())),
        })
    }

    pub fn graph(&self) -> std::sync::MutexGuard<'_, TaskGraph> {
        self.graph.lock().unwrap()
    }

    pub fn add_task(&self, id: &str, title: &str, deps: Vec<String>) {
        self.graph.lock().unwrap().add(id, title, deps);
        self.board.publish("task.added", Some(id), title);
    }

    pub fn ready(&self) -> Vec<String> {
        self.graph
            .lock()
            .unwrap()
            .ready()
            .iter()
            .map(|task| task.id.clone())
            .collect()
    }

    pub fn board_delta(&self, since: u64) -> Vec<BoardEvent> {
        self.board.delta(since)
    }

    /// Publish to the single shared board (in-place workers included, so
    /// board seqs stay one monotonic sequence for cursor consumers).
    pub fn publish_board(&self, kind: &str, task_id: Option<&str>, message: impl Into<String>) {
        self.board.publish(kind, task_id, message);
    }

    /// Spawn a worker for `task_id` in a fresh worktree.
    pub fn spawn_worker<F, Fut>(
        &self,
        task_id: &str,
        branch: &str,
        parent: Option<&str>,
        worker: F,
    ) -> anyhow::Result<JoinHandle<anyhow::Result<String>>>
    where
        F: FnOnce(WorkerContext) -> Fut + Send + 'static,
        Fut: Future<Output = anyhow::Result<String>> + Send,
    {
        let worker_name = format!("worker-{task_id}");
        // Reserve the task (Running + deps-merged check) *before* creating
        // the worktree: pool.create force-deletes any existing worktree for
        // the branch, so creating first and failing the transition here
        // would destroy a still-running worker's directory. On create
        // failure, roll the reservation back to Failed so it stays visible.
        {
            let mut graph = self.graph.lock().unwrap();
            graph.transition(task_id, TaskStatus::Running)?;
        }
        let worktree = match self.pool.create(branch, "HEAD") {
            Ok(worktree) => worktree,
            Err(err) => {
                let _ = self
                    .graph
                    .lock()
                    .unwrap()
                    .transition(task_id, TaskStatus::Failed);
                return Err(err);
            }
        };
        {
            let mut graph = self.graph.lock().unwrap();
            graph.assign(task_id, &worker_name, worktree.path.display().to_string());
        }
        let inbox = self.mailbox.register(&worker_name);
        if let Some(parent) = parent {
            self.mailbox.set_parent(&worker_name, parent);
        }
        let (kill_tx, kill_rx) = watch::channel(false);
        let (pause_tx, pause_rx) = watch::channel(false);
        let (model_tx, model_rx) = watch::channel(String::new());
        let log = WorkerLog::default();
        self.workers.lock().unwrap().insert(
            worker_name,
            WorkerHandle {
                branch: branch.to_string(),
                path: worktree.path.clone(),
                kill: kill_tx,
                pause: pause_tx,
                model: model_tx,
                log: log.clone(),
            },
        );
        self.board
            .publish("worker.spawned", Some(task_id), format!("branch {branch}"));

        let task_id = task_id.to_string();
        self.finished.lock().unwrap().remove(&task_id);
        let task_id_finished = task_id.clone();
        let finished = Arc::clone(&self.finished);
        Ok(tokio::spawn(async move {
            let result = worker(WorkerContext {
                task_id,
                worktree,
                mailbox: inbox,
                kill: kill_rx,
                pause: pause_rx,
                model: model_rx,
                log,
            })
            .await;
            finished.lock().unwrap().insert(task_id_finished);
            result
        }))
    }

    pub fn worker_finished(&self, task_id: &str) -> bool {
        self.finished.lock().unwrap().contains(task_id)
    }

    /// Single-point steer of one running worker.
    pub fn steer(&self, task_id: &str, instruction: &str) -> bool {
        let delivered = self
            .mailbox
            .steer(&format!("worker-{task_id}"), "lead", instruction)
            == 1;
        if delivered {
            self.board.publish(
                "mailbox.steer",
                Some(task_id),
                format!("steer: {instruction}"),
            );
        }
        delivered
    }

    pub fn message(&self, task_id: &str, content: &str) -> bool {
        let delivered = self.mailbox.send(
            "lead",
            Some(&format!("worker-{task_id}")),
            MessageKind::Message,
            content,
        ) == 1;
        if delivered {
            self.board.publish(
                "mailbox.message",
                Some(task_id),
                format!("message: {content}"),
            );
        }
        delivered
    }

    /// Pause a worker at its next turn boundary.
    pub fn pause(&self, task_id: &str) -> bool {
        self.workers
            .lock()
            .unwrap()
            .get(&format!("worker-{task_id}"))
            .is_some_and(|handle| handle.pause.send(true).is_ok())
    }

    /// Resume a paused worker.
    pub fn resume(&self, task_id: &str) -> bool {
        self.workers
            .lock()
            .unwrap()
            .get(&format!("worker-{task_id}"))
            .is_some_and(|handle| handle.pause.send(false).is_ok())
    }

    /// Hot-swap the model used by a worker on its next turn.
    pub fn set_model(&self, task_id: &str, model: &str) -> bool {
        self.workers
            .lock()
            .unwrap()
            .get(&format!("worker-{task_id}"))
            .is_some_and(|handle| handle.model.send(model.to_string()).is_ok())
    }

    /// Snapshot of a worker's streamed log plus its current model/pause
    /// state. `since` is a seq cursor (see [`WorkerLog`]); the returned
    /// cursor is the one to pass next time.
    pub fn worker_log(
        &self,
        task_id: &str,
        since: u64,
    ) -> Option<(Vec<String>, u64, String, bool)> {
        let workers = self.workers.lock().unwrap();
        let handle = workers.get(&format!("worker-{task_id}"))?;
        let (lines, cursor) = handle.log.snapshot_with_cursor(since);
        Some((
            lines,
            cursor,
            handle.model.borrow().clone(),
            *handle.pause.borrow(),
        ))
    }

    /// Current uncommitted diff of a worker's isolated worktree.
    pub fn worker_diff(&self, task_id: &str) -> anyhow::Result<String> {
        let worktree = {
            let workers = self.workers.lock().unwrap();
            let handle = workers
                .get(&format!("worker-{task_id}"))
                .with_context(|| format!("no worker for task `{task_id}`"))?;
            Worktree {
                path: handle.path.clone(),
                branch: handle.branch.clone(),
            }
        };
        self.pool.diff(&worktree)
    }

    /// Ask a worker to stop at its next checkpoint.
    pub fn kill(&self, task_id: &str) {
        if let Some(handle) = self
            .workers
            .lock()
            .unwrap()
            .get(&format!("worker-{task_id}"))
        {
            let _ = handle.kill.send(true);
        }
        self.board
            .publish("worker.killed", Some(task_id), "kill requested");
    }

    /// Verifier gate: real diff + checks, then commit, merge and reclaim.
    pub fn verify_and_merge(
        &self,
        task_id: &str,
        target: &str,
    ) -> anyhow::Result<VerificationReport> {
        let worker_name = format!("worker-{task_id}");
        let handle = self
            .workers
            .lock()
            .unwrap()
            .get(&worker_name)
            .cloned()
            .with_context(|| format!("no worker for task `{task_id}`"))?;
        let worktree = Worktree {
            path: handle.path.clone(),
            branch: handle.branch.clone(),
        };

        self.graph
            .lock()
            .unwrap()
            .transition(task_id, TaskStatus::Verifying)?;
        let report = self.verifier.verify_worktree(&worktree.path);
        if !report.passed() {
            self.graph
                .lock()
                .unwrap()
                .transition(task_id, TaskStatus::Failed)?;
            self.board
                .publish("verify.failed", Some(task_id), report.diff_stat.clone());
            return Ok(report);
        }

        self.pool
            .commit_all(&worktree, &format!("task {task_id}"))?;
        self.pool.merge(&worktree, target)?;
        self.pool.release(&worktree, true)?;
        self.graph
            .lock()
            .unwrap()
            .transition(task_id, TaskStatus::Merged)?;
        self.workers.lock().unwrap().remove(&worker_name);
        self.mailbox.unregister(&worker_name);
        self.board
            .publish("verify.merged", Some(task_id), report.diff_stat.clone());
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;

    use super::*;
    use crate::verifier::CheckSpec;

    fn init_repo(dir: &Path) {
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "-b", "main"]);
        std::fs::write(dir.join("base.txt"), "base\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-m", "base"]);
    }

    #[tokio::test]
    async fn concurrent_workers_verify_merge_and_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        let runtime = SwarmRuntime::new(
            dir.path(),
            Verifier::new(vec![CheckSpec::new("ok", "true")]),
        )
        .unwrap();
        runtime.add_task("a", "write a", vec![]);
        runtime.add_task("b", "write b", vec![]);

        let handle_a = runtime
            .spawn_worker("a", "worker/a", None, |ctx| async move {
                tokio::fs::write(ctx.worktree.path.join("a.txt"), "A\n").await?;
                Ok("a done".to_string())
            })
            .unwrap();
        let handle_b = runtime
            .spawn_worker("b", "worker/b", None, |ctx| async move {
                tokio::fs::write(ctx.worktree.path.join("b.txt"), "B\n").await?;
                Ok("b done".to_string())
            })
            .unwrap();

        assert_eq!(handle_a.await.unwrap().unwrap(), "a done");
        assert_eq!(handle_b.await.unwrap().unwrap(), "b done");

        let report_a = runtime.verify_and_merge("a", "main").unwrap();
        let report_b = runtime.verify_and_merge("b", "main").unwrap();
        assert!(report_a.passed() && report_b.passed());
        assert!(dir.path().join("a.txt").exists() && dir.path().join("b.txt").exists());

        let merged = runtime
            .board_delta(0)
            .iter()
            .filter(|event| event.kind == "verify.merged")
            .count();
        assert_eq!(merged, 2);
        let seqs: Vec<u64> = runtime
            .board_delta(0)
            .iter()
            .map(|event| event.seq)
            .collect();
        assert!(
            seqs.windows(2).all(|pair| pair[0] < pair[1]),
            "monotonic board"
        );
    }

    #[tokio::test]
    async fn pause_resume_model_and_log() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        let runtime = SwarmRuntime::new(
            dir.path(),
            Verifier::new(vec![CheckSpec::new("ok", "true")]),
        )
        .unwrap();
        runtime.add_task("c", "controlled", vec![]);
        let handle = runtime
            .spawn_worker("c", "worker/c", None, |ctx| async move {
                ctx.log.push("started");
                let mut pause = ctx.pause;
                pause.changed().await?;
                ctx.log.push(format!("paused={}", *pause.borrow()));
                let mut model = ctx.model;
                model.changed().await?;
                ctx.log.push(format!("model={}", model.borrow().clone()));
                Ok("done".to_string())
            })
            .unwrap();

        assert!(runtime.pause("c"));
        assert!(runtime.set_model("c", "model-2"));
        assert_eq!(handle.await.unwrap().unwrap(), "done");

        let (lines, _cursor, model, paused) = runtime.worker_log("c", 0).unwrap();
        assert!(
            lines.iter().any(|line| line.contains("paused=true")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.contains("model=model-2")),
            "{lines:?}"
        );
        assert_eq!(model, "model-2");
        assert!(paused);
        assert!(runtime.worker_log("c", 0).is_some());
    }

    #[tokio::test]
    async fn steer_reaches_running_worker() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        let runtime = SwarmRuntime::new(
            dir.path(),
            Verifier::new(vec![CheckSpec::new("ok", "true")]),
        )
        .unwrap();
        runtime.add_task("s", "steerable", vec![]);
        let handle = runtime
            .spawn_worker("s", "worker/s", Some("lead"), |mut ctx| async move {
                let envelope = ctx.mailbox.recv().await.context("steer envelope")?;
                Ok(envelope.content)
            })
            .unwrap();
        assert!(runtime.steer("s", "focus on tests"));
        assert_eq!(handle.await.unwrap().unwrap(), "focus on tests");
    }

    #[test]
    fn worker_log_seq_cursor_survives_drain() {
        let log = WorkerLog::default();
        for i in 1..=2500 {
            log.push(format!("line-{i}"));
        }
        // Bound drained the first 500; seqs of retained lines are 501..=2500.
        assert_eq!(log.len(), 2000);
        assert_eq!(log.cursor(), 2500);

        // A cursor taken before the drain still means "after seq N":
        // the first post-drain poll returns exactly the retained tail
        // beyond it, and the next cursor resumes without loss or replay.
        let (lines, cursor) = log.snapshot_with_cursor(2000);
        assert_eq!(lines.len(), 500);
        assert_eq!(lines.first().unwrap(), "line-2001");
        assert_eq!(cursor, 2500);

        let (lines, cursor) = log.snapshot_with_cursor(cursor);
        assert!(lines.is_empty());
        assert_eq!(cursor, 2500);

        log.push("line-2501");
        let (lines, _) = log.snapshot_with_cursor(2500);
        assert_eq!(lines, vec!["line-2501"]);
    }
}
