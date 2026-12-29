//! One ledger per user turn, shared by all model slots and child agents.
use std::sync::{Arc, Mutex};
use tokio::time::Instant;

/// Default concurrent swarm/total workers per user turn.
pub const DEFAULT_MAX_WORKERS: u64 = 9;

/// Default concurrent child subagents per user turn.
pub const DEFAULT_MAX_SUBAGENTS: u64 = 4;

/// Declarative per-turn budget limits (from `config.toml`).
///
/// `None` or `Some(0)` means unlimited for every field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetSpec {
    /// Max concurrent child agents + swarm workers. `None` or `Some(0)` = unlimited.
    pub max_workers: Option<u64>,
    /// Max concurrent child subagents. `None` or `Some(0)` = unlimited.
    pub max_subagents: Option<u64>,
    /// Max tool calls per user turn. `None` or `Some(0)` = unlimited.
    pub max_tool_calls: Option<u64>,
    /// Max cumulative input+output tokens per user turn. `None` or `Some(0)` = unlimited.
    pub max_tokens: Option<u64>,
    /// Max wall-clock seconds per user turn. `None` or `Some(0)` = unlimited.
    pub max_seconds: Option<u64>,
}

impl Default for BudgetSpec {
    fn default() -> Self {
        Self {
            max_workers: Some(DEFAULT_MAX_WORKERS),
            max_subagents: Some(DEFAULT_MAX_SUBAGENTS),
            max_tool_calls: None,
            max_tokens: None,
            max_seconds: None,
        }
    }
}

#[derive(Debug)]
pub struct Budget {
    remaining_calls: Mutex<u64>,
    pub deadline: Option<Instant>,
    remaining_tokens: Mutex<u64>,
    workers: Arc<tokio::sync::Semaphore>,
    subagents: Arc<tokio::sync::Semaphore>,
    subagent_limit: usize,
}

fn resolve_limit(env_key: &str, configured: Option<u64>) -> u64 {
    let raw = std::env::var(env_key)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .or(configured);
    match raw {
        Some(0) | None => u64::MAX,
        Some(n) => n,
    }
}

impl Default for Budget {
    fn default() -> Self {
        Self::from_spec(&BudgetSpec::default())
    }
}

impl Budget {
    /// Build a per-turn budget from `spec`, with `MYRIAD_MAX_*` env vars taking precedence.
    /// Both `None` and `Some(0)` mean unlimited.
    pub fn from_spec(spec: &BudgetSpec) -> Self {
        let max_secs = resolve_limit("MYRIAD_MAX_SECONDS", spec.max_seconds);
        let deadline = if max_secs == u64::MAX {
            None
        } else {
            Instant::now().checked_add(std::time::Duration::from_secs(max_secs))
        };
        let max_workers = resolve_limit("MYRIAD_MAX_WORKERS", spec.max_workers)
            .min(tokio::sync::Semaphore::MAX_PERMITS as u64) as usize;
        let raw_subagents = resolve_limit("MYRIAD_MAX_SUBAGENTS", spec.max_subagents);
        let subagent_permits = raw_subagents.min(tokio::sync::Semaphore::MAX_PERMITS as u64) as usize;
        let subagent_limit = if raw_subagents == u64::MAX {
            usize::MAX
        } else {
            subagent_permits
        };
        Self {
            deadline,
            remaining_calls: resolve_limit("MYRIAD_MAX_TOOL_CALLS", spec.max_tool_calls).into(),
            remaining_tokens: resolve_limit("MYRIAD_MAX_TOKENS", spec.max_tokens).into(),
            workers: Arc::new(tokio::sync::Semaphore::new(max_workers)),
            subagents: Arc::new(tokio::sync::Semaphore::new(subagent_permits)),
            subagent_limit,
        }
    }

    pub fn available_workers(&self) -> usize {
        self.workers.available_permits()
    }

