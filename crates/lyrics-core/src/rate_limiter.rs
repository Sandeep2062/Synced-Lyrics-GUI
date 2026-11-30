use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::MutexExt;

/// A 429 whose `Retry-After` is at least this long means the upstream *daily*
/// quota is gone, not that we were briefly throttled. Treating it as a daily
/// exhaustion keeps later tracks from hammering the provider for hours.
pub(crate) const DAILY_EXHAUSTION_THRESHOLD: Duration = Duration::from_secs(1800);

/// One day, used to roll the daily quota window forward.
const DAILY_WINDOW: Duration = Duration::from_secs(86400);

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

/// The result of asking the limiter for a slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitOutcome {
    /// A slot was granted; the caller may issue the request now.
    Ready,
    /// The caller's cancellation flag was raised while waiting.
    Cancelled,
    /// The provider's daily quota is gone. `resets_in` is how long until the
    /// quota becomes usable again (quota window or upstream cooldown).
    DailyLimitReached { resets_in: Duration },
}

/// A point-in-time, read-only view of a limiter used by the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaStatus {
    pub requests_per_minute: u32,
    pub minute_used: u32,
    pub minute_remaining: u32,
    pub requests_per_day: u32,
    pub daily_used: u32,
    pub daily_remaining: Option<u32>,
    pub cooldown_seconds: Option<u64>,
    pub daily_limit_exhausted: bool,
    /// Seconds until the daily quota window rolls over, for the "resets in"
    /// countdown shown when the daily limit is spent.
    pub daily_reset_seconds: u64,
}

/// The subset of limiter state worth keeping across process restarts.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PersistedQuotaState {
    pub daily_used: u32,
    pub daily_reset_epoch_secs: u64,
    pub cooldown_until_epoch_secs: Option<u64>,
    pub daily_exhausted: bool,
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
    /// Set when the upstream daily quota is gone. Cleared when the day rolls
    /// over, the armed cooldown elapses, or `relax()` sees a successful call.
    daily_exhausted: bool,
}

/// Rolls the daily window forward and clears an exhaustion flag whose armed
/// cooldown has elapsed. Every read of the daily quota goes through this so the
/// reset behaviour is identical everywhere.
fn refresh_daily_state(state: &mut RateLimiterState, now: Instant) {
    if now >= state.daily_reset {
        state.daily_count = 0;
        state.daily_reset = now + DAILY_WINDOW;
        state.daily_exhausted = false;
    }
    if state.cooldown_until.is_some_and(|until| now >= until) {
        state.daily_exhausted = false;
    }
}

impl AdaptiveRateLimiter {
    pub fn new(config: RateLimitConfig) -> Self {
        let now = Instant::now();
        Self {
            config: config.clone(),
            state: Mutex::new(RateLimiterState {
                minute_timestamps: Vec::new(),
                daily_count: 0,
                daily_reset: now + DAILY_WINDOW,
                current_interval: config.base_interval,
                next_slot: now,
                cooldown_until: None,
                daily_exhausted: false,
            }),
        }
    }

    pub fn wait(&self) {
        let dummy = AtomicBool::new(false);
        let _ = self.acquire_slot(&dummy);
    }

    pub fn wait_cancellable(&self, cancelled: &AtomicBool) -> bool {
        matches!(self.acquire_slot(cancelled), WaitOutcome::Ready)
    }

