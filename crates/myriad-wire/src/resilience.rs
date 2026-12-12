//! Rate limiting, retry with exponential backoff, and budget breaking.
//!
//! One [`Resilience`] value is shared by all providers of a process so the
//! token bucket and budget are global across all concurrent requests.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::{RequestBuilder, Response, StatusCode};
use tokio::sync::Mutex as AsyncMutex;

use crate::error::{Result, WireError};
use crate::protocol::Usage;

/// Exponential backoff policy for retryable failures (429/503/5xx).
#[derive(Debug, Clone)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 3,
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(8),
        }
    }
}

impl RetryPolicy {
    /// Delay before retry number `attempt` (0-based).
    pub fn delay(&self, attempt: u32) -> Duration {
        let millis = self.base_delay.as_millis() as u64 * 2u64.pow(attempt.min(10));
        Duration::from_millis(millis.min(self.max_delay.as_millis() as u64))
    }

    /// Delay with full jitter in `[delay/2, delay]`, to avoid thundering
    /// herds when many workers hit a 429 at the same time.
    pub fn jittered_delay(&self, attempt: u32) -> Duration {
        let base = self.delay(attempt).as_millis() as u64;
        if base == 0 {
            return Duration::ZERO;
        }
        let floor = base / 2;
        let spread = base - floor + 1;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.subsec_nanos() as u64)
            .unwrap_or(0);
        Duration::from_millis(floor + nanos % spread)
    }

    /// Whether an HTTP status should be retried.
    pub fn retryable(status: StatusCode) -> bool {
        matches!(
            status,
            StatusCode::TOO_MANY_REQUESTS
                | StatusCode::SERVICE_UNAVAILABLE
                | StatusCode::INTERNAL_SERVER_ERROR
                | StatusCode::BAD_GATEWAY
                | StatusCode::GATEWAY_TIMEOUT
        )
    }
}

/// Classic token bucket.
#[derive(Debug)]
pub struct TokenBucket {
    capacity: f64,
    tokens: f64,
    refill_per_sec: f64,
    last: Instant,
}

impl TokenBucket {
    pub fn new(capacity: f64, refill_per_sec: f64) -> Self {
        Self {
            capacity,
            tokens: capacity,
            refill_per_sec,
            last: Instant::now(),
        }
    }

    /// Reserve `n` tokens, returning how long the caller must wait.
    pub fn take(&mut self, n: f64) -> Duration {
        self.refill();
        self.tokens -= n;
        if self.tokens >= 0.0 || self.refill_per_sec <= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(-self.tokens / self.refill_per_sec)
        }
    }

    fn refill(&mut self) {
        let elapsed = self.last.elapsed().as_secs_f64();
        self.last = Instant::now();
        self.tokens = (self.tokens + elapsed * self.refill_per_sec).min(self.capacity);
    }
}

/// Hard token budget for the whole process.
#[derive(Debug)]
pub struct Budget {
    limit: u64,
    spent: u64,
}

impl Budget {
    pub fn new(limit: u64) -> Self {
        Self { limit, spent: 0 }
    }

    pub fn limit(&self) -> u64 {
        self.limit
    }

    pub fn spent(&self) -> u64 {
        self.spent
    }

    pub fn remaining(&self) -> u64 {
        self.limit.saturating_sub(self.spent)
    }

    /// Fail once the budget is exhausted.
    pub fn ensure(&self) -> Result<()> {
        if self.spent >= self.limit {
            return Err(WireError::BudgetExceeded {
                spent: self.spent,
                limit: self.limit,
            });
        }
        Ok(())
    }

    /// Account for a completed request.
    pub fn record(&mut self, usage: &Usage) {
        self.spent = self.spent.saturating_add(usage.total());
    }
}

/// Shared resilience configuration.
#[derive(Debug, Clone, Default)]
pub struct Resilience {
    pub retry: RetryPolicy,
    pub limiter: Option<Arc<AsyncMutex<TokenBucket>>>,
    pub budget: Option<Arc<Mutex<Budget>>>,
}

