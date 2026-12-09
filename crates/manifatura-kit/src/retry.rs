//! Retrying model calls that failed for a reason that may pass.

use std::time::Duration;

use manifatura_core::{ErrorKind, Hooks, hook};

/// A `ModelError` hook with the defaults of [`Retry`]: retries rate limits, the provider failing
/// on its side, and network failures, three times, waiting 2 s, then 4 s, then 8 s.
pub fn retry() -> Hooks {
    Retry::default().hooks()
}

/// Which failed model calls [`retry`] retries, how often, and how long it waits first.
///
/// The providers already retry a request a few times before a reply starts. This covers what
/// they can't: a stream that breaks after the reply has started, and an outage that outlasts
/// their attempts. It retries [`ErrorKind::RateLimited`], [`ErrorKind::Server`] and
/// [`ErrorKind::Network`]; other failures reach the next hook, such as
/// [`compaction::on_overflow`](crate::compaction::on_overflow) for a context overflow.
///
/// The wait doubles from `first` up to `max`. Aborting the turn during the wait ends it at once,
/// as aborted. Each retry is a model call, which the loop bounds as it does any other.
///
/// ```
/// use std::time::Duration;
/// use manifatura_core::Agent;
/// use manifatura_kit::Retry;
///
/// let agent = Agent::new("You help.")
///     .hooks(Retry::default().attempts(5).backoff(Duration::from_secs(1), Duration::from_secs(60)).hooks());
/// let simple = Agent::new("You help.").hooks(manifatura_kit::retry());
/// ```
#[derive(Clone, Debug)]
pub struct Retry {
    attempts: usize,
    first: Duration,
    max: Duration,
}

impl Default for Retry {
    /// Three retries, waiting 2 s, doubling up to 30 s.
    fn default() -> Self {
        Self {
            attempts: 3,
            first: Duration::from_secs(2),
            max: Duration::from_secs(30),
        }
    }
}

impl Retry {
    /// Retries before the turn fails with the error (default 3). They count the turn's failed
    /// calls, as [`hook::ModelError::attempt`] does.
    pub fn attempts(mut self, n: usize) -> Self {
        self.attempts = n;
        self
    }

    /// The wait before the first retry, doubling each time up to `max` (default 2 s and 30 s).
    pub fn backoff(mut self, first: Duration, max: Duration) -> Self {
        self.first = first;
        self.max = max.max(first);
        self
    }

    /// The wait before retry `attempt`, counting from 1.
    fn wait(&self, attempt: usize) -> Duration {
        let doublings = u32::try_from(attempt.saturating_sub(1)).unwrap_or(u32::MAX);
        self.first
            .checked_mul(2u32.saturating_pow(doublings))
            .map_or(self.max, |d| d.min(self.max))
    }

    /// The `ModelError` hook.
    pub fn hooks(&self) -> Hooks {
        let policy = self.clone();
        Hooks::new().on(move |e: hook::ModelError, cx| {
            let policy = policy.clone();
            async move {
                let passing = matches!(
                    e.error.kind,
                    ErrorKind::RateLimited | ErrorKind::Server | ErrorKind::Network
                );
                if !passing || e.attempt > policy.attempts {
                    return hook::Recover::Fail;
                }
                // On an abort, stop waiting: the loop sees the abort before calling again, so
                // the turn ends as aborted, not failed.
                tokio::select! {
                    _ = tokio::time::sleep(policy.wait(e.attempt)) => {}
                    _ = cx.abort().aborted() => {}
                }
                hook::Recover::Retry
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wait_doubles_up_to_max() {
        let r = Retry::default().backoff(Duration::from_secs(2), Duration::from_secs(10));
        let waits: Vec<u64> = (1..=5).map(|a| r.wait(a).as_secs()).collect();
        assert_eq!(waits, [2, 4, 8, 10, 10]);
        assert_eq!(r.wait(500), Duration::from_secs(10));
    }
}
