//! The requests of each API key in the last 60 seconds.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use tokio::time::Instant;

use intact_core::util::Mutex;

/// Bounds the cap of a key, and with it the times kept for each key.
pub const MAX_KEY_RPM: i64 = 100_000;

const WINDOW: Duration = Duration::from_secs(60);

#[derive(Default)]
pub struct KeyLimiter(Mutex<HashMap<String, VecDeque<Instant>>>);

impl KeyLimiter {
    /// Records a request of `key` when it made fewer than `rpm` in the minute before. Otherwise it records
    /// nothing and returns how long until the oldest of those leaves the window.
    pub fn allow(&self, key: &str, rpm: usize) -> Result<(), Duration> {
        let now = Instant::now();
        let mut seen = self.0.lock();
        let times = seen.entry(key.to_owned()).or_default();
        trim(times, now);
        if times.len() >= rpm {
            return Err(times[times.len() - rpm] + WINDOW - now);
        }
        times.push_back(now);
        Ok(())
    }

    /// The requests that `key` made in the last minute.
    pub fn count(&self, key: &str) -> usize {
        let mut seen = self.0.lock();
        let Some(times) = seen.get_mut(key) else { return 0 };
        trim(times, Instant::now());
        let count = times.len();
        if count == 0 {
            seen.remove(key);
        }
        count
    }
}

fn trim(times: &mut VecDeque<Instant>, now: Instant) {
    while times.front().is_some_and(|t| *t + WINDOW <= now) {
        times.pop_front();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn a_key_waits_for_its_oldest_request_to_leave_the_window() {
        tokio::time::pause();
        let limiter = KeyLimiter::default();
        assert!(limiter.allow("k", 2).is_ok());
        tokio::time::advance(Duration::from_secs(20)).await;
        assert!(limiter.allow("k", 2).is_ok() && limiter.allow("other", 1).is_ok());
        assert_eq!(limiter.allow("k", 2), Err(Duration::from_secs(40)));
        assert_eq!(limiter.allow("k", 1), Err(Duration::from_secs(60)));
        assert_eq!(limiter.count("k"), 2);
        tokio::time::advance(Duration::from_secs(40)).await;
        assert!(limiter.allow("k", 2).is_ok());
        tokio::time::advance(Duration::from_secs(60)).await;
        assert_eq!(limiter.count("k"), 0);
    }
}
