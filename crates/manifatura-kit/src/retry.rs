//! Retrying model calls that failed for a reason that may pass.

use std::time::Duration;

use manifatura_core::{ErrorKind, Hooks, hook};

/// A `ModelError` hook with the defaults of [`Retry`]: retries rate limits, the provider failing
/// on its side, and network failures, three times, waiting about 2 s, then 4 s, then 8 s.
pub fn retry() -> Hooks {
    Retry::default().hooks()
}

/// Which failed model calls [`retry`] retries, how often, and how long it waits first.
///
/// The providers send each request once and retry nothing: retrying is the app's, with this
/// hook or one of its own. It retries [`ErrorKind::RateLimited`], [`ErrorKind::Server`] and
/// [`ErrorKind::Network`], whether the request failed or the stream broke after the reply had
/// started; other failures reach the next hook, such as
/// [`compaction::on_overflow`](crate::compaction::on_overflow) for a context overflow.
///
/// The wait doubles from `first` up to `max`, and is jittered: each is between half and all of
/// that, so clients that failed together don't retry together. When the provider asked for a
/// wait ([`ProviderError::retry_after`](manifatura_core::ProviderError::retry_after)), it waits
/// that long instead, and gives up if that is longer than `max`. Aborting the turn during the
/// wait ends it at once, as aborted. Each retry is a model call, which the loop bounds as it
/// does any other.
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

    /// The longest wait before retry `attempt`, counting from 1.
    fn ceiling(&self, attempt: usize) -> Duration {
        let doublings = u32::try_from(attempt.saturating_sub(1)).unwrap_or(u32::MAX);
        self.first
            .checked_mul(2u32.saturating_pow(doublings))
            .map_or(self.max, |d| d.min(self.max))
    }

    /// The wait before retry `attempt`: between half and all of its ceiling, at random.
    fn wait(&self, attempt: usize) -> Duration {
        let ceiling = self.ceiling(attempt);
        ceiling / 2 + ceiling.mul_f64(random() / 2.0)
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
                let wait = match e.error.retry_after {
                    Some(asked) if asked > policy.max => return hook::Recover::Fail,
                    Some(asked) => asked,
                    None => policy.wait(e.attempt),
                };
                // On an abort, stop waiting: the loop sees the abort before calling again, so
                // the turn ends as aborted, not failed.
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = cx.abort().aborted() => {}
                }
                hook::Recover::Retry
            }
        })
    }
}

/// A number in `[0, 1)`, different each call: enough to spread retries, with no dependency.
fn random() -> f64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    (h.finish() >> 11) as f64 / (1u64 << 53) as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ceiling_doubles_up_to_max() {
        let r = Retry::default().backoff(Duration::from_secs(2), Duration::from_secs(10));
        let ceilings: Vec<u64> = (1..=5).map(|a| r.ceiling(a).as_secs()).collect();
        assert_eq!(ceilings, [2, 4, 8, 10, 10]);
        assert_eq!(r.ceiling(500), Duration::from_secs(10));
    }

    #[test]
    fn the_wait_is_between_half_and_all_of_the_ceiling() {
        let r = Retry::default().backoff(Duration::from_secs(8), Duration::from_secs(8));
        let waits: Vec<Duration> = (0..200).map(|_| r.wait(1)).collect();
        assert!(
            waits
                .iter()
                .all(|w| *w >= Duration::from_secs(4) && *w <= Duration::from_secs(8))
        );
        // Spread out, not one value.
        assert!(waits.iter().any(|w| *w != waits[0]));
    }
}