impl Resilience {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_limiter(mut self, bucket: TokenBucket) -> Self {
        self.limiter = Some(Arc::new(AsyncMutex::new(bucket)));
        self
    }

    pub fn with_budget(mut self, budget: Budget) -> Self {
        self.budget = Some(Arc::new(Mutex::new(budget)));
        self
    }

    /// Wait until one request token is available.
    pub async fn acquire(&self) {
        if let Some(limiter) = &self.limiter {
            let wait = {
                let mut bucket = limiter.lock().await;
                bucket.take(1.0)
            };
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
        }
    }

    pub fn check_budget(&self) -> Result<()> {
        match &self.budget {
            Some(budget) => budget
                .lock()
                .map_err(|_| WireError::Provider("budget lock poisoned".to_string()))?
                .ensure(),
            None => Ok(()),
        }
    }

    pub fn record_usage(&self, usage: &Usage) {
        if let Some(budget) = &self.budget
            && let Ok(mut budget) = budget.lock()
        {
            budget.record(usage);
        }
    }

    /// Send a request, retrying retryable failures with exponential backoff.
    pub async fn send<F>(&self, make: F) -> Result<Response>
    where
        F: Fn() -> RequestBuilder,
    {
        // Fail fast on an exhausted budget before waiting on the limiter.
        self.check_budget()?;
        self.acquire().await;

        let mut attempt = 0;
        loop {
            match make().send().await {
                Ok(response) if response.status().is_success() => return Ok(response),
                Ok(response) => {
                    let status = response.status();
                    if !RetryPolicy::retryable(status) || attempt >= self.retry.max_retries {
                        let text = response.text().await.unwrap_or_default();
                        return Err(WireError::Provider(format!("{status}: {text}")));
                    }
                    // Honour `Retry-After` when the server provides it.
                    let retry_after = response
                        .headers()
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(|value| value.to_str().ok())
                        .and_then(|value| value.parse::<u64>().ok())
                        .map(Duration::from_secs);
                    let delay = self.retry.jittered_delay(attempt);
                    tokio::time::sleep(retry_after.map_or(delay, |after| after.max(delay))).await;
                    attempt += 1;
                }
                Err(error) => {
                    if attempt >= self.retry.max_retries {
                        return Err(error.into());
                    }
                    tokio::time::sleep(self.retry.jittered_delay(attempt)).await;
                    attempt += 1;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_and_caps() {
        let policy = RetryPolicy {
            max_retries: 5,
            base_delay: Duration::from_millis(100),
            max_delay: Duration::from_millis(500),
        };
        assert_eq!(policy.delay(0), Duration::from_millis(100));
        assert_eq!(policy.delay(1), Duration::from_millis(200));
        assert_eq!(policy.delay(2), Duration::from_millis(400));
        assert_eq!(policy.delay(3), Duration::from_millis(500));
        assert!(RetryPolicy::retryable(StatusCode::TOO_MANY_REQUESTS));
        assert!(!RetryPolicy::retryable(StatusCode::BAD_REQUEST));
        let jittered = policy.jittered_delay(2);
        assert!(jittered >= Duration::from_millis(200) && jittered <= Duration::from_millis(400));
    }

    #[test]
    fn token_bucket_blocks_when_empty() {
        let mut bucket = TokenBucket::new(1.0, 1.0);
        assert_eq!(bucket.take(1.0), Duration::ZERO);
        let wait = bucket.take(1.0);
        assert!(wait > Duration::ZERO && wait <= Duration::from_secs(1));
    }

    #[test]
    fn budget_hard_stops() {
        let mut budget = Budget::new(10);
        assert!(budget.ensure().is_ok());
        budget.record(&Usage {
            input_tokens: 7,
            output_tokens: 4,
            ..Usage::default()
        });
        assert_eq!(budget.spent(), 11);
        assert!(matches!(
            budget.ensure(),
            Err(WireError::BudgetExceeded { .. })
        ));
        assert_eq!(budget.remaining(), 0);
    }
}