    pub fn worker(&self) -> Result<tokio::sync::OwnedSemaphorePermit, &'static str> {
        self.workers
            .clone()
            .try_acquire_owned()
            .map_err(|_| "shared worker limit reached")
    }

    pub fn subagent(
        &self,
    ) -> Result<
        (
            tokio::sync::OwnedSemaphorePermit,
            tokio::sync::OwnedSemaphorePermit,
        ),
        &'static str,
    > {
        let sub = self
            .subagents
            .clone()
            .try_acquire_owned()
            .map_err(|_| "subagent limit reached")?;
        let worker = self
            .workers
            .clone()
            .try_acquire_owned()
            .map_err(|_| "shared worker limit reached")?;
        Ok((sub, worker))
    }

    pub fn subagent_limit(&self) -> usize {
        self.subagent_limit
    }

    pub fn charge(&self, tokens: u64) {
        let mut left = self.remaining_tokens.lock().unwrap();
        if *left != u64::MAX {
            *left = left.saturating_sub(tokens);
        }
    }
    pub fn exhausted_tokens(&self) -> bool {
        *self.remaining_tokens.lock().unwrap() == 0
    }
    pub fn exhausted(&self) -> bool {
        self.exhausted_tokens() || self.deadline.is_some_and(|d| Instant::now() >= d)
    }
    pub fn reserve_calls(&self, n: u64) -> bool {
        let mut left = self.remaining_calls.lock().unwrap();
        if *left == u64::MAX {
            return true;
        }
        if *left < n {
            return false;
        }
        *left -= n;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ledger_is_shared() {
        let budget = Arc::new(Budget {
            deadline: None,
            remaining_tokens: 20.into(),
            remaining_calls: 3.into(),
            workers: Arc::new(tokio::sync::Semaphore::new(1)),
            subagents: Arc::new(tokio::sync::Semaphore::new(1)),
            subagent_limit: 1,
        });
        let child = budget.clone();
        let permit = child.worker().unwrap();
        assert!(budget.worker().is_err());
        drop(permit);
        assert!(budget.worker().is_ok());
        assert!(child.reserve_calls(2));
        assert!(!budget.reserve_calls(2));
        assert!(budget.reserve_calls(1));
        child.charge(22);
        assert!(budget.exhausted());
    }

    #[test]
    fn default_spec_caps_workers_at_nine_and_subagents_at_four() {
        let budget = Budget::from_spec(&BudgetSpec::default());
        assert_eq!(budget.subagent_limit(), 4);

        let subs: Vec<_> = (0..4).map(|_| budget.subagent().unwrap()).collect();
        assert!(budget.subagent().is_err());
        // Active subagents also consume shared worker permits (9 - 4 = 5 left).
        let workers: Vec<_> = (0..5).map(|_| budget.worker().unwrap()).collect();
        assert!(budget.worker().is_err());

        drop(workers);
        drop(subs);

        let all_workers: Vec<_> = (0..9).map(|_| budget.worker().unwrap()).collect();
        assert!(budget.worker().is_err());
        drop(all_workers);

        assert!(budget.deadline.is_none());
        assert!(budget.reserve_calls(10_000));
        budget.charge(10_000_000);
        assert!(!budget.exhausted());
    }

    #[test]
    fn zero_means_unlimited_not_exhausted() {
        let spec = BudgetSpec {
            max_workers: Some(0),
            max_subagents: Some(0),
            max_tool_calls: Some(0),
            max_tokens: Some(0),
            max_seconds: Some(0),
        };
        let budget = Budget::from_spec(&spec);
        assert_eq!(budget.subagent_limit(), usize::MAX);
        assert!(budget.deadline.is_none());
        assert!(!budget.exhausted());
        assert!(budget.reserve_calls(100));
        budget.charge(1_000_000);
        assert!(!budget.exhausted_tokens());
        let _permits: Vec<_> = (0..16).map(|_| budget.worker().unwrap()).collect();
        let _subs: Vec<_> = (0..6).map(|_| budget.subagent().unwrap()).collect();
    }

    #[test]
    fn positive_spec_values_are_enforced() {
        let spec = BudgetSpec {
            max_workers: Some(2),
            max_subagents: Some(1),
            max_tool_calls: Some(3),
            max_tokens: Some(50),
            max_seconds: Some(60),
        };
        let budget = Budget::from_spec(&spec);
        assert!(budget.deadline.is_some());
        assert_eq!(budget.subagent_limit(), 1);
        let _s1 = budget.subagent().unwrap();
        assert!(budget.subagent().is_err());
        let _p2 = budget.worker().unwrap();
        assert!(budget.worker().is_err());
        assert!(budget.reserve_calls(2));
        assert!(!budget.reserve_calls(2));
        assert!(budget.reserve_calls(1));
        assert!(!budget.exhausted_tokens());
        budget.charge(50);
        assert!(budget.exhausted_tokens());
        assert!(budget.exhausted());
    }
}
