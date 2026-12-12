//! Automatic Task DAG scheduler with bounded concurrency, retries and model fallback.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

use crate::task::{TaskGraph, TaskId, TaskStatus};

/// Retry and fallback policy for scheduled tasks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchedulePolicy {
    /// Maximum number of concurrent tasks.
    pub max_concurrency: usize,
    /// Retries per task after the initial attempt (0 = no retries).
    pub max_retries: u32,
    /// Ordered model ladder: attempt 0 uses index 0, retry 1 uses index 1, etc.
    pub model_ladder: Vec<String>,
}

impl Default for SchedulePolicy {
    fn default() -> Self {
        Self {
            max_concurrency: 3,
            max_retries: 1,
            model_ladder: vec!["default".to_string()],
        }
    }
}

impl SchedulePolicy {
    /// Pick the model for `attempt` (0-based), clamping to the last fallback model.
    pub fn model_for_attempt(&self, attempt: u32) -> &str {
        if self.model_ladder.is_empty() {
            return "default";
        }
        let idx = (attempt as usize).min(self.model_ladder.len() - 1);
        &self.model_ladder[idx]
    }
}

/// Outcome of running a full DAG through [`Scheduler`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleReport {
    pub merged: Vec<TaskId>,
    pub failed: Vec<TaskId>,
    /// Tasks that never became ready: a dependency failed permanently, is
    /// missing from the graph, or is part of a cycle. They are neither
    /// merged nor failed — reporting only the first two would silently
    /// present an incomplete DAG as finished.
    #[serde(default)]
    pub blocked: Vec<TaskId>,
    pub attempts: BTreeMap<TaskId, u32>,
}

/// Drives a [`TaskGraph`] to completion, dispatching dependency-ready tasks in
/// parallel waves with retry + fallback model downgrade.
pub struct Scheduler {
    policy: SchedulePolicy,
}

impl Scheduler {
    pub fn new(policy: SchedulePolicy) -> Self {
        Self { policy }
    }

    /// Execute `graph` using `runner(task_id, attempt, model)`.
    ///
    /// A returning `Ok(())` transitions `Running -> Verifying -> Merged`;
    /// an `Err(_)` transitions `Running -> Failed` and, when retries remain,
    /// `Failed -> Pending` for the next wave with the fallback model.
    pub async fn run<F, Fut>(
        &self,
        graph: &mut TaskGraph,
        runner: F,
    ) -> anyhow::Result<ScheduleReport>
    where
        F: Fn(TaskId, u32, String) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let runner = Arc::new(runner);
        let semaphore = Arc::new(Semaphore::new(self.policy.max_concurrency.max(1)));
        let mut attempts: BTreeMap<TaskId, u32> = BTreeMap::new();
        let mut permanently_failed: Vec<TaskId> = Vec::new();
        let mut merged: Vec<TaskId> = Vec::new();

        loop {
            let ready: Vec<TaskId> = graph
                .ready()
                .into_iter()
                .map(|task| task.id.clone())
                .collect();
            if ready.is_empty() {
                break;
            }

            let mut handles = Vec::with_capacity(ready.len());
            for task_id in ready {
                let attempt = *attempts.get(&task_id).unwrap_or(&0);
                let model = self.policy.model_for_attempt(attempt).to_string();
                graph.transition(&task_id, TaskStatus::Running)?;
                attempts.insert(task_id.clone(), attempt + 1);

                let permit = Arc::clone(&semaphore).acquire_owned().await?;
                let runner = Arc::clone(&runner);
                let id_for_task = task_id.clone();
                handles.push((
                    task_id,
                    attempt,
                    tokio::spawn(async move {
                        let _permit = permit;
                        runner(id_for_task, attempt, model).await
                    }),
                ));
            }

            for (task_id, attempt, handle) in handles {
                let outcome = match handle.await {
                    Ok(result) => result,
                    Err(join_err) => Err(anyhow::anyhow!("task panicked: {join_err}")),
                };
                match outcome {
                    Ok(()) => {
                        graph.transition(&task_id, TaskStatus::Verifying)?;
                        graph.transition(&task_id, TaskStatus::Merged)?;
                        merged.push(task_id);
                    }
                    Err(_) => {
                        graph.transition(&task_id, TaskStatus::Failed)?;
                        if attempt < self.policy.max_retries {
                            graph.transition(&task_id, TaskStatus::Pending)?;
                        } else {
                            permanently_failed.push(task_id);
                        }
                    }
                }
            }
        }

        // Whatever is left unmerged and unfailed is blocked (failed dep,
        // missing dep, or cycle): surface it instead of dropping it.
        let blocked: Vec<TaskId> = graph
            .tasks()
            .filter(|task| {
                task.status != TaskStatus::Merged && !permanently_failed.contains(&task.id)
            })
            .map(|task| task.id.clone())
            .collect();

        Ok(ScheduleReport {
            merged,
            failed: permanently_failed,
            blocked,
            attempts,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[tokio::test]
    async fn schedules_dag_waves_and_retries_with_fallback_model() {
        let mut graph = TaskGraph::new();
        graph.add("a", "first", vec![]);
        graph.add("b", "second", vec![]);
        graph.add("c", "depends on a and b", vec!["a".into(), "b".into()]);

        let seen: Arc<Mutex<Vec<(String, u32, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);

        let scheduler = Scheduler::new(SchedulePolicy {
            max_concurrency: 2,
            max_retries: 1,
            model_ladder: vec!["fast-model".into(), "strong-fallback".into()],
        });

        let report = scheduler
            .run(&mut graph, move |id, attempt, model| {
                let seen = Arc::clone(&seen_clone);
                async move {
                    seen.lock().unwrap().push((id.clone(), attempt, model));
                    // Task `b` fails on first attempt, succeeds on retry with fallback model.
                    if id == "b" && attempt == 0 {
                        anyhow::bail!("transient failure");
                    }
                    Ok(())
                }
            })
            .await
            .unwrap();

        assert!(report.failed.is_empty());
        assert_eq!(report.merged.len(), 3);
        assert_eq!(report.attempts["a"], 1);
        assert_eq!(report.attempts["b"], 2);
        assert_eq!(report.attempts["c"], 1);

        let log = seen.lock().unwrap();
        assert!(
            log.iter().any(|(id, attempt, model)| id == "b"
                && *attempt == 1
                && model == "strong-fallback")
        );
    }

    #[tokio::test]
    async fn dependents_of_failed_or_missing_tasks_are_reported_blocked() {
        let mut graph = TaskGraph::new();
        graph.add("a", "always fails", vec![]);
        graph.add("b", "depends on a", vec!["a".into()]);
        graph.add("c", "depends on missing", vec!["ghost".into()]);
        graph.add("d", "independent", vec![]);

        let scheduler = Scheduler::new(SchedulePolicy {
            max_concurrency: 2,
            max_retries: 0,
            model_ladder: vec!["only-model".into()],
        });
        let report = scheduler
            .run(&mut graph, |id, _attempt, _model| async move {
                if id == "a" {
                    anyhow::bail!("boom");
                }
                Ok(())
            })
            .await
            .unwrap();

        assert_eq!(report.merged, vec!["d"]);
        assert_eq!(report.failed, vec!["a"]);
        assert_eq!(report.blocked, vec!["b", "c"]);
    }
}
