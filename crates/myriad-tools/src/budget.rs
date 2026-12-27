//! One ledger per user turn, shared by all model slots and child agents.
use std::sync::{Arc, Mutex};
use tokio::time::Instant;
#[derive(Debug)]
pub struct Budget {
    remaining_calls: Mutex<u64>,
    pub deadline: Option<Instant>,
    remaining_tokens: Mutex<u64>,
    workers: Arc<tokio::sync::Semaphore>,
}
fn limit(key: &str) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(u64::MAX)
}
impl Default for Budget {
    fn default() -> Self {
        Self {
            deadline: Instant::now()
                .checked_add(std::time::Duration::from_secs(limit("MYRIAD_MAX_SECONDS"))),
            remaining_calls: limit("MYRIAD_MAX_TOOL_CALLS").into(),
            remaining_tokens: limit("MYRIAD_MAX_TOKENS").into(),
            workers: Arc::new(tokio::sync::Semaphore::new(
                limit("MYRIAD_MAX_WORKERS").min(tokio::sync::Semaphore::MAX_PERMITS as u64)
                    as usize,
            )),
        }
    }
}
impl Budget {
    pub fn worker(&self) -> Result<tokio::sync::OwnedSemaphorePermit, &'static str> {
        self.workers
            .clone()
            .try_acquire_owned()
            .map_err(|_| "shared worker limit reached")
    }
    pub fn charge(&self, tokens: u64) {
        let mut left = self.remaining_tokens.lock().unwrap();
        *left = left.saturating_sub(tokens);
    }
    pub fn exhausted_tokens(&self) -> bool {
        *self.remaining_tokens.lock().unwrap() == 0
    }
    pub fn exhausted(&self) -> bool {
        self.exhausted_tokens() || self.deadline.is_some_and(|d| Instant::now() >= d)
    }
    pub fn reserve_calls(&self, n: u64) -> bool {
        let mut left = self.remaining_calls.lock().unwrap();
        if *left < n {
            return false;
        }
        *left -= n;
        true
    }
}
#[test]
fn ledger_is_shared() {
    let budget = Arc::new(Budget {
        deadline: None,
        remaining_tokens: 20.into(),
        remaining_calls: 3.into(),
        workers: Arc::new(tokio::sync::Semaphore::new(1)),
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