    /// Requests a request slot, sleeping (cancellably) only for ordinary pacing
    /// delays.
    ///
    /// A spent daily quota is returned immediately as
    /// [`WaitOutcome::DailyLimitReached`] instead of sleeping forever, which is
    /// what let a batch hang for hours once a provider's quota ran out.
    pub fn acquire_slot(&self, cancelled: &AtomicBool) -> WaitOutcome {
        loop {
            if cancelled.load(Ordering::Relaxed) {
                return WaitOutcome::Cancelled;
            }

            let mut state = self.state.lock_ignore_poison();
            let now = Instant::now();
            refresh_daily_state(&mut state, now);

            if state.daily_exhausted {
                let resume_at = state
                    .cooldown_until
                    .filter(|&until| until > now)
                    .map_or(state.daily_reset, |until| until.max(state.daily_reset));
                let resets_in = resume_at.saturating_duration_since(now);
                return WaitOutcome::DailyLimitReached { resets_in };
            }

            // Check daily limit
            if self.config.requests_per_day > 0 && state.daily_count >= self.config.requests_per_day
            {
                let resets_in = state.daily_reset.saturating_duration_since(now);
                state.daily_exhausted = true;
                return WaitOutcome::DailyLimitReached { resets_in };
            }

            // prune old timestamps
            state
                .minute_timestamps
                .retain(|&ts| now.duration_since(ts) < Duration::from_secs(60));

            // Check per-minute capacity
            if state.minute_timestamps.len() >= self.config.requests_per_minute as usize {
                if let Some(&oldest) = state.minute_timestamps.first() {
                    let expiry = oldest + Duration::from_secs(60);
                    if now < expiry {
                        let sleep_dur = expiry.duration_since(now);
                        drop(state);
                        if sleep_cancellable(sleep_dur, cancelled) {
                            return WaitOutcome::Cancelled;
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
                    return WaitOutcome::Cancelled;
                }
                continue;
            }

            // All checks passed
            state.minute_timestamps.push(now);
            state.daily_count += 1;
            state.next_slot = now + state.current_interval;
            return WaitOutcome::Ready;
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
            if dur >= DAILY_EXHAUSTION_THRESHOLD {
                // The upstream daily quota is gone: mark it so `acquire_slot`
                // stops immediately and the UI can show "daily limit reached".
                state.daily_exhausted = true;
                state.daily_reset = now + dur;
            }
        } else {
            state.current_interval = (state.current_interval * 2).min(self.config.max_backoff);
            state.next_slot = now + state.current_interval;
        }
    }

    pub fn relax(&self) {
        let mut state = self.state.lock_ignore_poison();
        state.cooldown_until = None;
        state.daily_exhausted = false;
        let current_secs = state.current_interval.as_secs_f64();
        let new_secs = current_secs * 0.9;
        let mut new_interval = Duration::from_secs_f64(new_secs);
        if new_interval < self.config.base_interval {
            new_interval = self.config.base_interval;
        }
        state.current_interval = new_interval;
    }

    pub fn is_available(&self) -> bool {
        let mut state = self.state.lock_ignore_poison();
        let now = Instant::now();
        refresh_daily_state(&mut state, now);
        if state.daily_exhausted {
            return false;
        }
        if self.config.requests_per_day == 0 {
            return true;
        }
        state.daily_count < self.config.requests_per_day
    }

    /// A live snapshot of how much of each quota has been used.
    pub fn quota_status(&self) -> QuotaStatus {
        let mut state = self.state.lock_ignore_poison();
        let now = Instant::now();
        refresh_daily_state(&mut state, now);

        state
            .minute_timestamps
            .retain(|&ts| now.duration_since(ts) < Duration::from_secs(60));
        let minute_used = state.minute_timestamps.len() as u32;
        let minute_remaining = self.config.requests_per_minute.saturating_sub(minute_used);

        let daily_cap_reached =
            self.config.requests_per_day > 0 && state.daily_count >= self.config.requests_per_day;
        let daily_limit_exhausted = state.daily_exhausted || daily_cap_reached;
        let remaining_today = self
            .config
            .requests_per_day
            .saturating_sub(state.daily_count);
        let daily_remaining = if self.config.requests_per_day == 0 {
            None
        } else if daily_limit_exhausted {
            Some(0)
        } else {
            Some(remaining_today)
        };

        let cooldown_seconds = state
            .cooldown_until
            .and_then(|until| until.checked_duration_since(now))
            .filter(|remaining| !remaining.is_zero())
            .map(|remaining| remaining.as_secs());

        let daily_reset_seconds = state
            .daily_reset
            .checked_duration_since(now)
            .map_or(0, |remaining| remaining.as_secs());

        QuotaStatus {
            requests_per_minute: self.config.requests_per_minute,
            minute_used,
            minute_remaining,
            requests_per_day: self.config.requests_per_day,
            daily_used: state.daily_count,
            daily_remaining,
            cooldown_seconds,
            daily_limit_exhausted,
            daily_reset_seconds,
        }
    }

    /// Serialises the parts of the limiter that must survive a restart.
    pub fn export_persisted_state(&self) -> PersistedQuotaState {
        let mut state = self.state.lock_ignore_poison();
        let now = Instant::now();
        let now_epoch_secs = epoch_secs_now();
        refresh_daily_state(&mut state, now);

        let cooldown_until_epoch_secs = state.cooldown_until.map(|until| {
            let remaining = until.saturating_duration_since(now);
            now_epoch_secs + remaining.as_secs()
        });
        let reset_remaining = state.daily_reset.saturating_duration_since(now);
        let daily_reset_epoch_secs = now_epoch_secs + reset_remaining.as_secs();

        PersistedQuotaState {
            daily_used: state.daily_count,
            daily_reset_epoch_secs,
            cooldown_until_epoch_secs,
            daily_exhausted: state.daily_exhausted,
        }
    }

    /// Restores a previously exported snapshot, translating epoch seconds back
    /// into monotonic `Instant`s relative to "now".
    pub fn restore_persisted_state(&self, saved: &PersistedQuotaState) {
        let mut state = self.state.lock_ignore_poison();
        let now = Instant::now();
        let now_epoch_secs = epoch_secs_now();

        state.daily_count = saved.daily_used;
        let reset_in_secs = saved.daily_reset_epoch_secs.saturating_sub(now_epoch_secs);
        state.daily_reset = now + Duration::from_secs(reset_in_secs);

        state.cooldown_until = saved.cooldown_until_epoch_secs.and_then(|epoch| {
            let remaining = epoch.saturating_sub(now_epoch_secs);
            (remaining > 0).then_some(now + Duration::from_secs(remaining))
        });

        let cooldown_active = state.cooldown_until.is_some();
        let window_active = reset_in_secs > 0;
        state.daily_exhausted = saved.daily_exhausted && (cooldown_active || window_active);
    }
}

fn epoch_secs_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

pub fn sleep_cancellable(dur: Duration, cancelled: &AtomicBool) -> bool {
    let step = Duration::from_millis(50);
    let mut remaining = dur;
    while remaining > Duration::ZERO {
        if cancelled.load(Ordering::Relaxed) {
            return true;
        }
        let chunk = remaining.min(step);
        std::thread::sleep(chunk);
        remaining = remaining.saturating_sub(chunk);
    }
    cancelled.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fast_config(requests_per_minute: u32, requests_per_day: u32) -> RateLimitConfig {
        RateLimitConfig {
            requests_per_minute,
            requests_per_day,
            base_interval: Duration::from_millis(1),
            max_backoff: Duration::from_secs(5),
        }
    }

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
        let cancelled = AtomicBool::new(true);
        assert!(!limiter.wait_cancellable(&cancelled));
    }

    #[test]
    fn acquire_slot_reports_daily_limit_promptly() {
        let limiter = AdaptiveRateLimiter::new(fast_config(60, 1));
        let cancelled = AtomicBool::new(false);

        assert_eq!(limiter.acquire_slot(&cancelled), WaitOutcome::Ready);

        let started = Instant::now();
        match limiter.acquire_slot(&cancelled) {
            WaitOutcome::DailyLimitReached { resets_in } => {
                assert!(resets_in > Duration::ZERO);
                assert!(resets_in <= DAILY_WINDOW);
            }
            other => panic!("expected DailyLimitReached, got {other:?}"),
        }
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "a spent daily quota must not sleep, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn quota_status_reports_smooth_counts() {
        let limiter = AdaptiveRateLimiter::new(fast_config(3, 5));
        let cancelled = AtomicBool::new(false);
        for _ in 0..2 {
            assert_eq!(limiter.acquire_slot(&cancelled), WaitOutcome::Ready);
        }

        let status = limiter.quota_status();
        assert_eq!(status.requests_per_minute, 3);
        assert_eq!(status.minute_used, 2);
        assert_eq!(status.minute_remaining, 1);
        assert_eq!(status.requests_per_day, 5);
        assert_eq!(status.daily_used, 2);
        assert_eq!(status.daily_remaining, Some(3));
        assert_eq!(status.cooldown_seconds, None);
        assert!(!status.daily_limit_exhausted);
    }

    #[test]
    fn persisted_state_round_trips() {
        let config = fast_config(60, 10);
        let limiter = AdaptiveRateLimiter::new(config.clone());
        let cancelled = AtomicBool::new(false);
        for _ in 0..3 {
            assert_eq!(limiter.acquire_slot(&cancelled), WaitOutcome::Ready);
        }

        let saved = limiter.export_persisted_state();
        assert_eq!(saved.daily_used, 3);
        assert!(!saved.daily_exhausted);

        let restored = AdaptiveRateLimiter::new(config);
        restored.restore_persisted_state(&saved);
        let status = restored.quota_status();
        assert_eq!(status.daily_used, 3);
        assert_eq!(status.daily_remaining, Some(7));
        assert!(!status.daily_limit_exhausted);
    }

    #[test]
    fn persisted_daily_exhaustion_blocks_new_limiter() {
        let config = fast_config(30, 1000);
        let limiter = AdaptiveRateLimiter::new(config.clone());
        limiter.penalize(Some(Duration::from_secs(3600)));

        let saved = limiter.export_persisted_state();
        assert!(saved.daily_exhausted);

        let restored = AdaptiveRateLimiter::new(config);
        restored.restore_persisted_state(&saved);

        let started = Instant::now();
        let outcome = restored.acquire_slot(&AtomicBool::new(false));
        assert!(
            matches!(outcome, WaitOutcome::DailyLimitReached { .. }),
            "restored exhaustion must block immediately, got {outcome:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(1));

        let status = restored.quota_status();
        assert_eq!(status.daily_remaining, Some(0));
        assert!(status.daily_limit_exhausted);
    }
}
