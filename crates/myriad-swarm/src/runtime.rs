//! Swarm runtime: concurrent workers in isolated worktrees, wired to the
//! mailbox (steer/kill) and the board, gated by the verifier before merge.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Mutex;

use anyhow::Context;
use tokio::sync::{mpsc::UnboundedReceiver, watch};
use tokio::task::JoinHandle;

use crate::board::{Board, BoardEvent};
use crate::mailbox::{Envelope, Mailbox, MessageKind};
use crate::task::{TaskGraph, TaskStatus};
use crate::verifier::{VerificationReport, Verifier};
use crate::worktree::{Worktree, WorktreePool};

/// Everything a worker needs to run in its isolated worktree.
pub struct WorkerContext {
    pub task_id: String,
    pub worktree: Worktree,
    pub mailbox: UnboundedReceiver<Envelope>,
    pub kill: watch::Receiver<bool>,
}

/// Runtime-side record of a spawned worker.
#[derive(Clone)]
struct WorkerHandle {
    branch: String,
    path: PathBuf,
    kill: watch::Sender<bool>,
}

/// Coordinates tasks, workers, the board and the verifier gate.
pub struct SwarmRuntime {
    graph: Mutex<TaskGraph>,
    mailbox: Mailbox,
    board: Board,
    pool: WorktreePool,
    verifier: Verifier,
    workers: Mutex<HashMap<String, WorkerHandle>>,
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
        let worktree = self.pool.create(branch, "HEAD")?;
        let worker_name = format!("worker-{task_id}");
        {
            let mut graph = self.graph.lock().unwrap();
            graph.transition(task_id, TaskStatus::Running)?;
            graph.assign(task_id, &worker_name, worktree.path.display().to_string());
        }
        let inbox = self.mailbox.register(&worker_name);
        if let Some(parent) = parent {
            self.mailbox.set_parent(&worker_name, parent);
        }
        let (kill_tx, kill_rx) = watch::channel(false);
        self.workers.lock().unwrap().insert(
            worker_name,
            WorkerHandle {
                branch: branch.to_string(),
                path: worktree.path.clone(),
                kill: kill_tx,
            },
        );
        self.board
            .publish("worker.spawned", Some(task_id), format!("branch {branch}"));

        let task_id = task_id.to_string();
        Ok(tokio::spawn(async move {
            worker(WorkerContext {
                task_id,
                worktree,
                mailbox: inbox,
                kill: kill_rx,
            })
            .await
        }))
    }

    /// Single-point steer of one running worker.
    pub fn steer(&self, task_id: &str, instruction: &str) -> bool {
        self.mailbox
            .steer(&format!("worker-{task_id}"), "lead", instruction)
            == 1
    }

    pub fn message(&self, task_id: &str, content: &str) -> bool {
        self.mailbox.send(
            "lead",
            Some(&format!("worker-{task_id}")),
            MessageKind::Message,
            content,
        ) == 1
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
}
