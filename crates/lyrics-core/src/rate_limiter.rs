use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::MutexExt;

#[derive(Debug, Clone)]
pub struct RateLimitConfig {
    pub requests_per_minute: u32,
    pub requests_per_day: u32, // 0 = unlimited
    pub base_interval: Duration,
    pub max_backoff: Duration,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            requests_per_minute: 60,
            requests_per_day: 0,
            base_interval: Duration::from_millis(500),
            max_backoff: Duration::from_secs(60),
        }
    }
}

pub struct AdaptiveRateLimiter {
    config: RateLimitConfig,
    state: Mutex<RateLimiterState>,
}

struct RateLimiterState {
    minute_timestamps: Vec<Instant>,
    daily_count: u32,
    daily_reset: Instant,
    current_interval: Duration,
    next_slot: Instant,
    cooldown_until: Option<Instant>,
}

impl AdaptiveRateLimiter {
    pub fn new(config: RateLimitConfig) -> Self {
        let now = Instant::now();
        Self {
            config: config.clone(),
            state: Mutex::new(RateLimiterState {
                minute_timestamps: Vec::new(),
                daily_count: 0,
                daily_reset: now + Duration::from_secs(86400),
                current_interval: config.base_interval,
                next_slot: now,
                cooldown_until: None,
            }),
        }
    }

    pub fn wait(&self) {
        let dummy = std::sync::atomic::AtomicBool::new(false);
        let _ = self.wait_cancellable(&dummy);
    }

    pub fn wait_cancellable(&self, cancelled: &std::sync::atomic::AtomicBool) -> bool {
        loop {
            if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                return false;
            }
            let mut state = self.state.lock_ignore_poison();
            let now = Instant::now();

            // prune old timestamps
            state
                .minute_timestamps
                .retain(|&ts| now.duration_since(ts) < Duration::from_secs(60));

            // Check daily limit
            if self.config.requests_per_day > 0 {
                if now >= state.daily_reset {
                    state.daily_count = 0;
                    state.daily_reset = now + Duration::from_secs(86400);
                }
                if state.daily_count >= self.config.requests_per_day {
                    drop(state);
                    if sleep_cancellable(Duration::from_secs(1), cancelled) {
                        return false;
                    }
                    continue;
                }
            }

            // Check per-minute capacity
            if state.minute_timestamps.len() >= self.config.requests_per_minute as usize {
                if let Some(&oldest) = state.minute_timestamps.first() {
                    let expiry = oldest + Duration::from_secs(60);
                    if now < expiry {
                        let sleep_dur = expiry.duration_since(now);
                        drop(state);
                        if sleep_cancellable(sleep_dur, cancelled) {
                            return false;
                        }
                        continue;
                    }
                }
            }

            // Check current_interval
            if now < state.next_slot {
                let sleep_dur = state.next_slot.duration_since(now);
                drop(state);
                if sleep_cancellable(sleep_dur, cancelled) {
                    return false;
                }
                continue;
            }

            // All checks passed
            state.minute_timestamps.push(now);
            state.daily_count += 1;
            state.next_slot = now + state.current_interval;
            return true;
        }
    }

    /// How long the provider asked us to stay away for, if it is still cooling
    /// down. `None` when there is no active cooldown.
    ///
    /// A provider can answer `429` with an enormous `Retry-After` (Megalobiz:
    /// `44408` seconds once the daily quota is gone). That is a *cooldown*, not a
    /// per-request delay, so it is tracked separately from `next_slot`: blocking
    /// `next_slot` for 12 hours would stall every later track in the batch.
    pub fn cooldown_remaining(&self) -> Option<Duration> {
        let state = self.state.lock_ignore_poison();
        let until = state.cooldown_until?;
        until.checked_duration_since(Instant::now())
    }

    pub fn penalize(&self, retry_after: Option<Duration>) {
        let mut state = self.state.lock_ignore_poison();
        let now = Instant::now();
        if let Some(dur) = retry_after {
            state.cooldown_until = Some(now + dur);
            state.current_interval = dur.min(self.config.max_backoff);
            state.next_slot = now + state.current_interval;
        } else {
            state.current_interval = (state.current_interval * 2).min(self.config.max_backoff);
            state.next_slot = now + state.current_interval;
        }
    }

    pub fn relax(&self) {
        let mut state = self.state.lock_ignore_poison();
        state.cooldown_until = None;
        let current_secs = state.current_interval.as_secs_f64();
        let new_secs = current_secs * 0.9;
        let mut new_interval = Duration::from_secs_f64(new_secs);
        if new_interval < self.config.base_interval {
            new_interval = self.config.base_interval;
        }
        state.current_interval = new_interval;
    }

    pub fn is_available(&self) -> bool {
        if self.config.requests_per_day == 0 {
            return true;
        }
        let mut state = self.state.lock_ignore_poison();
        let now = Instant::now();
        if now >= state.daily_reset {
            state.daily_count = 0;
            state.daily_reset = now + Duration::from_secs(86400);
        }
        state.daily_count < self.config.requests_per_day
    }
}

pub fn sleep_cancellable(dur: Duration, cancelled: &std::sync::atomic::AtomicBool) -> bool {
    let step = Duration::from_millis(50);
    let mut remaining = dur;
    while remaining > Duration::ZERO {
        if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            return true;
        }
        let chunk = remaining.min(step);
        std::thread::sleep(chunk);
        remaining = remaining.saturating_sub(chunk);
    }
    cancelled.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_relax_and_penalize() {
        let config = RateLimitConfig::default();
        let limiter = AdaptiveRateLimiter::new(config.clone());
        limiter.penalize(None);
        {
            let state = limiter.state.lock_ignore_poison();
            assert_eq!(state.current_interval, Duration::from_millis(1000));
        }

        limiter.relax();
        {
            let state = limiter.state.lock_ignore_poison();
            assert_eq!(state.current_interval, Duration::from_millis(900));
        }
    }

    #[test]
    fn large_retry_after_sets_cooldown_without_blocking_next_slot() {
        let config = RateLimitConfig {
            max_backoff: Duration::from_secs(30),
            ..Default::default()
        };
        let limiter = AdaptiveRateLimiter::new(config);

        // Megalobiz's 12-hour Retry-After after the daily quota is exhausted.
        limiter.penalize(Some(Duration::from_secs(44408)));

        let remaining = limiter
            .cooldown_remaining()
            .expect("a large retry-after must arm a cooldown");
        assert!(
            remaining > Duration::from_secs(3600),
            "cooldown must outlive an hour, got {remaining:?}"
        );

        let state = limiter.state.lock_ignore_poison();
        assert!(
            state.current_interval <= Duration::from_secs(30),
            "current_interval must stay within max_backoff, got {:?}",
            state.current_interval
        );
        assert!(
            state.next_slot <= Instant::now() + Duration::from_secs(31),
            "next_slot must not be parked 12 hours out, got {:?}",
            state.next_slot
        );
    }

    #[test]
    fn test_is_available() {
        let config = RateLimitConfig {
            requests_per_day: 1,
            ..Default::default()
        };
        let limiter = AdaptiveRateLimiter::new(config);
        assert!(limiter.is_available());
        limiter.wait();
        assert!(!limiter.is_available());
    }

    #[test]
    fn test_wait_cancellable() {
        let config = RateLimitConfig {
            base_interval: Duration::from_secs(10),
            ..Default::default()
        };
        let limiter = AdaptiveRateLimiter::new(config);
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        assert!(!limiter.wait_cancellable(&cancelled));
    }
}
