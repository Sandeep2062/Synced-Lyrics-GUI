use crate::fs::{write_atomic, write_atomic_with_backup, FileStoreError};
use crate::lrc::{audit_lrc, is_synced, parse_lines, parse_timestamps, LrcIssue, LrcLine};
use crate::matching::{artist_matches, score_candidate, similarity, Candidate};
use crate::model::{DownloadMode, Track};
use crate::providers::{LyricsProvider, ProviderError, ProviderName};
use crate::rate_limiter::{
    sleep_cancellable, AdaptiveRateLimiter, PersistedQuotaState, QuotaStatus, RateLimitConfig,
    WaitOutcome, DAILY_EXHAUSTION_THRESHOLD,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;
use thiserror::Error;

use crate::MutexExt;

pub const DEFAULT_MATCH_THRESHOLD: f64 = 0.75;

#[derive(Debug, Clone, PartialEq)]
pub enum DownloadEvent {
    Started {
        title: String,
    },
    Searching {
        provider: ProviderName,
    },
    ProviderFound {
        provider: ProviderName,
        synced: bool,
    },
    ProviderNotFound {
        provider: ProviderName,
    },
    /// The provider returned candidates, but none survived the match filters.
    ProviderRejected {
        provider: ProviderName,
        reason: String,
    },
    Retrying {
        provider: ProviderName,
        attempt: u8,
        delay_seconds: u64,
    },
    ProviderFailed {
        provider: ProviderName,
        message: String,
    },
    Selected {
        provider: ProviderName,
        reason: String,
    },
    Written {
        provider: ProviderName,
        synced: bool,
    },
    Skipped,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DownloadOutcome {
    Downloaded {
        provider: ProviderName,
        synced: bool,
    },
    Skipped,
    Cancelled,
    NotFound,
    DryRun {
        candidates: Vec<ScoredCandidate>,
        selected: Option<ProviderName>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ScoredCandidate {
    pub candidate: Candidate,
    pub match_score: f64,
    pub is_synced: bool,
    /// True when the synced text carries per-word timings (enhanced LRC).
    pub has_word_timings: bool,
    pub passes_audit: bool,
    pub audit_issue: Option<LrcIssue>,
    pub duration_fit: f64,
    pub line_density: f64,
    pub rank_score: f64,
    pub timing_agreement_count: usize,
    pub selection_reason: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DownloadOptions {
    pub match_threshold: f64,
    pub dry_run: bool,
    pub max_threads: usize,
    pub backup_before_overwrite: bool,
    /// Skip the slow Megalobiz/Genius fallback providers once a fast synced
    /// provider (LRCLib/NetEase/Musixmatch) already returned a high-confidence
    /// synced match. Mass batch downloads save minutes per 1,000 tracks; the
    /// default `false` keeps single-track and chooser behavior identical.
    pub fast_synced_short_circuit: bool,
    /// Also write the chosen lyrics into the audio file's tags (`ItemKey::Lyrics`)
    /// alongside the `.lrc` file. Best-effort: a tag failure never blocks the
    /// authoritative `.lrc` write.
    pub embed_lyrics_in_tags: bool,
    /// Give word-timed candidates a ranking bonus (see
    /// `evaluate_and_rank_candidates`). Mirrors the Settings toggle.
    pub prefer_word_sync: bool,
    /// TTLs (seconds, 0 = disabled) the desktop/CLI layer uses when writing
    /// positive and negative entries to the shared lyrics cache. Core never
    /// reads the cache itself; the fields ride along so every download entry
    /// point derives them from the same settings in one place.
    pub cache_ttl_secs: u64,
    pub negative_cache_ttl_secs: u64,
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            match_threshold: DEFAULT_MATCH_THRESHOLD,
            dry_run: false,
            max_threads: 4,
            backup_before_overwrite: true,
            fast_synced_short_circuit: false,
            embed_lyrics_in_tags: false,
            prefer_word_sync: true,
            cache_ttl_secs: 0,
            negative_cache_ttl_secs: 0,
        }
    }
}

#[derive(Debug, Error)]
pub enum DownloadError {
    #[error("could not write lyrics: {0}")]
    File(#[from] FileStoreError),
}

fn provider_rate_limit_config(name: ProviderName) -> RateLimitConfig {
    match name {
        ProviderName::Lrclib => RateLimitConfig {
            requests_per_minute: 120,
            requests_per_day: 0,
            base_interval: Duration::from_millis(500),
            max_backoff: Duration::from_secs(15),
        },
        ProviderName::Musixmatch => RateLimitConfig {
            requests_per_minute: 40,
            requests_per_day: 0,
            base_interval: Duration::from_millis(1500),
            max_backoff: Duration::from_secs(30),
        },
        ProviderName::Netease => RateLimitConfig {
            requests_per_minute: 90,
            requests_per_day: 0,
            base_interval: Duration::from_millis(667),
            max_backoff: Duration::from_secs(20),
        },
        ProviderName::Megalobiz => RateLimitConfig {
            requests_per_minute: 30,
            requests_per_day: 1000,
            base_interval: Duration::from_millis(2000),
            max_backoff: Duration::from_secs(30),
        },
        ProviderName::Genius => RateLimitConfig {
            requests_per_minute: 60,
            requests_per_day: 0,
            base_interval: Duration::from_millis(1000),
            max_backoff: Duration::from_secs(20),
        },
        // LRCmux documents 60/min (cache hits free server-side; we cannot
        // tell hits from misses, so budget for misses).
        ProviderName::Lrcmux => RateLimitConfig {
            requests_per_minute: 60,
            requests_per_day: 0,
            base_interval: Duration::from_millis(1000),
            max_backoff: Duration::from_secs(20),
        },
        ProviderName::BetterLyrics => RateLimitConfig {
            requests_per_minute: 60,
            requests_per_day: 0,
            base_interval: Duration::from_millis(1000),
            max_backoff: Duration::from_secs(20),
        },
        ProviderName::Amll => RateLimitConfig {
            requests_per_minute: 60,
            requests_per_day: 0,
            base_interval: Duration::from_millis(1000),
            max_backoff: Duration::from_secs(20),
        },
        ProviderName::Unison => RateLimitConfig {
            requests_per_minute: 60,
            requests_per_day: 0,
            base_interval: Duration::from_millis(1000),
            max_backoff: Duration::from_secs(20),
        },
        // QQ Music's public endpoints are unofficial; stay moderate.
        ProviderName::QqMusic => RateLimitConfig {
            requests_per_minute: 60,
            requests_per_day: 0,
            base_interval: Duration::from_millis(1000),
            max_backoff: Duration::from_secs(20),
        },
    }
}

/// Where daily counts and cooldowns are persisted.
///
/// Tests never touch the user's real app data: under `cfg(test)` the file is
/// only used when `SYNCED_LYRICS_DATA_DIR` is explicitly set, so isolated unit
/// tests cannot pollute (or be slowed by) a developer's `provider_limits.json`.
fn provider_limits_path() -> Option<PathBuf> {
    #[cfg(test)]
    {
        std::env::var_os("SYNCED_LYRICS_DATA_DIR")
            .map(|dir| PathBuf::from(dir).join("provider_limits.json"))
    }
    #[cfg(not(test))]
    {
        crate::config::app_data_dir()
            .ok()
            .map(|dir| dir.join("provider_limits.json"))
    }
}

fn load_persisted_provider_limits() -> HashMap<ProviderName, PersistedQuotaState> {
    let Some(path) = provider_limits_path() else {
        return HashMap::new();
    };
    let Ok(contents) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    serde_json::from_str(&contents).unwrap_or_default()
}

fn provider_limiter_map() -> &'static HashMap<ProviderName, AdaptiveRateLimiter> {
    static LIMITERS: OnceLock<HashMap<ProviderName, AdaptiveRateLimiter>> = OnceLock::new();
    LIMITERS.get_or_init(|| {
        let persisted = load_persisted_provider_limits();
        let mut map = HashMap::new();
        for &name in &ProviderName::ALL {
            let limiter = AdaptiveRateLimiter::new(provider_rate_limit_config(name));
            if let Some(saved) = persisted.get(&name) {
                limiter.restore_persisted_state(saved);
            }
            map.insert(name, limiter);
        }
        map
    })
}

fn default_provider_limiter(name: ProviderName) -> &'static AdaptiveRateLimiter {
    provider_limiter_map()
        .get(&name)
        .expect("all provider names initialized")
}

/// Writes every default limiter's quota state to disk atomically, ignoring I/O
/// failures so a read-only install never breaks a download.
fn persist_default_provider_limits() {
    let Some(path) = provider_limits_path() else {
        return;
    };
    let states: HashMap<ProviderName, PersistedQuotaState> = provider_limiter_map()
        .iter()
        .map(|(&name, limiter)| (name, limiter.export_persisted_state()))
        .collect();
    if let Ok(contents) = serde_json::to_string_pretty(&states) {
        let _ = write_atomic(&path, &contents);
    }
}

/// Per-provider quota usage for the UI, including daily limits and cooldowns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderQuotaSnapshot {
    pub provider: ProviderName,
    pub status: QuotaStatus,
}

impl ProviderQuotaSnapshot {
    pub fn requests_per_minute(&self) -> u32 {
        self.status.requests_per_minute
    }

    pub fn minute_used(&self) -> u32 {
        self.status.minute_used
    }

    pub fn minute_remaining(&self) -> u32 {
        self.status.minute_remaining
    }

    pub fn requests_per_day(&self) -> u32 {
        self.status.requests_per_day
    }

    pub fn daily_used(&self) -> u32 {
        self.status.daily_used
    }

    pub fn daily_remaining(&self) -> Option<u32> {
        self.status.daily_remaining
    }

    pub fn cooldown_seconds(&self) -> Option<u64> {
        self.status.cooldown_seconds
    }

    pub fn daily_limit_exhausted(&self) -> bool {
        self.status.daily_limit_exhausted
    }

    pub fn daily_reset_seconds(&self) -> u64 {
        self.status.daily_reset_seconds
    }
}

/// A live quota snapshot for every provider, used by the health/settings UI.
pub fn provider_quota_snapshots() -> Vec<ProviderQuotaSnapshot> {
    ProviderName::ALL
        .iter()
        .map(|&name| ProviderQuotaSnapshot {
            provider: name,
            status: default_provider_limiter(name).quota_status(),
        })
        .collect()
}

/// Providers currently in a meaningful cooldown, with the seconds remaining.
///
/// The UI polls this to show rate-limit status without reaching into the private
/// per-provider limiter map. Cooldowns of 5 seconds or less are transient
/// throttles rather than something worth surfacing.
pub fn provider_cooldown_summary() -> Vec<(ProviderName, u64)> {
    ProviderName::ALL
        .iter()
        .filter_map(|&name| {
            let remaining = default_provider_limiter(name).cooldown_remaining()?;
            (remaining > Duration::from_secs(5)).then_some((name, remaining.as_secs()))
        })
        .collect()
}

pub fn download_track(
    track: &Track,
    mode: DownloadMode,
    providers: &[Box<dyn LyricsProvider>],
    cancelled: &AtomicBool,
    emit: impl FnMut(DownloadEvent),
) -> Result<DownloadOutcome, DownloadError> {
    download_track_with_options(
        track,
        mode,
        providers,
        cancelled,
        DownloadOptions::default(),
        emit,
    )
}

pub fn download_track_dry_run(
    track: &Track,
    mode: DownloadMode,
    providers: &[Box<dyn LyricsProvider>],
    cancelled: &AtomicBool,
    match_threshold: Option<f64>,
) -> Result<Vec<ScoredCandidate>, DownloadError> {
    let options = DownloadOptions {
        match_threshold: match_threshold.unwrap_or(DEFAULT_MATCH_THRESHOLD),
        dry_run: true,
        max_threads: 4,
        backup_before_overwrite: true,
        fast_synced_short_circuit: false,
        embed_lyrics_in_tags: false,
        prefer_word_sync: true,
        cache_ttl_secs: 0,
        negative_cache_ttl_secs: 0,
    };
    match download_track_with_options(track, mode, providers, cancelled, options, |_| {})? {
        DownloadOutcome::DryRun { candidates, .. } => Ok(candidates),
        _ => Ok(Vec::new()),
    }
}

/// Every candidate every provider returned for `track`, scored and ranked, with
/// **no** match-threshold or artist filtering.
///
/// This powers the "compare providers" chooser: the user sees exactly what each
/// platform offered (synced and plain) and decides, instead of the app silently
/// picking one. The caller is responsible for warning about low scores or a
/// different artist before writing anything.
pub fn collect_all_candidates(
    track: &Track,
    providers: &[Box<dyn LyricsProvider>],
    cancelled: &AtomicBool,
) -> Vec<ScoredCandidate> {
    collect_all_candidates_with_events(track, providers, cancelled, |_| {})
}

pub fn collect_all_candidates_with_events(
    track: &Track,
    providers: &[Box<dyn LyricsProvider>],
    cancelled: &AtomicBool,
    emit: impl FnMut(DownloadEvent),
) -> Vec<ScoredCandidate> {
    collect_all_candidates_with_preference(track, providers, cancelled, true, emit)
}

/// Like [`collect_all_candidates_with_events`], with the Settings
/// word-sync preference applied during ranking.
pub fn collect_all_candidates_with_preference(
    track: &Track,
    providers: &[Box<dyn LyricsProvider>],
    cancelled: &AtomicBool,
    prefer_word_sync: bool,
    mut emit: impl FnMut(DownloadEvent),
) -> Vec<ScoredCandidate> {
    if providers.is_empty() {
        return Vec::new();
    }

    let pool_size = 4.min(providers.len());
    let queue = Arc::new(Mutex::new(
        (0..providers.len()).collect::<VecDeque<usize>>(),
    ));
    let provider_results = Arc::new(Mutex::new(Vec::<(
        usize,
        Result<Vec<Candidate>, ProviderError>,
    )>::new()));
    let (tx, rx) = mpsc::channel();

    thread::scope(|s| {
        for _ in 0..pool_size {
            let tx = tx.clone();
            let queue = Arc::clone(&queue);
            let provider_results = Arc::clone(&provider_results);
            s.spawn(move || loop {
                if cancelled.load(Ordering::Relaxed) {
                    break;
                }
                let idx = {
                    let mut q = queue.lock_ignore_poison();
                    match q.pop_front() {
                        Some(i) => i,
                        None => break,
                    }
                };
                let provider = &providers[idx];
                let name = provider.name();
                let _ = tx.send(DownloadEvent::Searching { provider: name });
                let res = search_provider_with_retry_and_limiter(
                    provider.as_ref(),
                    track,
                    cancelled,
                    &tx,
                );

                match &res {
                    Ok(candidates) => {
                        let with_lyrics: Vec<&Candidate> = candidates
                            .iter()
                            .filter(|candidate| {
                                candidate.synced.is_some() || candidate.plain.is_some()
                            })
                            .collect();
                        if with_lyrics.is_empty() {
                            let _ = tx.send(DownloadEvent::ProviderNotFound { provider: name });
                        } else {
                            let _ = tx.send(DownloadEvent::ProviderFound {
                                provider: name,
                                synced: with_lyrics.iter().any(|candidate| candidate.is_synced()),
                            });
                        }
                    }
                    Err(ProviderError::NotFound) => {
                        let _ = tx.send(DownloadEvent::ProviderNotFound { provider: name });
                    }
                    Err(error) => {
                        let _ = tx.send(DownloadEvent::ProviderFailed {
                            provider: name,
                            message: error.to_string(),
                        });
                    }
                }

                provider_results.lock_ignore_poison().push((idx, res));
            });
        }
        drop(tx);
        for event in rx {
            emit(event);
        }
    });

    let mut raw_candidates = Vec::new();
    for (_idx, res) in provider_results.lock_ignore_poison().iter() {
        if let Ok(cands) = res {
            for c in cands {
                if c.synced.is_some() || c.plain.is_some() {
                    raw_candidates.push(c.clone());
                }
            }
        }
    }

    if raw_candidates.is_empty() {
        return Vec::new();
    }

    evaluate_and_rank_candidates(track, raw_candidates, prefer_word_sync)
}

/// Queries `providers` in parallel through the bounded thread pool, shared rate
/// limiters and retry policy, forwarding progress events to `emit`.
///
/// Returns every candidate that actually carried lyrics (synced or plain), in
/// completion order. Both the default single-pass path and the fast
/// primary/fallback split use this, so the thread-pool plumbing lives in exactly
/// one place.
fn query_providers_parallel(
    track: &Track,
    providers: &[&dyn LyricsProvider],
    cancelled: &AtomicBool,
    options: &DownloadOptions,
    emit: &mut impl FnMut(DownloadEvent),
) -> Vec<Candidate> {
    if providers.is_empty() {
        return Vec::new();
    }

    let pool_size = options.max_threads.max(1).min(providers.len());
    let queue = Arc::new(Mutex::new(
        (0..providers.len()).collect::<VecDeque<usize>>(),
    ));
    let provider_results = Arc::new(Mutex::new(Vec::<(
        usize,
        Result<Vec<Candidate>, ProviderError>,
    )>::new()));
    let (tx, rx) = mpsc::channel();

    thread::scope(|s| {
        for _ in 0..pool_size {
            let tx = tx.clone();
            let queue = Arc::clone(&queue);
            let provider_results = Arc::clone(&provider_results);
            s.spawn(move || loop {
                if cancelled.load(Ordering::Relaxed) {
                    break;
                }
                let idx = {
                    let mut q = queue.lock_ignore_poison();
                    match q.pop_front() {
                        Some(i) => i,
                        None => break,
                    }
                };

                let provider = providers[idx];
                let name = provider.name();
                let _ = tx.send(DownloadEvent::Searching { provider: name });

                let res = search_provider_with_retry_and_limiter(provider, track, cancelled, &tx);

                match &res {
                    Ok(candidates) => {
                        let with_lyrics: Vec<&Candidate> = candidates
                            .iter()
                            .filter(|c| c.synced.is_some() || c.plain.is_some())
                            .collect();
                        if with_lyrics.is_empty() {
                            let _ = tx.send(DownloadEvent::ProviderNotFound { provider: name });
                        } else {
                            let has_synced = with_lyrics.iter().any(|c| c.is_synced());
                            let _ = tx.send(DownloadEvent::ProviderFound {
                                provider: name,
                                synced: has_synced,
                            });
                        }
                    }
                    Err(ProviderError::NotFound) => {
                        let _ = tx.send(DownloadEvent::ProviderNotFound { provider: name });
                    }
                    Err(err) => {
                        let _ = tx.send(DownloadEvent::ProviderFailed {
                            provider: name,
                            message: err.to_string(),
                        });
                    }
                }

                provider_results.lock_ignore_poison().push((idx, res));
            });
        }
        drop(tx);

        for event in rx {
            emit(event);
        }
    });

    let mut raw_candidates = Vec::new();
    for (_idx, res) in provider_results.lock_ignore_poison().iter() {
        if let Ok(cands) = res {
            for c in cands {
                if c.synced.is_some() || c.plain.is_some() {
                    raw_candidates.push(c.clone());
                }
            }
        }
    }
    raw_candidates
}

pub fn download_track_with_options(
    track: &Track,
    mode: DownloadMode,
    providers: &[Box<dyn LyricsProvider>],
    cancelled: &AtomicBool,
    options: DownloadOptions,
    mut emit: impl FnMut(DownloadEvent),
) -> Result<DownloadOutcome, DownloadError> {
    emit(DownloadEvent::Started {
        title: track.display_title().to_string(),
    });

    if !track.should_download(mode) {
        emit(DownloadEvent::Skipped);
        return Ok(DownloadOutcome::Skipped);
    }

    // Word-sync upgrade: a track that already carries word timings needs no
    // provider queries at all (and spends no quota).
    if mode == DownloadMode::UpgradeWordSync {
        if let Ok(existing) = std::fs::read_to_string(&track.lrc_path) {
            if crate::lrc::has_word_timings(&existing) {
                emit(DownloadEvent::Skipped);
                return Ok(DownloadOutcome::Skipped);
            }
        }
    }

    if cancelled.load(Ordering::Relaxed) {
        emit(DownloadEvent::Cancelled);
        return Ok(DownloadOutcome::Cancelled);
    }

    if providers.is_empty() {
        return Ok(DownloadOutcome::NotFound);
    }

    // A candidate must clear the same bar whether it is used to short-circuit the
    // slow fallback providers or to seed the final ranking.
    let passes_filters =
        |cand: &Candidate| candidate_rejection(track, cand, options.match_threshold).is_none();

    // 1. Query providers in parallel with bounded thread pool and rate limiting.
    //    Fast mode runs the quick synced-capable providers first and skips the
    //    slow Megalobiz/Genius fallback once a strong synced match is in hand.
    let raw_candidates = if options.fast_synced_short_circuit {
        let mut primary: Vec<&dyn LyricsProvider> = Vec::new();
        let mut fallback: Vec<&dyn LyricsProvider> = Vec::new();
        for provider in providers {
            match provider.name() {
                // Single-request synced-capable providers (the aggregators
                // and TTML sources included) form the fast set; only the
                // slow/quota-limited Megalobiz and plain-only Genius are
                // skipped once a strong synced match is in hand.
                ProviderName::Lrclib
                | ProviderName::Netease
                | ProviderName::Musixmatch
                | ProviderName::Lrcmux
                | ProviderName::BetterLyrics
                | ProviderName::Amll
                | ProviderName::Unison
                | ProviderName::QqMusic => primary.push(provider.as_ref()),
                ProviderName::Megalobiz | ProviderName::Genius => fallback.push(provider.as_ref()),
            }
        }

        let primary_candidates =
            query_providers_parallel(track, &primary, cancelled, &options, &mut emit);
        let has_strong_synced = primary_candidates
            .iter()
            .filter(|cand| passes_filters(cand))
            .any(|cand| {
                cand.synced.is_some()
                    && score_candidate(track, cand).total >= 0.85_f64.max(options.match_threshold)
            });

        if has_strong_synced {
            primary_candidates
        } else {
            let mut combined = primary_candidates;
            combined.extend(query_providers_parallel(
                track, &fallback, cancelled, &options, &mut emit,
            ));
            combined
        }
    } else {
        let all: Vec<&dyn LyricsProvider> = providers.iter().map(|p| p.as_ref()).collect();
        query_providers_parallel(track, &all, cancelled, &options, &mut emit)
    };

    if cancelled.load(Ordering::Relaxed) {
        emit(DownloadEvent::Cancelled);
        return Ok(DownloadOutcome::Cancelled);
    }

    if raw_candidates.is_empty() {
        return Ok(DownloadOutcome::NotFound);
    }

    // 3. Drop candidates that are below the match threshold, come from a different
    //    artist, or carry time-synced lyrics our own audit rejects (e.g. timestamps
    //    past the end of the audio). Writing those would mean shipping lyrics the
    //    Health view immediately flags as wrong.
    //    Providers whose every candidate the filters drop are reported with the
    //    reason, so a "not found" can explain *why* (wrong artist, low score, or
    //    a failed timing audit) instead of staying silent.
    let rejections = provider_rejection_summary(track, &raw_candidates, options.match_threshold);
    for (provider, reason) in rejections {
        emit(DownloadEvent::ProviderRejected { provider, reason });
    }

    let passing_candidates: Vec<Candidate> = raw_candidates
        .into_iter()
        .filter(|cand| candidate_rejection(track, cand, options.match_threshold).is_none())
        .collect();

    if passing_candidates.is_empty() {
        return Ok(DownloadOutcome::NotFound);
    }

    // 4. Timing agreement and ranking
    let scored_candidates =
        evaluate_and_rank_candidates(track, passing_candidates, options.prefer_word_sync);

    let Some(best) = scored_candidates.first().cloned() else {
        return Ok(DownloadOutcome::NotFound);
    };

    // Emit selection explanation event
    if let Some(ref reason) = best.selection_reason {
        emit(DownloadEvent::Selected {
            provider: best.candidate.provider,
            reason: reason.clone(),
        });
    }

    // UpgradePlain mode: require synced lyrics
    if mode == DownloadMode::UpgradePlain && !best.is_synced {
        return Ok(DownloadOutcome::NotFound);
    }

    // UpgradeWordSync mode: only a word-timed winner may replace the
    // existing line-timed/plain lyrics; anything else keeps the file.
    if mode == DownloadMode::UpgradeWordSync && !best.has_word_timings {
        return Ok(DownloadOutcome::NotFound);
    }

    // SmartUpdate / FixSuspicious: never overwrite existing lyrics with lower score
    if mode == DownloadMode::SmartUpdate || mode == DownloadMode::FixSuspicious {
        if let Some(existing_score) = score_existing_lyrics(track) {
            if best.rank_score < existing_score {
                emit(DownloadEvent::Skipped);
                return Ok(DownloadOutcome::Skipped);
            }
        }
    }

    // Dry-run mode: return candidate scores without writing
    if options.dry_run {
        return Ok(DownloadOutcome::DryRun {
            candidates: scored_candidates,
            selected: Some(best.candidate.provider),
        });
    }

    // Write lyrics file
    let text = best.candidate.best_text().unwrap_or_default();
    write_atomic_with_backup(&track.lrc_path, text, options.backup_before_overwrite)?;
    // The `.lrc` file stays authoritative: a tag write is best-effort, so a
    // container that refuses extra tags (or a read-only file) is reported but
    // never fails the download.
    if options.embed_lyrics_in_tags && !text.trim().is_empty() {
        if let Err(error) = crate::identify::embed_lyrics_in_audio_tags(&track.audio_path, text) {
            eprintln!(
                "Could not embed lyrics into tags for {}: {error}",
                track.audio_path
            );
        }
    }
    let synced = best.is_synced;
    emit(DownloadEvent::Written {
        provider: best.candidate.provider,
        synced,
    });
    Ok(DownloadOutcome::Downloaded {
        provider: best.candidate.provider,
        synced,
    })
}

/// Auth/Cloudflare errors will not succeed on a retry; retrying them only keeps
/// the chooser in a "searching" state while the other providers already answered.
fn is_permanent_provider_error(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("401")
        || message.contains("403")
        || message.contains("token")
        || message.contains("restricted")
        || message.contains("forbidden")
        || message.contains("cloudflare")
}

/// Builds the UI-facing error for an exhausted upstream daily quota.
fn daily_limit_error(provider: ProviderName, resets_in: Duration) -> ProviderError {
    ProviderError::DailyLimitReached {
        provider: provider.label().to_string(),
        resets_in_seconds: resets_in.as_secs().max(1),
    }
}

fn search_provider_with_retry_and_limiter(
    provider: &dyn LyricsProvider,
    track: &Track,
    cancelled: &AtomicBool,
    tx: &mpsc::Sender<DownloadEvent>,
) -> Result<Vec<Candidate>, ProviderError> {
    const MAX_RETRIES: u8 = 2;
    // A provider that asks us to wait longer than this is cooling down, not
    // briefly throttling us. Sleeping on a 12-hour `Retry-After` inside a batch
    // of 1,000+ tracks is what caused the multi-hour hang; we record the
    // cooldown and move on to the next provider/track instead.
    const MAX_COOLDOWN_WAIT: Duration = Duration::from_secs(5);

    let custom_limiter = provider.rate_limiter();
    let is_default = custom_limiter.is_none();
    let limiter = custom_limiter.unwrap_or_else(|| default_provider_limiter(provider.name()));
    let mut attempt = 0;

    loop {
        if cancelled.load(Ordering::Relaxed) {
            return Ok(Vec::new());
        }

        if let Some(remaining) = limiter.cooldown_remaining() {
            if remaining > MAX_COOLDOWN_WAIT {
                if is_default {
                    persist_default_provider_limits();
                }
                if limiter.quota_status().daily_limit_exhausted {
                    return Err(daily_limit_error(provider.name(), remaining));
                }
                return Err(ProviderError::RateLimited {
                    retry_after_seconds: Some(remaining.as_secs().max(1)),
                });
            }
        }

        match limiter.acquire_slot(cancelled) {
            WaitOutcome::Ready => {}
            WaitOutcome::Cancelled => return Ok(Vec::new()),
            WaitOutcome::DailyLimitReached { resets_in } => {
                if is_default {
                    persist_default_provider_limits();
                }
                return Err(daily_limit_error(provider.name(), resets_in));
            }
        }
        if is_default {
            persist_default_provider_limits();
        }

        match provider.search(track) {
            Ok(candidates) => {
                limiter.relax();
                if is_default {
                    persist_default_provider_limits();
                }
                return Ok(candidates);
            }
            Err(error @ (ProviderError::Request(_) | ProviderError::RateLimited { .. }))
                if attempt < MAX_RETRIES
                    && match &error {
                        ProviderError::Request(message) => !is_permanent_provider_error(message),
                        _ => true,
                    } =>
            {
                attempt += 1;
                if let ProviderError::RateLimited {
                    retry_after_seconds,
                } = error
                {
                    limiter.penalize(retry_after_seconds.map(Duration::from_secs));
                    if is_default {
                        persist_default_provider_limits();
                    }
                    // The upstream daily quota is gone: surface it immediately
                    // instead of sleeping on a multi-hour `Retry-After`.
                    if retry_after_seconds.unwrap_or(0) >= DAILY_EXHAUSTION_THRESHOLD.as_secs() {
                        return Err(daily_limit_error(
                            provider.name(),
                            Duration::from_secs(retry_after_seconds.unwrap_or(3600).max(1)),
                        ));
                    }
                    // Only sleep-and-retry short throttles; a long cooldown is
                    // recorded above and returned immediately.
                    if retry_after_seconds.unwrap_or(60) > MAX_COOLDOWN_WAIT.as_secs() {
                        return Err(error);
                    }
                } else {
                    limiter.penalize(None);
                    if is_default {
                        persist_default_provider_limits();
                    }
                }

                let delay_seconds = match error {
                    ProviderError::RateLimited {
                        retry_after_seconds: Some(seconds),
                    } => seconds.min(60),
                    _ => 2_u64.pow(attempt.into()),
                };

                let _ = tx.send(DownloadEvent::Retrying {
                    provider: provider.name(),
                    attempt,
                    delay_seconds,
                });

                if sleep_cancellable(Duration::from_secs(delay_seconds), cancelled) {
                    return Ok(Vec::new());
                }
            }
            Err(error) => {
                if let ProviderError::RateLimited {
                    retry_after_seconds,
                } = error
                {
                    limiter.penalize(retry_after_seconds.map(Duration::from_secs));
                    if is_default {
                        persist_default_provider_limits();
                    }
                    if retry_after_seconds.unwrap_or(0) >= DAILY_EXHAUSTION_THRESHOLD.as_secs() {
                        return Err(daily_limit_error(
                            provider.name(),
                            Duration::from_secs(retry_after_seconds.unwrap_or(3600).max(1)),
                        ));
                    }
                }
                return Err(error);
            }
        }
    }
}

pub fn normalize_lyric_line(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

pub fn align_and_compare_timing(lines_a: &[LrcLine], lines_b: &[LrcLine]) -> Option<f64> {
    let clean_a: Vec<(f64, String)> = lines_a
        .iter()
        .filter_map(|l| {
            let s = normalize_lyric_line(&l.text);
            if s.is_empty() {
                None
            } else {
                Some((l.timestamp_seconds, s))
            }
        })
        .collect();

    let clean_b: Vec<(f64, String)> = lines_b
        .iter()
        .filter_map(|l| {
            let s = normalize_lyric_line(&l.text);
            if s.is_empty() {
                None
            } else {
                Some((l.timestamp_seconds, s))
            }
        })
        .collect();

    if clean_a.len() < 3 || clean_b.len() < 3 {
        return None;
    }

    let mut matched_diffs = Vec::new();
    let mut cursor_b = 0;

    for (ts_a, text_a) in &clean_a {
        let search_window_end = (cursor_b + 12).min(clean_b.len());
        let mut found = None;
        for (j, (ts_b, text_b)) in clean_b
            .iter()
            .enumerate()
            .take(search_window_end)
            .skip(cursor_b)
        {
            if text_a == text_b
                || (text_a.len() >= 4 && text_b.len() >= 4 && similarity(text_a, text_b) >= 0.85)
            {
                found = Some((j, (ts_a - ts_b).abs()));
                break;
            }
        }
        if let Some((matched_idx, diff)) = found {
            matched_diffs.push(diff);
            cursor_b = matched_idx + 1;
            if cursor_b >= clean_b.len() {
                break;
            }
        }
    }

    if matched_diffs.len() < 3 {
        return None;
    }

    matched_diffs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median_diff = matched_diffs[matched_diffs.len() / 2];
    Some(median_diff)
}

fn compute_duration_fit(track_duration: Option<f64>, candidate: &Candidate) -> f64 {
    let cand_dur = candidate.duration_seconds.or_else(|| {
        candidate
            .synced
            .as_deref()
            .and_then(|text| parse_timestamps(text).last().copied())
    });
    match (track_duration, cand_dur) {
        (Some(t), Some(c)) if t > 0.0 && c > 0.0 => {
            let diff = (t - c).abs();
            (-diff / 12.0).exp().clamp(0.0, 1.0)
        }
        _ => 0.8,
    }
}

fn compute_line_density(line_count: usize, duration_seconds: Option<f64>) -> f64 {
    if line_count == 0 {
        return 0.0;
    }
    if line_count < 3 {
        return 0.2;
    }
    let dur_mins = duration_seconds.unwrap_or(200.0) / 60.0;
    let dur_mins = dur_mins.max(0.5);
    let lpm = line_count as f64 / dur_mins;
    if (8.0..=40.0).contains(&lpm) {
        1.0
    } else if lpm < 8.0 {
        (lpm / 8.0).clamp(0.2, 1.0)
    } else {
        (1.0 - (lpm - 40.0) / 40.0).clamp(0.5, 1.0)
    }
}

pub fn evaluate_and_rank_candidates(
    track: &Track,
    candidates: Vec<Candidate>,
    prefer_word_sync: bool,
) -> Vec<ScoredCandidate> {
    let mut parsed_synced_lines: HashMap<usize, Vec<LrcLine>> = HashMap::new();
    for (i, cand) in candidates.iter().enumerate() {
        if let Some(ref text) = cand.synced {
            let lines = parse_lines(text);
            if lines.len() >= 3 {
                parsed_synced_lines.insert(i, lines);
            }
        }
    }

    let mut agreements = vec![0usize; candidates.len()];
    let mut has_timing_disagreement = false;

    let synced_indices: Vec<usize> = parsed_synced_lines.keys().copied().collect();
    for i in 0..synced_indices.len() {
        for j in (i + 1)..synced_indices.len() {
            let idx_a = synced_indices[i];
            let idx_b = synced_indices[j];
            let (Some(lines_a), Some(lines_b)) = (
                parsed_synced_lines.get(&idx_a),
                parsed_synced_lines.get(&idx_b),
            ) else {
                continue;
            };
            if let Some(diff) = align_and_compare_timing(lines_a, lines_b) {
                if diff <= 1.5 {
                    agreements[idx_a] += 1;
                    agreements[idx_b] += 1;
                } else {
                    has_timing_disagreement = true;
                }
            }
        }
    }

    let total_synced = synced_indices.len();
    let mut scored: Vec<ScoredCandidate> = candidates
        .into_iter()
        .enumerate()
        .map(|(i, cand)| {
            let match_score = score_candidate(track, &cand).total;
            let is_synced = cand.is_synced();
            let (passes_audit, audit_issue) = if let Some(ref text) = cand.synced {
                let report = audit_lrc(text, track.duration_seconds, &track.title, &[]);
                (report.is_valid(), report.issues.first().cloned())
            } else {
                (false, None)
            };

            let duration_fit = compute_duration_fit(track.duration_seconds, &cand);
            let line_count = cand
                .best_text()
                .map(|t| t.lines().filter(|l| !l.trim().is_empty()).count())
                .unwrap_or(0);
            let line_density =
                compute_line_density(line_count, track.duration_seconds.or(cand.duration_seconds));

            let agree_count = agreements[i];
            let timing_majority_bonus = if has_timing_disagreement && total_synced > 1 {
                let ratio = agree_count as f64 / (total_synced - 1) as f64;
                ratio * 10.0
            } else {
                0.0
            };

            let has_word_timings = parsed_synced_lines.get(&i).is_some_and(|lines| {
                lines.iter().filter(|line| line.words.len() >= 2).count() >= 2
            });

            let synced_pts = if is_synced { 50.0 } else { 0.0 };
            let match_pts = match_score * 30.0;
            let audit_pts = if passes_audit { 10.0 } else { 0.0 };
            let dur_pts = duration_fit * 5.0;
            let density_pts = line_density * 5.0;
            // A small nudge, never enough to beat a materially better match:
            // word timings only break near-ties between comparable synced
            // candidates (and only when the user asked for the preference).
            let word_pts = if prefer_word_sync && has_word_timings {
                4.0
            } else {
                0.0
            };

            let rank_score = synced_pts
                + match_pts
                + audit_pts
                + dur_pts
                + density_pts
                + timing_majority_bonus
                + word_pts;

            ScoredCandidate {
                candidate: cand,
                match_score,
                is_synced,
                has_word_timings,
                passes_audit,
                audit_issue,
                duration_fit,
                line_density,
                rank_score,
                timing_agreement_count: agree_count,
                selection_reason: None,
            }
        })
        .collect();

    // Sort descending by rank score
    scored.sort_by(|a, b| {
        b.rank_score
            .partial_cmp(&a.rank_score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let any_plain = scored.iter().any(|c| !c.is_synced);
    let synced_count = scored.iter().filter(|c| c.is_synced).count();
    let any_audit_failure = scored.iter().any(|c| c.is_synced && !c.passes_audit);

    if let Some(best) = scored.first_mut() {
        let reason = if has_timing_disagreement
            && best.timing_agreement_count > 0
            && total_synced > 1
        {
            let agree_total = best.timing_agreement_count + 1;
            format!(
                "timing agreed with the majority of providers ({}/{} providers agreed)",
                agree_total, total_synced
            )
        } else if best.is_synced && any_plain && synced_count == 1 {
            "it provided synchronized lyrics while other providers only had plain lyrics"
                .to_string()
        } else if best.passes_audit && any_audit_failure {
            format!(
                "it had high match score ({:.2}) and passed LRC quality audit without timing issues",
                best.match_score
            )
        } else if best.is_synced {
            format!(
                "it had the highest composite match score ({:.2}) and valid synchronized lyrics",
                best.match_score
            )
        } else {
            format!(
                "it had the highest composite match score ({:.2})",
                best.match_score
            )
        };
        let reason = if best.has_word_timings {
            format!("{reason} and it carries word-level timings")
        } else {
            reason
        };
        best.selection_reason = Some(format!(
            "Chose {} because {}",
            best.candidate.provider.label(),
            reason
        ));
    }

    scored
}

/// Explains why one candidate may not be written, together with its match score.
/// `None` means it passes every filter. The order mirrors the filters themselves:
/// score, then artist, then the timing audit, so the reported reason is the first
/// bar the candidate missed.
fn candidate_rejection(
    track: &Track,
    candidate: &Candidate,
    threshold: f64,
) -> Option<(f64, String)> {
    let score = score_candidate(track, candidate).total;
    if score < threshold {
        let reason = format!("score {:.0}% < {:.0}%", score * 100.0, threshold * 100.0);
        return Some((score, reason));
    }
    if !artist_matches(&track.artist, &candidate.artist) {
        return Some((score, "artist mismatch".to_string()));
    }
    if is_rejected_synced_lyrics(track, candidate) {
        return Some((score, "bad timing audit".to_string()));
    }
    None
}

/// One rejection reason per provider that offered candidates but had none survive
/// the filters, taken from that provider's highest-scoring candidate.
fn provider_rejection_summary(
    track: &Track,
    candidates: &[Candidate],
    threshold: f64,
) -> Vec<(ProviderName, String)> {
    let mut order: Vec<ProviderName> = Vec::new();
    let mut best: HashMap<ProviderName, (f64, String)> = HashMap::new();
    let mut accepted: HashSet<ProviderName> = HashSet::new();

    for candidate in candidates {
        let provider = candidate.provider;
        if !order.contains(&provider) {
            order.push(provider);
        }
        let Some((score, reason)) = candidate_rejection(track, candidate, threshold) else {
            accepted.insert(provider);
            continue;
        };
        let is_better = match best.get(&provider) {
            Some((best_score, _)) => score > *best_score,
            None => true,
        };
        if is_better {
            best.insert(provider, (score, reason));
        }
    }

    order
        .into_iter()
        .filter(|provider| !accepted.contains(provider))
        .filter_map(|provider| {
            best.get(&provider)
                .map(|(_, reason)| (provider, reason.clone()))
        })
        .collect()
}

/// Whether a candidate must never be written: time-synced lyrics that our own
/// audit would immediately classify as suspicious (wrong song, metadata/title
/// mismatch, bad timing, offset, out-of-order lines, or too few timestamps).
fn is_rejected_synced_lyrics(track: &Track, candidate: &Candidate) -> bool {
    let Some(ref synced) = candidate.synced else {
        return false;
    };
    audit_lrc(synced, track.duration_seconds, &track.title, &[]).is_suspicious()
}

fn score_existing_lyrics(track: &Track) -> Option<f64> {
    let path = std::path::Path::new(&track.lrc_path);
    if !path.exists() {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.trim();
    if text.is_empty() {
        return None;
    }

    let is_synced_lrc = is_synced(text);
    let (passes_audit, _audit_issue) = if is_synced_lrc {
        let report = audit_lrc(text, track.duration_seconds, &track.title, &[]);
        (report.is_valid(), report.issues.first().cloned())
    } else {
        (false, None)
    };

    let line_count = text.lines().filter(|l| !l.trim().is_empty()).count();
    let density = compute_line_density(line_count, track.duration_seconds);

    let duration_fit = if is_synced_lrc {
        if let Some(last_ts) = parse_timestamps(text).last().copied() {
            match track.duration_seconds {
                Some(td) if td > 0.0 => (-(td - last_ts).abs() / 12.0).exp().clamp(0.0, 1.0),
                _ => 0.8,
            }
        } else {
            0.5
        }
    } else {
        0.8
    };

    let match_score = 1.0;
    let synced_pts = if is_synced_lrc { 50.0 } else { 0.0 };
    let match_pts = match_score * 30.0;
    let audit_pts = if passes_audit { 10.0 } else { 0.0 };
    let dur_pts = duration_fit * 5.0;
    let dense_pts = density * 5.0;

    Some(synced_pts + match_pts + audit_pts + dur_pts + dense_pts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::ProviderName;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    #[derive(Clone)]
    struct FakeProvider {
        provider: ProviderName,
        result: Result<Vec<Candidate>, ProviderError>,
    }

    impl LyricsProvider for FakeProvider {
        fn name(&self) -> ProviderName {
            self.provider
        }

        fn search(&self, _track: &Track) -> Result<Vec<Candidate>, ProviderError> {
            self.result.clone()
        }
    }

    struct FlakyProvider {
        attempts: std::sync::Mutex<u8>,
    }

    impl LyricsProvider for FlakyProvider {
        fn name(&self) -> ProviderName {
            ProviderName::Lrclib
        }

        fn search(&self, track: &Track) -> Result<Vec<Candidate>, ProviderError> {
            let mut attempts = self.attempts.lock_ignore_poison();
            *attempts += 1;
            if *attempts == 1 {
                Err(ProviderError::Request("temporary failure".to_string()))
            } else {
                Ok(vec![Candidate {
                    title: track.title.clone(),
                    artist: track.artist.clone(),
                    album: Some(track.album.clone()),
                    duration_seconds: track.duration_seconds,
                    synced: Some(valid_synced_lyrics("retried")),
                    plain: None,
                    provider: ProviderName::Lrclib,
                }])
            }
        }
    }

    /// Always answers with Megalobiz's daily-quota `429` (`Retry-After: 44408s`)
    /// and counts how many times `search` was actually attempted.
    struct CooldownProvider {
        limiter: AdaptiveRateLimiter,
        calls: std::sync::Arc<AtomicUsize>,
    }

    impl LyricsProvider for CooldownProvider {
        fn name(&self) -> ProviderName {
            ProviderName::Megalobiz
        }

        fn search(&self, _track: &Track) -> Result<Vec<Candidate>, ProviderError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Err(ProviderError::RateLimited {
                retry_after_seconds: Some(44408),
            })
        }

        fn rate_limiter(&self) -> Option<&AdaptiveRateLimiter> {
            Some(&self.limiter)
        }
    }

    fn track(path: &str) -> Track {
        Track {
            audio_path: format!("{path}.mp3"),
            lrc_path: format!("{path}.lrc"),
            artist: "Artist".to_string(),
            title: "Song".to_string(),
            album: "Album".to_string(),
            duration_seconds: Some(200.0),
            status: crate::model::LyricsStatus::Missing,
            mtime: None,
            last_checked: None,
            suspicious_reason: None,
            lyrics_offset_ms: 0,
            audit_approved: false,
        }
    }

    fn valid_synced_lyrics(line: &str) -> String {
        format!("[00:10.00]{line} 1\n[00:15.00]{line} 2\n[02:20.00]{line} 3")
    }

    #[test]
    fn collect_all_candidates_emits_provider_progress() {
        let target = track("provider-progress");
        let providers: Vec<Box<dyn LyricsProvider>> = vec![
            Box::new(FlakyProvider {
                attempts: std::sync::Mutex::new(0),
            }),
            Box::new(FakeProvider {
                provider: ProviderName::Netease,
                result: Err(ProviderError::NotFound),
            }),
            Box::new(FakeProvider {
                provider: ProviderName::Genius,
                result: Err(ProviderError::Parse("invalid response".to_string())),
            }),
        ];
        let mut events = Vec::new();

        let rows = collect_all_candidates_with_events(
            &target,
            &providers,
            &AtomicBool::new(false),
            |event| events.push(event),
        );

        assert!(!rows.is_empty());
        for provider in [
            ProviderName::Lrclib,
            ProviderName::Netease,
            ProviderName::Genius,
        ] {
            assert!(events.iter().any(|event| matches!(event,
                DownloadEvent::Searching { provider: actual } if *actual == provider
            )));
        }
        assert!(events.iter().any(|event| matches!(
            event,
            DownloadEvent::Retrying {
                provider: ProviderName::Lrclib,
                ..
            }
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            DownloadEvent::ProviderFound {
                provider: ProviderName::Lrclib,
                synced: true
            }
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            DownloadEvent::ProviderNotFound {
                provider: ProviderName::Netease
            }
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            DownloadEvent::ProviderFailed {
                provider: ProviderName::Genius,
                ..
            }
        )));

        for provider in [
            ProviderName::Lrclib,
            ProviderName::Netease,
            ProviderName::Genius,
        ] {
            let terminal_count = events
                .iter()
                .filter(|event| match event {
                    DownloadEvent::ProviderFound {
                        provider: actual, ..
                    }
                    | DownloadEvent::ProviderNotFound { provider: actual }
                    | DownloadEvent::ProviderFailed {
                        provider: actual, ..
                    } => *actual == provider,
                    _ => false,
                })
                .count();
            assert_eq!(terminal_count, 1, "{provider:?} must finish exactly once");
        }
    }

    #[test]
    fn chooses_synced_result_and_writes_it() {
        let root =
            std::env::temp_dir().join(format!("synced-lyrics-download-{}", std::process::id()));
        let target = track(root.to_str().unwrap());
        let providers: Vec<Box<dyn LyricsProvider>> = vec![
            Box::new(FakeProvider {
                provider: ProviderName::Genius,
                result: Ok(vec![Candidate {
                    title: "Song".to_string(),
                    artist: "Artist".to_string(),
                    album: Some("Album".to_string()),
                    duration_seconds: Some(200.0),
                    synced: None,
                    plain: Some("plain".to_string()),
                    provider: ProviderName::Genius,
                }]),
            }),
            Box::new(FakeProvider {
                provider: ProviderName::Lrclib,
                result: Ok(vec![Candidate {
                    title: "Song".to_string(),
                    artist: "Artist".to_string(),
                    album: Some("Album".to_string()),
                    duration_seconds: Some(200.0),
                    synced: Some(valid_synced_lyrics("synced")),
                    plain: None,
                    provider: ProviderName::Lrclib,
                }]),
            }),
        ];
        let events = std::cell::RefCell::new(Vec::new());

        let outcome = download_track(
            &target,
            DownloadMode::MissingOnly,
            &providers,
            &AtomicBool::new(false),
            |event| events.borrow_mut().push(event),
        )
        .unwrap();

        assert_eq!(
            outcome,
            DownloadOutcome::Downloaded {
                provider: ProviderName::Lrclib,
                synced: true,
            }
        );
        assert_eq!(
            std::fs::read_to_string(&target.lrc_path).unwrap(),
            valid_synced_lyrics("synced")
        );
        assert!(events
            .borrow()
            .iter()
            .any(|event| matches!(event, DownloadEvent::Written { synced: true, .. })));
        assert!(events
            .borrow()
            .iter()
            .any(|event| matches!(event, DownloadEvent::Selected { .. })));
        let _ = std::fs::remove_file(target.lrc_path);
    }

    #[test]
    fn rejects_a_strong_title_match_from_a_different_artist() {
        let root =
            std::env::temp_dir().join(format!("synced-lyrics-wrong-artist-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&root);
        let mut target = track(root.to_str().unwrap());
        target.title = "Anxiety [Prod By iLL instrumentals]".to_string();
        target.artist = "Cold Hart".to_string();
        // A different act's song with the same title: perfect title, mid-range artist.
        let providers: Vec<Box<dyn LyricsProvider>> = vec![Box::new(FakeProvider {
            provider: ProviderName::Megalobiz,
            result: Ok(vec![Candidate {
                title: "Anxiety".to_string(),
                artist: "Frank Carter & The Rattlesnakes".to_string(),
                album: None,
                duration_seconds: None,
                synced: Some("[00:20.91]I don't know who I am".to_string()),
                plain: None,
                provider: ProviderName::Megalobiz,
            }]),
        })];

        let outcome = download_track(
            &target,
            DownloadMode::MissingOnly,
            &providers,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();

        assert_eq!(outcome, DownloadOutcome::NotFound);
        assert!(
            !std::path::Path::new(&target.lrc_path).exists(),
            "lyrics from another artist must not be written"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_synced_lyrics_that_run_past_the_end_of_the_audio() {
        let root =
            std::env::temp_dir().join(format!("synced-lyrics-too-long-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&root);
        let target = track(root.to_str().unwrap());
        // The audited track is 200s long; this candidate keeps singing well past it.
        let providers: Vec<Box<dyn LyricsProvider>> = vec![Box::new(FakeProvider {
            provider: ProviderName::Megalobiz,
            result: Ok(vec![Candidate {
                title: "Song".to_string(),
                artist: "Artist".to_string(),
                album: None,
                duration_seconds: None,
                synced: Some(
                    "[00:01.00]first line
[00:02.00]second line
[09:00.00]still going"
                        .to_string(),
                ),
                plain: None,
                provider: ProviderName::Megalobiz,
            }]),
        })];

        let outcome = download_track(
            &target,
            DownloadMode::MissingOnly,
            &providers,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();

        assert_eq!(outcome, DownloadOutcome::NotFound);
        assert!(!std::path::Path::new(&target.lrc_path).exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn retries_temporary_provider_failures() {
        let root = std::env::temp_dir().join(format!(
            "synced-lyrics-retry-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let target = track(root.to_str().unwrap());
        let providers: Vec<Box<dyn LyricsProvider>> = vec![Box::new(FlakyProvider {
            attempts: std::sync::Mutex::new(0),
        })];
        let events = std::cell::RefCell::new(Vec::new());
        let outcome = download_track(
            &target,
            DownloadMode::MissingOnly,
            &providers,
            &AtomicBool::new(false),
            |event| events.borrow_mut().push(event),
        )
        .unwrap();
        assert!(matches!(outcome, DownloadOutcome::Downloaded { .. }));
        assert!(events
            .borrow()
            .iter()
            .any(|event| matches!(event, DownloadEvent::Retrying { attempt: 1, .. })));
        let _ = std::fs::remove_file(target.lrc_path);
    }

    #[test]
    fn large_retry_after_returns_promptly_and_skips_cooled_down_provider() {
        let root = std::env::temp_dir().join(format!(
            "synced-lyrics-cooldown-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let target = track(root.to_str().unwrap());
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let providers: Vec<Box<dyn LyricsProvider>> = vec![Box::new(CooldownProvider {
            limiter: AdaptiveRateLimiter::new(RateLimitConfig {
                requests_per_minute: 30,
                requests_per_day: 0,
                base_interval: Duration::from_millis(1),
                max_backoff: Duration::from_secs(30),
            }),
            calls: std::sync::Arc::clone(&calls),
        })];

        let started = std::time::Instant::now();
        let outcome = download_track(
            &target,
            DownloadMode::MissingOnly,
            &providers,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        assert_eq!(outcome, DownloadOutcome::NotFound);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "a 12-hour Retry-After must not block the download, took {:?}",
            started.elapsed()
        );
        assert_eq!(
            calls.load(Ordering::Relaxed),
            1,
            "the provider must be queried exactly once before cooling down"
        );

        let remaining = providers[0]
            .rate_limiter()
            .and_then(AdaptiveRateLimiter::cooldown_remaining)
            .expect("the large Retry-After must arm a cooldown");
        assert!(remaining > Duration::from_secs(3600));

        let started = std::time::Instant::now();
        let outcome = download_track(
            &target,
            DownloadMode::MissingOnly,
            &providers,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        assert_eq!(outcome, DownloadOutcome::NotFound);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "a cooled-down provider must be skipped immediately, took {:?}",
            started.elapsed()
        );
        assert_eq!(
            calls.load(Ordering::Relaxed),
            1,
            "search must not run again while the provider is cooling down"
        );
    }

    #[test]
    fn upgrade_plain_ignores_plain_only_and_emits_provider_events() {
        let root = std::env::temp_dir().join(format!(
            "synced-lyrics-upgrade-plain-{}",
            std::process::id()
        ));
        let mut target = track(root.to_str().unwrap());
        target.status = crate::model::LyricsStatus::Plain;

        let providers: Vec<Box<dyn LyricsProvider>> = vec![
            Box::new(FakeProvider {
                provider: ProviderName::Genius,
                result: Ok(vec![Candidate {
                    title: "Song".to_string(),
                    artist: "Artist".to_string(),
                    album: Some("Album".to_string()),
                    duration_seconds: Some(200.0),
                    synced: None,
                    plain: Some("plain lyrics only".to_string()),
                    provider: ProviderName::Genius,
                }]),
            }),
            Box::new(FakeProvider {
                provider: ProviderName::Lrclib,
                result: Ok(Vec::new()),
            }),
        ];

        let events = std::cell::RefCell::new(Vec::new());
        let outcome = download_track(
            &target,
            DownloadMode::UpgradePlain,
            &providers,
            &AtomicBool::new(false),
            |event| events.borrow_mut().push(event),
        )
        .unwrap();

        assert_eq!(outcome, DownloadOutcome::NotFound);
        assert!(!std::path::Path::new(&target.lrc_path).exists());
        assert!(events.borrow().iter().any(|e| matches!(
            e,
            DownloadEvent::ProviderFound {
                provider: ProviderName::Genius,
                synced: false
            }
        )));
        assert!(events.borrow().iter().any(|e| matches!(
            e,
            DownloadEvent::ProviderNotFound {
                provider: ProviderName::Lrclib
            }
        )));
    }

    #[test]
    fn test_fake_provider_selects_highest_scoring_candidate_within_same_provider() {
        let root =
            std::env::temp_dir().join(format!("synced-lyrics-rank-single-{}", std::process::id()));
        let target = track(root.to_str().unwrap());
        let providers: Vec<Box<dyn LyricsProvider>> = vec![Box::new(FakeProvider {
            provider: ProviderName::Lrclib,
            result: Ok(vec![
                Candidate {
                    title: "Song (Acoustic)".to_string(),
                    artist: "Artist".to_string(),
                    album: None,
                    duration_seconds: Some(150.0),
                    synced: Some(valid_synced_lyrics("acoustic")),
                    plain: None,
                    provider: ProviderName::Lrclib,
                },
                Candidate {
                    title: "Song".to_string(),
                    artist: "Artist".to_string(),
                    album: Some("Album".to_string()),
                    duration_seconds: Some(200.0),
                    synced: Some(valid_synced_lyrics("exact match")),
                    plain: None,
                    provider: ProviderName::Lrclib,
                },
                Candidate {
                    title: "Completely Different Song".to_string(),
                    artist: "Different Artist".to_string(),
                    album: None,
                    duration_seconds: Some(300.0),
                    synced: Some(valid_synced_lyrics("wrong")),
                    plain: None,
                    provider: ProviderName::Lrclib,
                },
            ]),
        })];

        let events = std::cell::RefCell::new(Vec::new());
        let outcome = download_track(
            &target,
            DownloadMode::MissingOnly,
            &providers,
            &AtomicBool::new(false),
            |event| events.borrow_mut().push(event),
        )
        .unwrap();

        assert_eq!(
            outcome,
            DownloadOutcome::Downloaded {
                provider: ProviderName::Lrclib,
                synced: true,
            }
        );
        assert_eq!(
            std::fs::read_to_string(&target.lrc_path).unwrap(),
            valid_synced_lyrics("exact match")
        );
        let _ = std::fs::remove_file(target.lrc_path);
    }

    #[test]
    fn test_fake_provider_prefers_synced_candidate_over_plain_candidate() {
        let root =
            std::env::temp_dir().join(format!("synced-lyrics-synced-pref-{}", std::process::id()));
        let target = track(root.to_str().unwrap());
        let providers: Vec<Box<dyn LyricsProvider>> = vec![
            Box::new(FakeProvider {
                provider: ProviderName::Genius,
                result: Ok(vec![Candidate {
                    title: "Song".to_string(),
                    artist: "Artist".to_string(),
                    album: Some("Album".to_string()),
                    duration_seconds: Some(200.0),
                    synced: None,
                    plain: Some("plain text".to_string()),
                    provider: ProviderName::Genius,
                }]),
            }),
            Box::new(FakeProvider {
                provider: ProviderName::Netease,
                result: Ok(vec![Candidate {
                    title: "Song (Live)".to_string(),
                    artist: "Artist".to_string(),
                    album: None,
                    duration_seconds: Some(198.0),
                    synced: Some(valid_synced_lyrics("synced text")),
                    plain: None,
                    provider: ProviderName::Netease,
                }]),
            }),
        ];

        let outcome = download_track(
            &target,
            DownloadMode::MissingOnly,
            &providers,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();

        assert_eq!(
            outcome,
            DownloadOutcome::Downloaded {
                provider: ProviderName::Netease,
                synced: true,
            }
        );
        assert_eq!(
            std::fs::read_to_string(&target.lrc_path).unwrap(),
            valid_synced_lyrics("synced text")
        );
        let _ = std::fs::remove_file(target.lrc_path);
    }

    #[test]
    fn test_fake_provider_compares_multiple_synced_candidates_by_confidence() {
        let root =
            std::env::temp_dir().join(format!("synced-lyrics-synced-comp-{}", std::process::id()));
        let target = track(root.to_str().unwrap());
        let providers: Vec<Box<dyn LyricsProvider>> = vec![
            Box::new(FakeProvider {
                provider: ProviderName::Megalobiz,
                result: Ok(vec![Candidate {
                    title: "Song Remix".to_string(),
                    artist: "Artist".to_string(),
                    album: None,
                    duration_seconds: Some(240.0),
                    synced: Some(valid_synced_lyrics("remix")),
                    plain: None,
                    provider: ProviderName::Megalobiz,
                }]),
            }),
            Box::new(FakeProvider {
                provider: ProviderName::Musixmatch,
                result: Ok(vec![Candidate {
                    title: "Song".to_string(),
                    artist: "Artist".to_string(),
                    album: Some("Album".to_string()),
                    duration_seconds: Some(200.0),
                    synced: Some(valid_synced_lyrics("best match")),
                    plain: None,
                    provider: ProviderName::Musixmatch,
                }]),
            }),
        ];

        let outcome = download_track(
            &target,
            DownloadMode::MissingOnly,
            &providers,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();

        assert_eq!(
            outcome,
            DownloadOutcome::Downloaded {
                provider: ProviderName::Musixmatch,
                synced: true,
            }
        );
        assert_eq!(
            std::fs::read_to_string(&target.lrc_path).unwrap(),
            valid_synced_lyrics("best match")
        );
        let _ = std::fs::remove_file(target.lrc_path);
    }

    #[test]
    fn test_fake_provider_not_found_when_empty_or_no_lyrics() {
        let root =
            std::env::temp_dir().join(format!("synced-lyrics-notfound-{}", std::process::id()));
        let target = track(root.to_str().unwrap());
        let providers: Vec<Box<dyn LyricsProvider>> = vec![
            Box::new(FakeProvider {
                provider: ProviderName::Lrclib,
                result: Ok(Vec::new()),
            }),
            Box::new(FakeProvider {
                provider: ProviderName::Genius,
                result: Ok(vec![Candidate {
                    title: "Song".to_string(),
                    artist: "Artist".to_string(),
                    album: None,
                    duration_seconds: None,
                    synced: None,
                    plain: None,
                    provider: ProviderName::Genius,
                }]),
            }),
            Box::new(FakeProvider {
                provider: ProviderName::Netease,
                result: Err(ProviderError::NotFound),
            }),
        ];

        let events = std::cell::RefCell::new(Vec::new());
        let outcome = download_track(
            &target,
            DownloadMode::MissingOnly,
            &providers,
            &AtomicBool::new(false),
            |e| events.borrow_mut().push(e),
        )
        .unwrap();

        assert_eq!(outcome, DownloadOutcome::NotFound);
        assert!(!std::path::Path::new(&target.lrc_path).exists());
        let not_found_count = events
            .borrow()
            .iter()
            .filter(|e| matches!(e, DownloadEvent::ProviderNotFound { .. }))
            .count();
        assert_eq!(not_found_count, 3);
    }

    #[test]
    fn test_wrong_song_high_confidence_result_must_lose() {
        let root =
            std::env::temp_dir().join(format!("synced-lyrics-wrong-song-{}", std::process::id()));
        let target = track(root.to_str().unwrap());

        let providers: Vec<Box<dyn LyricsProvider>> = vec![
            Box::new(FakeProvider {
                provider: ProviderName::Musixmatch,
                result: Ok(vec![Candidate {
                    title: "Completely Unrelated Track".to_string(),
                    artist: "Random Unrelated Artist".to_string(),
                    album: Some("Unrelated Album".to_string()),
                    duration_seconds: Some(300.0),
                    synced: Some("[00:10.00]wrong song lyrics line 1\n[00:15.00]wrong song lyrics line 2\n[00:20.00]wrong song lyrics line 3".to_string()),
                    plain: None,
                    provider: ProviderName::Musixmatch,
                }]),
            }),
            Box::new(FakeProvider {
                provider: ProviderName::Genius,
                result: Ok(vec![Candidate {
                    title: "Song".to_string(),
                    artist: "Artist".to_string(),
                    album: Some("Album".to_string()),
                    duration_seconds: Some(200.0),
                    synced: None,
                    plain: Some("correct song plain lyrics".to_string()),
                    provider: ProviderName::Genius,
                }]),
            }),
        ];

        let outcome = download_track(
            &target,
            DownloadMode::MissingOnly,
            &providers,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();

        // The wrong-song result (even if synced) must be dropped because its match score is < 0.75.
        // The plain lyrics for the correct song must win!
        assert_eq!(
            outcome,
            DownloadOutcome::Downloaded {
                provider: ProviderName::Genius,
                synced: false,
            }
        );
        assert_eq!(
            std::fs::read_to_string(&target.lrc_path).unwrap(),
            "correct song plain lyrics"
        );
        let _ = std::fs::remove_file(target.lrc_path);
    }

    #[test]
    fn test_plain_only_vs_synced() {
        let root = std::env::temp_dir().join(format!(
            "synced-lyrics-plain-vs-synced-{}",
            std::process::id()
        ));
        let target = track(root.to_str().unwrap());

        let providers: Vec<Box<dyn LyricsProvider>> = vec![
            Box::new(FakeProvider {
                provider: ProviderName::Genius,
                result: Ok(vec![Candidate {
                    title: "Song".to_string(),
                    artist: "Artist".to_string(),
                    album: Some("Album".to_string()),
                    duration_seconds: Some(200.0),
                    synced: None,
                    plain: Some("plain only lyrics".to_string()),
                    provider: ProviderName::Genius,
                }]),
            }),
            Box::new(FakeProvider {
                provider: ProviderName::Lrclib,
                result: Ok(vec![Candidate {
                    title: "Song".to_string(),
                    artist: "Artist".to_string(),
                    album: Some("Album".to_string()),
                    duration_seconds: Some(200.0),
                    synced: Some(valid_synced_lyrics("synced line")),
                    plain: None,
                    provider: ProviderName::Lrclib,
                }]),
            }),
        ];

        let outcome = download_track(
            &target,
            DownloadMode::MissingOnly,
            &providers,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();

        // Synced must always beat plain for matching songs
        assert_eq!(
            outcome,
            DownloadOutcome::Downloaded {
                provider: ProviderName::Lrclib,
                synced: true,
            }
        );
        let _ = std::fs::remove_file(target.lrc_path);
    }

    #[test]
    fn test_provider_failure_resilience() {
        let root =
            std::env::temp_dir().join(format!("synced-lyrics-prov-fail-{}", std::process::id()));
        let target = track(root.to_str().unwrap());

        let providers: Vec<Box<dyn LyricsProvider>> = vec![
            Box::new(FakeProvider {
                provider: ProviderName::Megalobiz,
                result: Err(ProviderError::Request("Connection timed out".to_string())),
            }),
            Box::new(FakeProvider {
                provider: ProviderName::Lrclib,
                result: Ok(vec![Candidate {
                    title: "Song".to_string(),
                    artist: "Artist".to_string(),
                    album: Some("Album".to_string()),
                    duration_seconds: Some(200.0),
                    synced: Some(valid_synced_lyrics("lyrics from working provider")),
                    plain: None,
                    provider: ProviderName::Lrclib,
                }]),
            }),
        ];

        let events = std::cell::RefCell::new(Vec::new());
        let outcome = download_track(
            &target,
            DownloadMode::MissingOnly,
            &providers,
            &AtomicBool::new(false),
            |e| events.borrow_mut().push(e),
        )
        .unwrap();

        assert_eq!(
            outcome,
            DownloadOutcome::Downloaded {
                provider: ProviderName::Lrclib,
                synced: true,
            }
        );
        assert!(events.borrow().iter().any(|e| matches!(
            e,
            DownloadEvent::ProviderFailed {
                provider: ProviderName::Megalobiz,
                ..
            }
        )));
        let _ = std::fs::remove_file(target.lrc_path);
    }

    #[test]
    fn test_cancellation_aborts_promptly() {
        let root =
            std::env::temp_dir().join(format!("synced-lyrics-cancellation-{}", std::process::id()));
        let target = track(root.to_str().unwrap());

        let providers: Vec<Box<dyn LyricsProvider>> = vec![Box::new(FakeProvider {
            provider: ProviderName::Lrclib,
            result: Ok(vec![Candidate {
                title: "Song".to_string(),
                artist: "Artist".to_string(),
                album: Some("Album".to_string()),
                duration_seconds: Some(200.0),
                synced: Some("[00:01]cancelled".to_string()),
                plain: None,
                provider: ProviderName::Lrclib,
            }]),
        })];

        let cancelled = AtomicBool::new(true);
        let events = std::cell::RefCell::new(Vec::new());
        let outcome = download_track(
            &target,
            DownloadMode::MissingOnly,
            &providers,
            &cancelled,
            |e| events.borrow_mut().push(e),
        )
        .unwrap();

        assert_eq!(outcome, DownloadOutcome::Cancelled);
        assert!(!std::path::Path::new(&target.lrc_path).exists());
        assert!(events
            .borrow()
            .iter()
            .any(|e| matches!(e, DownloadEvent::Cancelled)));
    }

    #[test]
    fn test_majority_timing_agreement_prefers_majority() {
        let root = std::env::temp_dir().join(format!(
            "synced-lyrics-majority-timing-{}",
            std::process::id()
        ));
        let target = track(root.to_str().unwrap());

        // 3 providers:
        // Lrclib has timing: 10.0, 15.0, 20.0
        // Netease has timing: 10.1, 15.1, 20.1 (Agrees with Lrclib)
        // Megalobiz has timing: 14.0, 19.0, 24.0 (Disagrees by ~4s)
        let providers: Vec<Box<dyn LyricsProvider>> = vec![
            Box::new(FakeProvider {
                provider: ProviderName::Megalobiz,
                result: Ok(vec![Candidate {
                    title: "Song".to_string(),
                    artist: "Artist".to_string(),
                    album: Some("Album".to_string()),
                    duration_seconds: Some(200.0),
                    synced: Some("[01:44.00]Line one text\n[01:49.00]Line two text\n[02:24.00]Line three text".to_string()),
                    plain: None,
                    provider: ProviderName::Megalobiz,
                }]),
            }),
            Box::new(FakeProvider {
                provider: ProviderName::Lrclib,
                result: Ok(vec![Candidate {
                    title: "Song".to_string(),
                    artist: "Artist".to_string(),
                    album: Some("Album".to_string()),
                    duration_seconds: Some(200.0),
                    synced: Some("[01:40.00]Line one text\n[01:45.00]Line two text\n[02:20.00]Line three text".to_string()),
                    plain: None,
                    provider: ProviderName::Lrclib,
                }]),
            }),
            Box::new(FakeProvider {
                provider: ProviderName::Netease,
                result: Ok(vec![Candidate {
                    title: "Song".to_string(),
                    artist: "Artist".to_string(),
                    album: Some("Album".to_string()),
                    duration_seconds: Some(200.0),
                    synced: Some("[01:40.10]Line one text\n[01:45.10]Line two text\n[02:20.10]Line three text".to_string()),
                    plain: None,
                    provider: ProviderName::Netease,
                }]),
            }),
        ];

        let events = std::cell::RefCell::new(Vec::new());
        let outcome = download_track(
            &target,
            DownloadMode::MissingOnly,
            &providers,
            &AtomicBool::new(false),
            |e| events.borrow_mut().push(e),
        )
        .unwrap();

        // Either Lrclib or Netease must be chosen (they agreed with each other / majority)
        // Megalobiz must lose!
        match outcome {
            DownloadOutcome::Downloaded { provider, synced } => {
                assert!(synced);
                assert!(provider == ProviderName::Lrclib || provider == ProviderName::Netease);
            }
            other => panic!("expected Downloaded, got {:?}", other),
        }

        let selected_event = events
            .borrow()
            .iter()
            .find(|e| matches!(e, DownloadEvent::Selected { .. }))
            .cloned();
        assert!(selected_event.is_some());
        if let Some(DownloadEvent::Selected { provider, reason }) = selected_event {
            assert!(provider == ProviderName::Lrclib || provider == ProviderName::Netease);
            assert!(reason.contains("majority"));
        }

        let _ = std::fs::remove_file(target.lrc_path);
    }

    #[test]
    fn word_sync_preference_breaks_ties_only() {
        let target = track("word-sync-tie");
        let line_candidate = Candidate {
            title: "Song".to_string(),
            artist: "Artist".to_string(),
            album: Some("Album".to_string()),
            duration_seconds: Some(200.0),
            synced: Some(
                "[00:10.00]Line one text\n[00:15.00]Line two text\n[00:20.00]Line three text"
                    .to_string(),
            ),
            plain: None,
            provider: ProviderName::Lrclib,
        };
        let word_candidate = Candidate {
            title: "Song".to_string(),
            artist: "Artist".to_string(),
            album: Some("Album".to_string()),
            duration_seconds: Some(200.0),
            synced: Some(
                "[00:10.00]<00:10.00>Line <00:10.50>one <00:11.00>text\n[00:15.00]<00:15.00>Line <00:15.50>two <00:16.00>text\n[00:20.00]<00:20.00>Line <00:20.50>three <00:21.00>text"
                    .to_string(),
            ),
            plain: None,
            provider: ProviderName::BetterLyrics,
        };

        let preferred = evaluate_and_rank_candidates(
            &target,
            vec![line_candidate.clone(), word_candidate.clone()],
            true,
        );
        assert!(preferred[0].has_word_timings);
        assert_eq!(preferred[0].candidate.provider, ProviderName::BetterLyrics);

        let unpreferred =
            evaluate_and_rank_candidates(&target, vec![line_candidate, word_candidate], false);
        assert_eq!(unpreferred[0].candidate.provider, ProviderName::Lrclib);
    }

    #[test]
    fn test_smart_update_does_not_overwrite_with_lower_score() {
        let root = std::env::temp_dir().join(format!(
            "synced-lyrics-smart-update-protect-{}",
            std::process::id()
        ));
        let mut target = track(root.to_str().unwrap());
        target.status = crate::model::LyricsStatus::Synced;

        // Write existing high-quality synced lyrics
        let existing_lyrics = "[00:10.00]Line 1\n[00:15.00]Line 2\n[00:20.00]Line 3\n[00:25.00]Line 4\n[00:30.00]Line 5";
        std::fs::write(&target.lrc_path, existing_lyrics).unwrap();

        // Provider only returns plain lyrics (lower score)
        let providers: Vec<Box<dyn LyricsProvider>> = vec![Box::new(FakeProvider {
            provider: ProviderName::Genius,
            result: Ok(vec![Candidate {
                title: "Song".to_string(),
                artist: "Artist".to_string(),
                album: Some("Album".to_string()),
                duration_seconds: Some(200.0),
                synced: None,
                plain: Some("plain lyrics only".to_string()),
                provider: ProviderName::Genius,
            }]),
        })];

        let outcome = download_track(
            &target,
            DownloadMode::SmartUpdate,
            &providers,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();

        // Must NOT overwrite!
        assert_eq!(outcome, DownloadOutcome::Skipped);
        assert_eq!(
            std::fs::read_to_string(&target.lrc_path).unwrap(),
            existing_lyrics
        );

        let _ = std::fs::remove_file(target.lrc_path);
    }

    #[test]
    fn test_dry_run_mode_returns_candidates_and_scores_without_writing() {
        let root =
            std::env::temp_dir().join(format!("synced-lyrics-dry-run-{}", std::process::id()));
        let target = track(root.to_str().unwrap());

        let providers: Vec<Box<dyn LyricsProvider>> = vec![
            Box::new(FakeProvider {
                provider: ProviderName::Lrclib,
                result: Ok(vec![Candidate {
                    title: "Song".to_string(),
                    artist: "Artist".to_string(),
                    album: Some("Album".to_string()),
                    duration_seconds: Some(200.0),
                    synced: Some(valid_synced_lyrics("synced line")),
                    plain: None,
                    provider: ProviderName::Lrclib,
                }]),
            }),
            Box::new(FakeProvider {
                provider: ProviderName::Genius,
                result: Ok(vec![Candidate {
                    title: "Song".to_string(),
                    artist: "Artist".to_string(),
                    album: Some("Album".to_string()),
                    duration_seconds: Some(200.0),
                    synced: None,
                    plain: Some("plain line".to_string()),
                    provider: ProviderName::Genius,
                }]),
            }),
        ];

        let candidates = download_track_dry_run(
            &target,
            DownloadMode::MissingOnly,
            &providers,
            &AtomicBool::new(false),
            Some(0.75),
        )
        .unwrap();

        assert_eq!(candidates.len(), 2);
        assert!(candidates[0].rank_score >= candidates[1].rank_score);
        assert!(candidates[0].is_synced);
        assert_eq!(candidates[0].candidate.provider, ProviderName::Lrclib);

        // Crucial: file must NOT have been written
        assert!(!std::path::Path::new(&target.lrc_path).exists());
    }

    #[test]
    fn test_download_track_creates_backup_when_overwriting() {
        let root =
            std::env::temp_dir().join(format!("synced-lyrics-dl-bak-{}", std::process::id()));
        let target = track(root.to_str().unwrap());
        let lrc_path = std::path::PathBuf::from(&target.lrc_path);
        let bak_path = std::path::PathBuf::from(format!("{}.bak", target.lrc_path));

        // Pre-create existing lrc file
        std::fs::create_dir_all(lrc_path.parent().unwrap()).unwrap();
        std::fs::write(&lrc_path, "[00:01.00]original lyrics").unwrap();

        let providers: Vec<Box<dyn LyricsProvider>> = vec![Box::new(FakeProvider {
            provider: ProviderName::Lrclib,
            result: Ok(vec![Candidate {
                title: "Song".to_string(),
                artist: "Artist".to_string(),
                album: Some("Album".to_string()),
                duration_seconds: Some(200.0),
                synced: Some(valid_synced_lyrics("new downloaded synced lyrics")),
                plain: None,
                provider: ProviderName::Lrclib,
            }]),
        })];

        let opts = DownloadOptions {
            backup_before_overwrite: true,
            ..Default::default()
        };

        let outcome = download_track_with_options(
            &target,
            DownloadMode::ReplaceAll,
            &providers,
            &AtomicBool::new(false),
            opts,
            |_| {},
        )
        .unwrap();

        assert!(matches!(outcome, DownloadOutcome::Downloaded { .. }));
        assert!(bak_path.is_file());
        assert_eq!(
            std::fs::read_to_string(&bak_path).unwrap(),
            "[00:01.00]original lyrics"
        );
        assert_eq!(
            std::fs::read_to_string(&lrc_path).unwrap(),
            valid_synced_lyrics("new downloaded synced lyrics")
        );

        let _ = std::fs::remove_dir_all(root);
    }

    /// A provider whose `search` calls are counted, so a test can prove it was
    /// never queried.
    struct CountingProvider {
        provider: ProviderName,
        result: Result<Vec<Candidate>, ProviderError>,
        search_count: std::sync::Arc<AtomicUsize>,
    }

    impl LyricsProvider for CountingProvider {
        fn name(&self) -> ProviderName {
            self.provider
        }

        fn search(&self, _track: &Track) -> Result<Vec<Candidate>, ProviderError> {
            self.search_count.fetch_add(1, Ordering::Relaxed);
            self.result.clone()
        }
    }

    #[test]
    fn fast_synced_short_circuit_skips_fallback_provider() {
        let root = std::env::temp_dir().join(format!(
            "synced-lyrics-fast-short-circuit-{}",
            std::process::id()
        ));
        let target = track(root.to_str().unwrap());

        let fallback_searches = std::sync::Arc::new(AtomicUsize::new(0));
        let providers: Vec<Box<dyn LyricsProvider>> = vec![
            Box::new(FakeProvider {
                provider: ProviderName::Lrclib,
                result: Ok(vec![Candidate {
                    title: "Song".to_string(),
                    artist: "Artist".to_string(),
                    album: Some("Album".to_string()),
                    duration_seconds: Some(200.0),
                    synced: Some(valid_synced_lyrics("high confidence synced line")),
                    plain: None,
                    provider: ProviderName::Lrclib,
                }]),
            }),
            Box::new(CountingProvider {
                provider: ProviderName::Megalobiz,
                result: Ok(vec![Candidate {
                    title: "Song".to_string(),
                    artist: "Artist".to_string(),
                    album: Some("Album".to_string()),
                    duration_seconds: Some(200.0),
                    synced: Some("[00:01]fallback".to_string()),
                    plain: None,
                    provider: ProviderName::Megalobiz,
                }]),
                search_count: std::sync::Arc::clone(&fallback_searches),
            }),
        ];

        let opts = DownloadOptions {
            fast_synced_short_circuit: true,
            ..Default::default()
        };

        let outcome = download_track_with_options(
            &target,
            DownloadMode::MissingOnly,
            &providers,
            &AtomicBool::new(false),
            opts,
            |_| {},
        )
        .unwrap();

        assert_eq!(
            outcome,
            DownloadOutcome::Downloaded {
                provider: ProviderName::Lrclib,
                synced: true,
            }
        );
        assert_eq!(
            fallback_searches.load(Ordering::Relaxed),
            0,
            "the slow Megalobiz fallback must not be queried after a strong synced match"
        );

        let _ = std::fs::remove_file(target.lrc_path);
    }

    /// Collects the `ProviderRejected` reasons emitted during one download so a
    /// test can assert both that the event fired and what it said.
    fn rejected_reasons(target: &Track, providers: &[Box<dyn LyricsProvider>]) -> Vec<String> {
        let events = std::cell::RefCell::new(Vec::new());
        let outcome = download_track(
            target,
            DownloadMode::MissingOnly,
            providers,
            &AtomicBool::new(false),
            |event| events.borrow_mut().push(event),
        )
        .unwrap();
        assert_eq!(outcome, DownloadOutcome::NotFound);
        events
            .into_inner()
            .into_iter()
            .filter_map(|event| match event {
                DownloadEvent::ProviderRejected { reason, .. } => Some(reason),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn emits_provider_rejected_for_artist_mismatch() {
        let mut target = track("reject-artist-mismatch");
        target.artist = "Cold Hart".to_string();
        target.title = "Anxiety".to_string();
        // Exact title/album/duration clears the score bar, but the artist is a
        // different act, so the artist filter is what rejects it.
        let providers: Vec<Box<dyn LyricsProvider>> = vec![Box::new(FakeProvider {
            provider: ProviderName::Megalobiz,
            result: Ok(vec![Candidate {
                title: "Anxiety".to_string(),
                artist: "Frank Carter & The Rattlesnakes".to_string(),
                album: Some("Album".to_string()),
                duration_seconds: Some(200.0),
                synced: Some("[00:10.00]wrong act line one\n[00:15.00]wrong act line two\n[00:20.00]wrong act line three".to_string()),
                plain: None,
                provider: ProviderName::Megalobiz,
            }]),
        })];

        let reasons = rejected_reasons(&target, &providers);
        assert_eq!(reasons, vec!["artist mismatch".to_string()]);
    }

    #[test]
    fn emits_provider_rejected_for_low_score() {
        let target = track("reject-low-score");
        // Same artist, but an unrelated title and no duration to borrow points
        // from: the composite score stays below the match threshold.
        let providers: Vec<Box<dyn LyricsProvider>> = vec![Box::new(FakeProvider {
            provider: ProviderName::Lrclib,
            result: Ok(vec![Candidate {
                title: "Zzzqqq".to_string(),
                artist: "Artist".to_string(),
                album: None,
                duration_seconds: None,
                synced: Some("[00:10.00]elsewhere line one\n[00:15.00]elsewhere line two\n[00:20.00]elsewhere line three".to_string()),
                plain: None,
                provider: ProviderName::Lrclib,
            }]),
        })];

        let reasons = rejected_reasons(&target, &providers);
        assert_eq!(reasons.len(), 1);
        assert!(
            reasons[0].starts_with("score ") && reasons[0].contains("< 75%"),
            "expected a low-score rejection, got {:?}",
            reasons[0]
        );
    }

    #[test]
    fn emits_provider_rejected_for_bad_timing_audit() {
        let target = track("reject-bad-timing");
        // Exact metadata, but the synced timestamps keep singing well past the
        // 200s audio, which the LRC audit flags as wrong.
        let providers: Vec<Box<dyn LyricsProvider>> = vec![Box::new(FakeProvider {
            provider: ProviderName::Megalobiz,
            result: Ok(vec![Candidate {
                title: "Song".to_string(),
                artist: "Artist".to_string(),
                album: Some("Album".to_string()),
                duration_seconds: Some(200.0),
                synced: Some(
                    "[00:01.00]first line
[00:02.00]second line
[09:00.00]still going"
                        .to_string(),
                ),
                plain: None,
                provider: ProviderName::Megalobiz,
            }]),
        })];

        let reasons = rejected_reasons(&target, &providers);
        assert_eq!(reasons, vec!["bad timing audit".to_string()]);
    }

    #[test]
    fn rejects_synced_candidates_that_audit_as_suspicious() {
        let target = track("reject-suspicious-audit");
        let providers: Vec<Box<dyn LyricsProvider>> = vec![
            Box::new(FakeProvider {
                provider: ProviderName::Megalobiz,
                result: Ok(vec![Candidate {
                    title: "Song".to_string(),
                    artist: "Artist".to_string(),
                    album: Some("Album".to_string()),
                    duration_seconds: Some(200.0),
                    synced: Some(
                        "[00:10.00]first line\n[00:15.00]second line\n[00:20.00]ends too early"
                            .to_string(),
                    ),
                    plain: None,
                    provider: ProviderName::Megalobiz,
                }]),
            }),
            Box::new(FakeProvider {
                provider: ProviderName::Netease,
                result: Ok(vec![Candidate {
                    title: "Song".to_string(),
                    artist: "Artist".to_string(),
                    album: Some("Album".to_string()),
                    duration_seconds: Some(200.0),
                    synced: Some(format!(
                        "[ti:Cover Me In Sunshine]\n{}",
                        valid_synced_lyrics("line")
                    )),
                    plain: None,
                    provider: ProviderName::Netease,
                }]),
            }),
        ];

        let reasons = rejected_reasons(&target, &providers);
        assert_eq!(
            reasons,
            vec![
                "bad timing audit".to_string(),
                "bad timing audit".to_string()
            ]
        );
    }

    /// A provider that owns its limiter, so tests can exhaust a quota without
    /// touching the shared defaults or the user's persisted state.
    struct LimitedProvider {
        provider: ProviderName,
        limiter: AdaptiveRateLimiter,
        calls: std::sync::Arc<AtomicUsize>,
        result: Result<Vec<Candidate>, ProviderError>,
    }

    impl LyricsProvider for LimitedProvider {
        fn name(&self) -> ProviderName {
            self.provider
        }

        fn search(&self, _track: &Track) -> Result<Vec<Candidate>, ProviderError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.result.clone()
        }

        fn rate_limiter(&self) -> Option<&AdaptiveRateLimiter> {
            Some(&self.limiter)
        }
    }

    #[test]
    fn daily_quota_exhaustion_returns_daily_limit_error_promptly() {
        let limiter = AdaptiveRateLimiter::new(RateLimitConfig {
            requests_per_minute: 60,
            requests_per_day: 1,
            base_interval: Duration::from_millis(1),
            max_backoff: Duration::from_secs(5),
        });
        // Spend the only daily slot before the search asks for one.
        assert_eq!(
            limiter.acquire_slot(&AtomicBool::new(false)),
            WaitOutcome::Ready
        );

        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let provider = LimitedProvider {
            provider: ProviderName::Lrclib,
            limiter,
            calls: std::sync::Arc::clone(&calls),
            result: Ok(Vec::new()),
        };
        let (tx, _rx) = std::sync::mpsc::channel();

        let started = std::time::Instant::now();
        let result = search_provider_with_retry_and_limiter(
            &provider,
            &track("daily-quota"),
            &AtomicBool::new(false),
            &tx,
        );

        assert!(
            started.elapsed() < Duration::from_secs(1),
            "a spent daily quota must not sleep, took {:?}",
            started.elapsed()
        );
        match result {
            Err(ProviderError::DailyLimitReached {
                provider,
                resets_in_seconds,
            }) => {
                assert_eq!(provider, "LRCLib");
                assert!(resets_in_seconds >= 1);
            }
            other => panic!("expected DailyLimitReached, got {other:?}"),
        }
        assert_eq!(
            calls.load(Ordering::Relaxed),
            0,
            "the provider must not be queried once the daily quota is gone"
        );
    }

    #[test]
    fn long_retry_after_returns_daily_limit_error_promptly() {
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let provider = CooldownProvider {
            limiter: AdaptiveRateLimiter::new(RateLimitConfig {
                requests_per_minute: 30,
                requests_per_day: 0,
                base_interval: Duration::from_millis(1),
                max_backoff: Duration::from_secs(30),
            }),
            calls: std::sync::Arc::clone(&calls),
        };
        let (tx, _rx) = std::sync::mpsc::channel();

        let started = std::time::Instant::now();
        let result = search_provider_with_retry_and_limiter(
            &provider,
            &track("long-retry-after"),
            &AtomicBool::new(false),
            &tx,
        );

        assert!(
            started.elapsed() < Duration::from_secs(1),
            "a 12-hour Retry-After must not sleep, took {:?}",
            started.elapsed()
        );
        match result {
            Err(ProviderError::DailyLimitReached {
                provider,
                resets_in_seconds,
            }) => {
                assert_eq!(provider, "Megalobiz");
                assert_eq!(resets_in_seconds, 44408);
            }
            other => panic!("expected DailyLimitReached, got {other:?}"),
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn provider_quota_snapshots_cover_every_provider() {
        let snapshots = provider_quota_snapshots();
        assert_eq!(snapshots.len(), ProviderName::ALL.len());
        for (snapshot, expected) in snapshots.iter().zip(ProviderName::ALL.iter().copied()) {
            assert_eq!(snapshot.provider, expected);
            assert_eq!(
                snapshot.requests_per_minute(),
                snapshot.status.requests_per_minute
            );
            assert!(snapshot.minute_remaining() <= snapshot.requests_per_minute());
            assert_eq!(
                snapshot.daily_limit_exhausted(),
                snapshot.status.daily_limit_exhausted
            );
        }
    }
}
