//! Task DAG and state machine.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub type TaskId = String;

/// Lifecycle of one swarm task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Pending,
    Running,
    Waiting,
    Verifying,
    Merged,
    Failed,
}

impl TaskStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Verifying => "verifying",
            Self::Merged => "merged",
            Self::Failed => "failed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "pending" => Self::Pending,
            "running" => Self::Running,
            "waiting" => Self::Waiting,
            "verifying" => Self::Verifying,
            "merged" => Self::Merged,
            "failed" => Self::Failed,
            _ => return None,
        })
    }

    /// Legal transitions of the state machine.
    pub fn can_transition_to(self, next: TaskStatus) -> bool {
        use TaskStatus::*;
        matches!(
            (self, next),
            (Pending, Running)
                | (Running, Waiting | Verifying | Failed)
                | (Waiting, Running | Failed)
                | (Verifying, Running | Merged | Failed)
                | (Failed, Pending | Verifying)
        )
    }
}

/// One unit of work.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: TaskId,
    pub title: String,
    pub deps: Vec<TaskId>,
    pub status: TaskStatus,
    pub worker: Option<String>,
    pub worktree: Option<String>,
}

#[derive(Debug, Error)]
pub enum TaskError {
    #[error("unknown task `{0}`")]
    Unknown(TaskId),
    #[error("invalid transition for `{id}`: {from:?} -> {to:?}")]
    InvalidTransition {
        id: TaskId,
        from: TaskStatus,
        to: TaskStatus,
    },
    #[error("task `{id}` has unmerged dependencies: {deps:?}")]
    Blocked { id: TaskId, deps: Vec<TaskId> },
}

/// Dependency graph of tasks.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct TaskGraph {
    tasks: BTreeMap<TaskId, Task>,
}

impl TaskGraph {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, id: impl Into<TaskId>, title: impl Into<String>, deps: Vec<TaskId>) {
        let id = id.into();
        self.tasks.insert(
            id.clone(),
            Task {
                id,
                title: title.into(),
                deps,
                status: TaskStatus::Pending,
                worker: None,
                worktree: None,
            },
        );
    }

    pub fn get(&self, id: &str) -> Option<&Task> {
        self.tasks.get(id)
    }

    pub fn tasks(&self) -> impl Iterator<Item = &Task> {
        self.tasks.values()
    }

    pub fn len(&self) -> usize {
        self.tasks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    /// Pending tasks whose dependencies are all merged.
    pub fn ready(&self) -> Vec<&Task> {
        self.tasks
            .values()
            .filter(|task| task.status == TaskStatus::Pending)
            .filter(|task| {
                task.deps.iter().all(|dep| {
                    self.tasks
                        .get(dep)
                        .is_some_and(|task| task.status == TaskStatus::Merged)
                })
            })
            .collect()
    }

    /// Move a task to a new state, enforcing the state machine.
    pub fn transition(&mut self, id: &str, next: TaskStatus) -> Result<(), TaskError> {
        let task = self
            .tasks
            .get(id)
            .ok_or_else(|| TaskError::Unknown(id.to_string()))?;
        if !task.status.can_transition_to(next) {
            return Err(TaskError::InvalidTransition {
                id: id.to_string(),
                from: task.status,
                to: next,
            });
        }
        if next == TaskStatus::Running && task.status == TaskStatus::Pending {
            let blocked: Vec<TaskId> = task
                .deps
                .iter()
                .filter(|dep| {
                    !self
                        .tasks
                        .get(*dep)
                        .is_some_and(|task| task.status == TaskStatus::Merged)
                })
                .cloned()
                .collect();
            if !blocked.is_empty() {
                return Err(TaskError::Blocked {
                    id: id.to_string(),
                    deps: blocked,
                });
            }
        }
        self.tasks.get_mut(id).expect("checked above").status = next;
        Ok(())
    }

    /// Restore a persisted status without replaying transitions.
    pub fn restore_status(&mut self, id: &str, status: TaskStatus) {
        if let Some(task) = self.tasks.get_mut(id) {
            task.status = status;
        }
    }

    /// Attach a worker + worktree while running.
    pub fn assign(&mut self, id: &str, worker: impl Into<String>, worktree: impl Into<String>) {
        if let Some(task) = self.tasks.get_mut(id) {
            task.worker = Some(worker.into());
            task.worktree = Some(worktree.into());
        }
    }

    pub fn counts(&self) -> BTreeMap<String, usize> {
        let mut counts = BTreeMap::new();
        for task in self.tasks.values() {
            *counts.entry(task.status.as_str().to_string()).or_insert(0) += 1;
        }
        counts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn respects_dependencies() {
        let mut graph = TaskGraph::new();
        graph.add("a", "first", vec![]);
        graph.add("b", "second", vec!["a".into()]);
        assert_eq!(graph.ready().len(), 1);
        assert!(matches!(
            graph.transition("b", TaskStatus::Running),
            Err(TaskError::Blocked { .. })
        ));

        graph.transition("a", TaskStatus::Running).unwrap();
        graph.transition("a", TaskStatus::Verifying).unwrap();
        graph.transition("a", TaskStatus::Merged).unwrap();
        assert_eq!(graph.ready().len(), 1);
        graph.transition("b", TaskStatus::Running).unwrap();
    }

    #[test]
    fn rejects_invalid_transitions() {
        let mut graph = TaskGraph::new();
        graph.add("a", "first", vec![]);
        assert!(graph.transition("a", TaskStatus::Merged).is_err());
        assert!(graph.transition("missing", TaskStatus::Running).is_err());
        graph.transition("a", TaskStatus::Running).unwrap();
        graph.transition("a", TaskStatus::Failed).unwrap();
        graph.transition("a", TaskStatus::Pending).unwrap();
    }
}
