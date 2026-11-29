use crate::art_loader::ArtLoader;
use crate::library_model::{current_timestamp, load_library_into_ui, open_database, AppState};
use crate::playback::RodioAudioEngine;
use crate::{BatchLogEntry, BatchStats, MainWindow};
use lyrics_core::{
    download_track_with_options, load_settings, provider_cooldown_summary, AppSettings,
    DownloadEvent, DownloadMode, DownloadOptions, DownloadOutcome, GeniusProvider,
    IdentificationSuggestion, LibraryDb, LrcLine, LrclibProvider, LyricsProvider, LyricsStatus,
    MegalobizProvider, MusixmatchProvider, NeteaseProvider, ProviderLyrics, ProviderName, Track,
};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Active batch job handle & cached lyrics provider
// ---------------------------------------------------------------------------

pub(crate) struct ActiveBatchJob {
    pub(crate) cancelled: Arc<AtomicBool>,
    pub(crate) paused: Arc<AtomicBool>,
}

pub(crate) struct CachedLyricsProvider {
    lyrics: ProviderLyrics,
}

impl LyricsProvider for CachedLyricsProvider {
    fn name(&self) -> ProviderName {
        self.lyrics.provider
    }
    fn search(
        &self,
        track: &Track,
    ) -> Result<Vec<lyrics_core::Candidate>, lyrics_core::ProviderError> {
        Ok(vec![lyrics_core::Candidate {
            title: track.title.clone(),
            artist: track.artist.clone(),
            album: (!track.album.trim().is_empty()).then(|| track.album.clone()),
            duration_seconds: track.duration_seconds,
            synced: self.lyrics.synced.clone(),
            plain: self.lyrics.plain.clone(),
            provider: self.lyrics.provider,
        }])
    }
}

// ---------------------------------------------------------------------------
// Shared timing & provider reuse
// ---------------------------------------------------------------------------

/// `MM:SS` below one hour, `H:MM:SS` from an hour upward.
pub(crate) fn format_duration_hms(secs: u64) -> String {
    if secs >= 3600 {
        format!("{}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
    } else {
        format!("{:02}:{:02}", secs / 60, secs % 60)
    }
}

/// Live ETA wording. A batch that has not produced two finished tracks yet has
/// no usable per-track average, so it says so instead of extrapolating from one
/// slow provider lookup.
pub(crate) fn format_eta_text(elapsed_secs: f64, processed: usize, total: usize) -> String {
    if processed >= total && total > 0 {
        return "Remaining: 00:00".to_string();
    }
    if processed < 2 || elapsed_secs < 0.5 {
        return "Remaining: Calculating…".to_string();
    }
    let per_track = elapsed_secs / processed as f64;
    let remaining_secs = (per_track * total.saturating_sub(processed) as f64).round() as u64;
    format!("Remaining: ~{}", format_duration_hms(remaining_secs))
}

/// One-line summary of the providers currently sitting in a rate-limit cooldown,
/// so the batch dialog can show why some lookups are pausing.
fn format_cooldown_status(cooldowns: &[(ProviderName, u64)]) -> String {
    if cooldowns.is_empty() {
        return String::new();
    }
    let parts: Vec<String> = cooldowns
        .iter()
        .map(|(p, secs)| format!("{} ({})", p.label(), format_duration_hms(*secs)))
        .collect();
    format!(
        "Rate limit: {} paused — continuing with other providers",
        parts.join(", ")
    )
}

/// Providers constructed once per batch. Each provider owns its HTTP client, so
/// reusing these across 1,000+ tracks avoids rebuilding a TLS stack per song.
pub(crate) struct SharedProviderSet {
    providers: Vec<(ProviderName, Arc<dyn LyricsProvider>)>,
}

/// Adapts a shared provider behind a `Box<dyn LyricsProvider>` without cloning
/// the underlying client.
struct ArcLyricsProvider(Arc<dyn LyricsProvider>);

impl LyricsProvider for ArcLyricsProvider {
    fn name(&self) -> ProviderName {
        self.0.name()
    }

    fn search(
        &self,
        track: &Track,
    ) -> Result<Vec<lyrics_core::Candidate>, lyrics_core::ProviderError> {
        self.0.search(track)
    }

    fn rate_limiter(&self) -> Option<&lyrics_core::AdaptiveRateLimiter> {
        self.0.rate_limiter()
    }
}

pub(crate) fn build_shared_providers(
    settings: &AppSettings,
    include_plain_only: bool,
) -> Result<SharedProviderSet, String> {
    let mut providers: Vec<(ProviderName, Arc<dyn LyricsProvider>)> = Vec::new();

    if settings.lrclib_enabled {
        let provider = LrclibProvider::new(&settings.lrclib_base_url).map_err(|e| e.to_string())?;
        providers.push((ProviderName::Lrclib, Arc::new(provider)));
    }
    // Musixmatch: upstream retired anonymous desktop tokens; only query it if
    // enabled AND a personal API key has been configured in Settings.
    if settings.musixmatch_enabled && !settings.musixmatch_api_key.trim().is_empty() {
        let provider = MusixmatchProvider::new(settings.musixmatch_api_key.clone())
            .map_err(|e| e.to_string())?;
        providers.push((ProviderName::Musixmatch, Arc::new(provider)));
    }
    if settings.netease_enabled {
        let provider = NeteaseProvider::new().map_err(|e| e.to_string())?;
        providers.push((ProviderName::Netease, Arc::new(provider)));
    }
    if settings.megalobiz_enabled {
        let provider = MegalobizProvider::new().map_err(|e| e.to_string())?;
        providers.push((ProviderName::Megalobiz, Arc::new(provider)));
    }
    if include_plain_only && settings.genius_enabled {
        let provider =
            GeniusProvider::new(settings.genius_api_token.clone()).map_err(|e| e.to_string())?;
        providers.push((ProviderName::Genius, Arc::new(provider)));
    }

    Ok(SharedProviderSet { providers })
}

pub(crate) fn providers_from_shared(
    db: &LibraryDb,
    track: &Track,
    shared: &SharedProviderSet,
    allow_cache: bool,
) -> Result<Vec<Box<dyn LyricsProvider>>, String> {
    let mut providers: Vec<Box<dyn LyricsProvider>> = Vec::with_capacity(shared.providers.len());
    for (name, provider) in &shared.providers {
        let cached = allow_cache
            .then(|| db.cached_lyrics(&track.audio_path, *name))
            .transpose()
            .map_err(|e| e.to_string())?
            .flatten();
        if let Some(lyrics) = cached {
            providers.push(Box::new(CachedLyricsProvider { lyrics }));
            continue;
        }
        providers.push(Box::new(ArcLyricsProvider(Arc::clone(provider))));
    }
    Ok(providers)
}

pub(crate) fn providers_for_settings(
    database: &LibraryDb,
    track: &Track,
    settings: &AppSettings,
) -> Result<Vec<Box<dyn LyricsProvider>>, String> {
    providers_for_settings_with_cache(database, track, settings, true)
}

/// Builds the provider chain for one track.
///
/// Providers that answered for this track within `retry_days` are served from the
/// lyrics cache so batch runs do not re-query them. A user asking to *replace* the
/// lyrics wants a fresh answer, so that path passes `allow_cache = false`: with the
/// cache enabled the `CachedLyricsProvider` replays the lyrics already on disk under
/// the track's own metadata, which always scores a perfect match and makes
/// "Replace lyrics" a no-op.
pub(crate) fn providers_for_settings_with_cache(
    database: &LibraryDb,
    track: &Track,
    settings: &AppSettings,
    allow_cache: bool,
) -> Result<Vec<Box<dyn LyricsProvider>>, String> {
    let mut providers: Vec<Box<dyn LyricsProvider>> = Vec::new();
    let ttl_seconds = if allow_cache {
        match settings.retry_days {
            0 => 0_u64,
            d => d as u64 * 86400,
        }
    } else {
        0
    };

    macro_rules! add_provider {
        ($enabled:expr, $name:expr, $cached_name:expr, $ctor:expr) => {
            if $enabled {
                if let Some(lyrics) = allow_cache
                    .then(|| database.cached_lyrics(&track.audio_path, $cached_name))
                    .transpose()
                    .map_err(|e| e.to_string())?
                    .flatten()
                {
                    providers.push(Box::new(CachedLyricsProvider { lyrics }));
                } else {
                    providers.push(Box::new(
                        $ctor.map_err(|e: lyrics_core::ProviderError| e.to_string())?,
                    ));
                }
            }
        };
    }

    add_provider!(
        settings.lrclib_enabled,
        "LRCLib",
        ProviderName::Lrclib,
        LrclibProvider::new(&settings.lrclib_base_url)
    );
    // Musixmatch: upstream retired anonymous desktop tokens; only query Musixmatch
    // if enabled AND a personal API key has been configured in Settings.
    add_provider!(
        settings.musixmatch_enabled && !settings.musixmatch_api_key.trim().is_empty(),
        "Musixmatch",
        ProviderName::Musixmatch,
        MusixmatchProvider::new(settings.musixmatch_api_key.clone())
    );
    add_provider!(
        settings.netease_enabled,
        "NetEase",
        ProviderName::Netease,
        NeteaseProvider::new()
    );
    add_provider!(
        settings.megalobiz_enabled,
        "Megalobiz",
        ProviderName::Megalobiz,
        MegalobizProvider::new()
    );
    add_provider!(
        settings.genius_enabled,
        "Genius",
        ProviderName::Genius,
        GeniusProvider::new(settings.genius_api_token.clone())
    );

    let _ = ttl_seconds;
    Ok(providers)
}

// ---------------------------------------------------------------------------
// Single Track Fetch & Replace Helpers (<100 lines each)
// ---------------------------------------------------------------------------

pub(crate) fn fetch_and_save_track_lyrics(
    track: &Track,
    mode: DownloadMode,
) -> Result<Option<(LyricsStatus, ProviderName)>, String> {
    fetch_and_save_track_lyrics_with_events(track, mode, |_| {})
}

/// Same as [`fetch_and_save_track_lyrics`], but reports provider progress so a
/// slow network search shows what it is doing instead of looking frozen.
pub(crate) fn fetch_and_save_track_lyrics_with_events(
    track: &Track,
    mode: DownloadMode,
    mut emit: impl FnMut(DownloadEvent),
) -> Result<Option<(LyricsStatus, ProviderName)>, String> {
    let db = open_database()?;
    let settings = load_settings().map_err(|e| e.to_string())?;
    let providers = providers_for_settings(&db, track, &settings)?;
    let cancelled = AtomicBool::new(false);
    // The user's tag-embedding and backup choices apply to every write path, not
    // just the batch runner.
    let options = DownloadOptions {
        embed_lyrics_in_tags: settings.embed_lyrics_in_tags,
        backup_before_overwrite: settings.backup_lyrics_before_overwrite,
        ..Default::default()
    };
    let outcome =
        download_track_with_options(track, mode, &providers, &cancelled, options, &mut emit)
            .map_err(|e| e.to_string())?;

    if let DownloadOutcome::Downloaded { provider, synced } = outcome {
        let new_status = if synced {
            LyricsStatus::Synced
        } else {
            LyricsStatus::Plain
        };
        db.update_lyrics_status(&track.audio_path, new_status, Some(provider.label()))
            .map_err(|e| e.to_string())?;
        Ok(Some((new_status, provider)))
    } else {
        Ok(None)
    }
}

/// Keeps a slow provider chain honest. The HTTP calls already have per-request
/// timeouts, but five providers with rate-limit backoff can still take a while;
/// this updates the shared status line so the UI never looks frozen.
fn spawn_slow_fetch_notice(window: slint::Weak<MainWindow>, label: String) {
    thread::spawn(move || {
        for _ in 0..3 {
            thread::sleep(Duration::from_secs(20));
            let weak = window.clone();
            let label = label.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = weak.upgrade() {
                    if w.get_lyrics_action_is_busy() {
                        w.set_lyrics_action_status(
                            format!(
                                "Still fetching lyrics for {label}… providers are responding slowly."
                            )
                            .into(),
                        );
                    }
                }
            });
        }
    });
}

/// Wording for one provider event while a single track is being fetched.
fn fetch_progress_text(event: &DownloadEvent) -> Option<String> {
    match event {
        DownloadEvent::Started { title } => Some(format!("Searching providers for {title}…")),
        DownloadEvent::Searching { provider } => Some(format!("Searching {}…", provider.label())),
        DownloadEvent::Retrying {
            provider,
            delay_seconds,
            ..
        } => Some(format!(
            "{}: retrying in {delay_seconds}s…",
            provider.label()
        )),
        DownloadEvent::ProviderFound { provider, synced } => Some(format!(
            "{}: found {} lyrics…",
            provider.label(),
            if *synced { "synced" } else { "plain" }
        )),
        DownloadEvent::ProviderNotFound { provider } => {
            Some(format!("{}: no match.", provider.label()))
        }
        DownloadEvent::ProviderRejected { provider, reason } => {
            Some(format!("{}: rejected ({reason}).", provider.label()))
        }
        DownloadEvent::ProviderFailed { provider, message } => {
            Some(format!("{}: {message}", provider.label()))
        }
        DownloadEvent::Selected { provider, .. } => {
            Some(format!("{}: chosen, saving…", provider.label()))
        }
        DownloadEvent::Written { provider, synced } => Some(format!(
            "{}: saved {} lyrics.",
            provider.label(),
            if *synced { "synced" } else { "plain" }
        )),
        DownloadEvent::Skipped | DownloadEvent::Cancelled => None,
    }
}

/// Human wording for a finished single-track fetch. The bool is the error flag
/// the shared action toast uses to keep failures on screen.
fn lyrics_action_message(
    result: &Result<Option<(LyricsStatus, ProviderName)>, String>,
) -> (String, bool) {
    match result {
        Ok(Some((status, provider))) => (
            format!(
                "Lyrics saved ({}) from {}.",
                match status {
                    LyricsStatus::Synced => "synced",
                    LyricsStatus::Plain => "plain",
                    LyricsStatus::Suspicious => "suspicious",
                    LyricsStatus::Missing => "missing",
                },
                provider.label()
            ),
            false,
        ),
        Ok(None) => ("No matching lyrics found.".to_string(), false),
        Err(error) => (format!("Could not fetch lyrics: {error}"), true),
    }
}

/// Copy of the track with the freshly saved status, so the open lyrics panel can
/// be rebuilt without waiting for the library reload to reach it.
fn refreshed_track(
    track: &Track,
    result: &Result<Option<(LyricsStatus, ProviderName)>, String>,
) -> Option<Track> {
    match result {
        Ok(Some((status, _))) => {
            let mut refreshed = track.clone();
            refreshed.status = *status;
            refreshed.suspicious_reason = None;
            Some(refreshed)
        }
        _ => None,
    }
}

/// Rebuilds the side/Now Playing lyrics for `track` without changing whether the
/// panel is open.
fn refresh_lyrics_panel(
    window: &MainWindow,
    track: &Track,
    lyric_state: &Arc<Mutex<Vec<LrcLine>>>,
) {
    let visible = window.get_lyrics_visible();
    crate::lyrics_sync::setup_lyrics_for_track(track, window, lyric_state);
    window.set_lyrics_visible(visible);
}

pub(crate) fn apply_accepted_identification(
    track: &mut Track,
    suggestion: &IdentificationSuggestion,
) -> Result<(), String> {
    lyrics_core::apply_tag_suggestion(&track.audio_path, suggestion)
        .map_err(|e| format!("Lofty tag write error: {e}"))?;

    let db = open_database()?;
    let album_to_store = suggestion
        .suggested_album
        .as_deref()
        .unwrap_or(&track.album);
    db.update_track_metadata(
        &track.audio_path,
        &suggestion.suggested_artist,
        &suggestion.suggested_title,
        album_to_store,
    )
    .map_err(|e| e.to_string())?;

    track.artist = suggestion.suggested_artist.clone();
    track.title = suggestion.suggested_title.clone();
    if let Some(ref alb) = suggestion.suggested_album {
        track.album = alb.clone();
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Batch Download Execution Helpers (<100 lines each)
// ---------------------------------------------------------------------------

fn rescan_batch_directories(db: &LibraryDb, cancelled: &Arc<AtomicBool>) -> Vec<Track> {
    let dirs = db.directories().unwrap_or_default();
    let existing_map = db.get_tracks_map().unwrap_or_default();
    let mut all_paths = Vec::new();
    for dir in &dirs {
        let mut dir_paths = Vec::new();
        if lyrics_core::collect_audio_paths(std::path::Path::new(dir), &mut dir_paths).is_ok() {
            dir_paths.sort();
            all_paths.extend(dir_paths);
        }
    }
    if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
        return Vec::new();
    }
    let scan_res =
        lyrics_core::scan_audio_paths_incremental(all_paths, Some(&existing_map), |_, _| {});
    if !scan_res.changed_tracks.is_empty() {
        let _ = db.upsert_tracks(&scan_res.changed_tracks);
    }
    db.tracks().unwrap_or_default()
}

/// What one finished track contributed to the run, so the single collector can
/// update stats and the UI without workers contending on a shared counter.
struct BatchTrackOutcome {
    entry: BatchLogEntry,
    synced: i32,
    plain: i32,
    not_found: i32,
    errors: i32,
}

/// What one provider contributed to a track, as the batch log summary shows it.
#[derive(Clone)]
enum ProviderEntry {
    Found(bool),
    NotFound,
    /// Candidates came back but every one failed the match filters.
    Rejected(String),
    Failed,
}

impl ProviderEntry {
    fn summary(&self, provider: ProviderName) -> String {
        match self {
            ProviderEntry::Found(synced) => format!(
                "✓ {} ({})",
                provider.label(),
                if *synced { "synced" } else { "plain" }
            ),
            ProviderEntry::Rejected(reason) => format!("✗ {} ({reason})", provider.label()),
            ProviderEntry::Failed => format!("⚠ {} (error)", provider.label()),
            ProviderEntry::NotFound => format!("✗ {}", provider.label()),
        }
    }
}

/// Records a provider event against its row, replacing any earlier optimistic
/// entry: a rejection arrives after the provider's "found" event and must not be
/// shown as a success.
fn record_provider_event(
    results: &mut Vec<(ProviderName, ProviderEntry)>,
    provider: ProviderName,
    entry: ProviderEntry,
) {
    if let Some(slot) = results.iter_mut().find(|(name, _)| *name == provider) {
        slot.1 = entry;
    } else {
        results.push((provider, entry));
    }
}

fn download_single_batch_track(
    db: &Mutex<LibraryDb>,
    track: &Track,
    mode: DownloadMode,
    shared: &SharedProviderSet,
    options: &DownloadOptions,
    cancelled: &Arc<AtomicBool>,
) -> BatchTrackOutcome {
    let provider_results = Arc::new(Mutex::new(Vec::<(ProviderName, ProviderEntry)>::new()));
    // "Replace All" is the user explicitly asking for new lyrics, so it must not be
    // answered from the cache the earlier attempt populated.
    let allow_cache = mode != DownloadMode::ReplaceAll;
    // The lock is only held to read the cache and clone provider handles; the
    // actual network search below runs with no database lock held.
    let providers = match db.lock() {
        Ok(guard) => providers_from_shared(&guard, track, shared, allow_cache),
        Err(_) => Err("Library database lock was poisoned".to_string()),
    };
    let outcome_res = match providers {
        Ok(providers) => {
            let pr_cb = Arc::clone(&provider_results);
            // Fast short-circuit only makes sense for a bulk run; the caller's
            // settings-derived options carry the tag/backup choices.
            let dl_options = DownloadOptions {
                fast_synced_short_circuit: true,
                ..(*options).clone()
            };
            download_track_with_options(
                track,
                mode,
                &providers,
                cancelled,
                dl_options,
                move |event| {
                    if let Ok(mut pr) = pr_cb.lock() {
                        match event {
                            DownloadEvent::ProviderFound { provider, synced } => {
                                record_provider_event(
                                    &mut pr,
                                    provider,
                                    ProviderEntry::Found(synced),
                                );
                            }
                            DownloadEvent::ProviderNotFound { provider } => {
                                record_provider_event(&mut pr, provider, ProviderEntry::NotFound);
                            }
                            DownloadEvent::ProviderRejected { provider, reason } => {
                                // A rejection supersedes the provider's earlier
                                // "found" event: none of its candidates survived.
                                record_provider_event(
                                    &mut pr,
                                    provider,
                                    ProviderEntry::Rejected(reason),
                                );
                            }
                            DownloadEvent::ProviderFailed { provider, .. } => {
                                record_provider_event(&mut pr, provider, ProviderEntry::Failed);
                            }
                            _ => {}
                        }
                    }
                },
            )
            .map_err(|e| e.to_string())
        }
        Err(e) => Err(e),
    };

    let pr_list = provider_results
        .lock()
        .map(|l| l.clone())
        .unwrap_or_default();
    let parts: Vec<String> = pr_list
        .iter()
        .map(|(provider, entry)| entry.summary(*provider))
        .collect();
    let providers_summary = if parts.is_empty() {
        "No provider responses".to_string()
    } else {
        parts.join("  |  ")
    };

    let mut synced_count = 0;
    let mut plain_count = 0;
    let mut not_found_count = 0;
    let mut error_count = 0;
    let (badge_text, badge_type, result_action) = match outcome_res {
        Ok(DownloadOutcome::Downloaded { provider, synced }) => {
            let status = if synced {
                LyricsStatus::Synced
            } else {
                LyricsStatus::Plain
            };
            // Brief write after the network work is done; never held over I/O.
            if let Ok(guard) = db.lock() {
                let _ =
                    guard.update_lyrics_status(&track.audio_path, status, Some(provider.label()));
            }
            if synced {
                synced_count += 1;
                (
                    "SYNCED",
                    "synced",
                    format!("→ Saved synced lyrics from {}", provider.label()),
                )
            } else {
                plain_count += 1;
                (
                    "PLAIN",
                    "plain",
                    format!("→ Saved plain lyrics from {}", provider.label()),
                )
            }
        }
        Ok(DownloadOutcome::NotFound) => {
            not_found_count += 1;
            if mode == DownloadMode::UpgradePlain {
                (
                    "KEPT PLAIN",
                    "plain",
                    "→ No synced lyrics found (kept plain)".to_string(),
                )
            } else {
                (
                    "NOT FOUND",
                    "missing",
                    "→ No matching lyrics found".to_string(),
                )
            }
        }
        Ok(DownloadOutcome::Skipped) => (
            "SKIPPED",
            "info",
            "→ Skipped (kept existing lyrics)".to_string(),
        ),
        Ok(DownloadOutcome::Cancelled) => {
            ("CANCELLED", "missing", "→ Cancelled by user".to_string())
        }
        Ok(DownloadOutcome::DryRun { .. }) => (
            "DRY RUN",
            "info",
            "→ Dry run (no lyrics written)".to_string(),
        ),
        Err(err) => {
            error_count += 1;
            ("ERROR", "error", format!("→ Error: {err}"))
        }
    };

    BatchTrackOutcome {
        entry: BatchLogEntry {
            timestamp: current_timestamp().into(),
            track_title: track.title.clone().into(),
            track_artist: track.artist.clone().into(),
            details: providers_summary.into(),
            action_text: result_action.into(),
            badge_text: badge_text.into(),
            badge_type: badge_type.into(),
            audio_path: track.audio_path.clone().into(),
        },
        synced: synced_count,
        plain: plain_count,
        not_found: not_found_count,
        errors: error_count,
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_batch_download_loop(
    db: &Mutex<LibraryDb>,
    candidates: &[Track],
    mode: DownloadMode,
    settings: &AppSettings,
    cancelled: &Arc<AtomicBool>,
    paused: &Arc<AtomicBool>,
    event_loop: &slint::Weak<MainWindow>,
    state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
    logs: &mut Vec<BatchLogEntry>,
) -> (BatchStats, bool) {
    let total_candidates = candidates.len();
    let stats = BatchStats {
        total: total_candidates as i32,
        processed: 0,
        remaining: total_candidates as i32,
        synced: 0,
        plain: 0,
        not_found: 0,
        errors: 0,
    };

    // Build every provider's HTTP client once per batch; per-track construction
    // is what made 1,000-song runs allocate a TLS stack per song.
    let shared_providers =
        match build_shared_providers(settings, mode != DownloadMode::UpgradePlain) {
            Ok(shared) => shared,
            Err(error) => {
                logs.push(BatchLogEntry {
                    timestamp: current_timestamp().into(),
                    track_title: "Provider Setup Error".into(),
                    track_artist: "System".into(),
                    details: format!("Could not prepare providers: {error}").into(),
                    action_text: "".into(),
                    badge_text: "ERROR".into(),
                    badge_type: "error".into(),
                    audio_path: "".into(),
                });
                let el = event_loop.clone();
                let logs_clone = logs.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = el.upgrade() {
                        w.set_batch_logs(ModelRc::new(VecModel::from(logs_clone)));
                    }
                });
                return (stats, false);
            }
        };

    // Loaded once per batch: the tag-embedding / backup choices must be the same
    // for every track, and re-reading settings per song would add file I/O to
    // each of the 1,000+ iterations. Shared behind an Arc because every worker
    // thread reads it.
    let download_options = Arc::new(DownloadOptions {
        embed_lyrics_in_tags: settings.embed_lyrics_in_tags,
        backup_before_overwrite: settings.backup_lyrics_before_overwrite,
        ..Default::default()
    });

    let processed_counter = Arc::new(AtomicUsize::new(0));
    let active_elapsed = Arc::new(Mutex::new(Duration::ZERO));
    let ticker_stop = Arc::new(AtomicBool::new(false));
    // Providers already announced as rate-limited during this batch, so each
    // cooldown produces exactly one informational log entry, not one per track.
    let announced_cooldowns: Mutex<HashSet<ProviderName>> = Mutex::new(HashSet::new());

    // Lightweight wall-clock ticker: it owns the live Elapsed/ETA line so the
    // workers never have to touch the UI thread for timing.
    let ticker = {
        let event_loop = event_loop.clone();
        let active_elapsed = Arc::clone(&active_elapsed);
        let processed_counter = Arc::clone(&processed_counter);
        let ticker_stop = Arc::clone(&ticker_stop);
        let cancelled = Arc::clone(cancelled);
        let paused = Arc::clone(paused);
        let total = total_candidates;
        thread::spawn(move || {
            let mut last_tick = Instant::now();
            let mut last_ui = Instant::now();
            while !ticker_stop.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(250));
                let now = Instant::now();
                let delta = now.saturating_duration_since(last_tick);
                last_tick = now;
                let running = !paused.load(Ordering::Relaxed) && !cancelled.load(Ordering::Relaxed);
                if running {
                    if let Ok(mut acc) = active_elapsed.lock() {
                        *acc += delta;
                    }
                }
                if now.saturating_duration_since(last_ui) >= Duration::from_secs(1) {
                    last_ui = now;
                    if ticker_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let elapsed = active_elapsed.lock().map(|d| *d).unwrap_or_default();
                    let processed = processed_counter.load(Ordering::Relaxed).min(total);
                    let elapsed_text =
                        format!("Elapsed: {}", format_duration_hms(elapsed.as_secs()));
                    let eta_text = format_eta_text(elapsed.as_secs_f64(), processed, total);
                    let limit_status = format_cooldown_status(&provider_cooldown_summary());
                    let el = event_loop.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = el.upgrade() {
                            w.set_batch_elapsed_text(elapsed_text.into());
                            w.set_batch_eta_text(eta_text.into());
                            w.set_batch_live_status(limit_status.into());
                        }
                    });
                }
            }
        })
    };

    // Stops the ticker even if a worker panics out of the scope below, so a
    // detached loop can never keep posting UI updates after this returns.
    struct StopOnDrop(Arc<AtomicBool>);
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let _ticker_stop_guard = StopOnDrop(Arc::clone(&ticker_stop));

    // Stats, the capped log tail, and the last library-refresh time share one
    // mutex, held only for microsecond-scale bookkeeping.
    let progress_state: Mutex<(BatchStats, Vec<BatchLogEntry>, Instant)> =
        Mutex::new((stats.clone(), Vec::new(), Instant::now()));
    let next_index = AtomicUsize::new(0);
    let worker_count = 4.min(total_candidates);

    {
        let next_index = &next_index;
        let progress = &progress_state;
        let shared = &shared_providers;
        let processed_counter = &processed_counter;
        let announced_cooldowns = &announced_cooldowns;
        let download_options = &download_options;

        thread::scope(|scope| {
            for _ in 0..worker_count {
                let event_loop = event_loop.clone();
                let state = Arc::clone(state);
                let art_loader = Arc::clone(art_loader);
                scope.spawn(move || loop {
                    if cancelled.load(Ordering::Relaxed) {
                        break;
                    }
                    while paused.load(Ordering::Relaxed) && !cancelled.load(Ordering::Relaxed) {
                        thread::sleep(Duration::from_millis(150));
                    }
                    if cancelled.load(Ordering::Relaxed) {
                        break;
                    }
                    let idx = next_index.fetch_add(1, Ordering::Relaxed);
                    if idx >= total_candidates {
                        break;
                    }
                    let track = &candidates[idx];
                    let outcome = download_single_batch_track(
                        db,
                        track,
                        mode,
                        shared,
                        download_options,
                        cancelled,
                    );
                    processed_counter.fetch_add(1, Ordering::Relaxed);

                    // Live rate-limit visibility: refresh the status line after each
                    // track and log each provider's first cooldown of this batch once.
                    let cooldowns = provider_cooldown_summary();
                    let limit_status = format_cooldown_status(&cooldowns);
                    let mut cooldown_entries: Vec<BatchLogEntry> = Vec::new();
                    if let Ok(mut announced) = announced_cooldowns.lock() {
                        for (provider, secs) in &cooldowns {
                            if announced.insert(*provider) {
                                cooldown_entries.push(BatchLogEntry {
                                    timestamp: current_timestamp().into(),
                                    track_title: format!("{} Rate Limit Reached", provider.label())
                                        .into(),
                                    track_artist: "Rate Limiter".into(),
                                    details: format!(
                                        "Paused for {} — skipping and continuing with remaining providers",
                                        format_duration_hms(*secs)
                                    )
                                    .into(),
                                    action_text: "".into(),
                                    badge_text: "LIMIT".into(),
                                    badge_type: "info".into(),
                                    audio_path: "".into(),
                                });
                            }
                        }
                    }
                    let (refresh_library, ui_update) = match progress.lock() {
                        Ok(mut guard) => {
                            let (shared_stats, shared_logs, last_refresh) = &mut *guard;
                            shared_stats.processed += 1;
                            shared_stats.remaining =
                                (total_candidates as i32 - shared_stats.processed).max(0);
                            shared_stats.synced += outcome.synced;
                            shared_stats.plain += outcome.plain;
                            shared_stats.not_found += outcome.not_found;
                            shared_stats.errors += outcome.errors;
                            shared_logs.push(outcome.entry.clone());
                            for cooldown_entry in &cooldown_entries {
                                shared_logs.push(cooldown_entry.clone());
                            }
                            if shared_logs.len() > 500 {
                                let drop_count = shared_logs.len() - 500;
                                shared_logs.drain(0..drop_count);
                            }
                            let refresh = last_refresh.elapsed() >= Duration::from_secs(3);
                            if refresh {
                                *last_refresh = Instant::now();
                            }
                            let done = shared_stats.processed as usize;
                            (
                                refresh,
                                Some((
                                    done as f32 / total_candidates as f32,
                                    format!("{done} / {total_candidates}"),
                                    shared_stats.clone(),
                                    outcome.entry,
                                )),
                            )
                        }
                        Err(_) => (false, None),
                    };

                    if let Some((progress_value, progress_text, stats_snapshot, entry)) = ui_update
                    {
                        let el = event_loop.clone();
                        let current = format!("{} — {}", track.artist, track.title);
                        // Push just this entry into the model the UI already holds;
                        // cloning the whole Vec every track is what made 1,000-song
                        // runs stutter.
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(w) = el.upgrade() {
                                w.set_batch_progress(progress_value);
                                w.set_batch_progress_text(progress_text.into());
                                w.set_batch_current_track(current.into());
                                w.set_batch_stats(stats_snapshot);
                                w.set_batch_live_status(limit_status.into());
                                let model = w.get_batch_logs();
                                if let Some(vec) =
                                    model.as_any().downcast_ref::<VecModel<BatchLogEntry>>()
                                {
                                    vec.push(entry);
                                    for cooldown_entry in cooldown_entries {
                                        vec.push(cooldown_entry);
                                    }
                                    if vec.row_count() > 500 {
                                        vec.remove(0);
                                    }
                                }
                            }
                        });
                    }

                    if refresh_library {
                        let el = event_loop.clone();
                        let st = Arc::clone(&state);
                        let ac = Arc::clone(&art_loader);
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(w) = el.upgrade() {
                                load_library_into_ui(&w, &st, &ac);
                            }
                        });
                    }

                    if cancelled.load(Ordering::Relaxed) {
                        break;
                    }
                });
            }
        });
    }

    ticker_stop.store(true, Ordering::Relaxed);
    let _ = ticker.join();

    let (final_stats, shared_logs) = match progress_state.into_inner() {
        Ok((final_stats, shared_logs, _)) => (final_stats, shared_logs),
        Err(poisoned) => {
            let (final_stats, shared_logs, _) = poisoned.into_inner();
            (final_stats, shared_logs)
        }
    };
    logs.extend(shared_logs);
    if logs.len() > 500 {
        let drop_count = logs.len() - 500;
        logs.drain(0..drop_count);
    }

    (final_stats, cancelled.load(Ordering::Relaxed))
}

#[allow(clippy::too_many_arguments)]
fn finish_batch_worker(
    event_loop: &slint::Weak<MainWindow>,
    state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
    job_ctrl: &Arc<Mutex<Option<ActiveBatchJob>>>,
    logs: Vec<BatchLogEntry>,
    stats: BatchStats,
    total_candidates: usize,
    was_cancelled: bool,
    mode: DownloadMode,
) {
    if let Ok(mut lock) = job_ctrl.lock() {
        *lock = None;
    }

    let el = event_loop.clone();
    let st = Arc::clone(state);
    let ac = Arc::clone(art_loader);
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(w) = el.upgrade() {
            w.set_batch_logs(ModelRc::new(VecModel::from(logs)));
            w.set_batch_stats(stats.clone());
            w.set_batch_progress(1.0);
            w.set_batch_progress_text(format!("{}/{}", stats.processed, total_candidates).into());
            w.set_batch_current_track(
                if was_cancelled {
                    "Batch download stopped."
                } else {
                    "Batch download completed!"
                }
                .into(),
            );
            w.set_batch_phase_text(
                format!(
                    "Finished: {} synced, {} plain, {} not found, {} errors",
                    stats.synced, stats.plain, stats.not_found, stats.errors
                )
                .into(),
            );
            w.set_batch_live_status("".into());
            w.set_batch_is_running(false);
            w.set_batch_is_finished(true);
            let summary = if mode == DownloadMode::UpgradePlain {
                if was_cancelled {
                    format!(
                        "Batch upgrade stopped: {} upgraded to synced, {} kept plain.",
                        stats.synced, stats.not_found
                    )
                } else {
                    format!(
                        "Batch upgrade complete: {} upgraded to synced, {} kept plain.",
                        stats.synced, stats.not_found
                    )
                }
            } else if was_cancelled {
                format!(
                    "Batch download stopped: {} synced, {} plain.",
                    stats.synced, stats.plain
                )
            } else {
                format!(
                    "Batch download complete: {} synced, {} plain.",
                    stats.synced, stats.plain
                )
            };
            w.set_batch_eta_text(
                if was_cancelled {
                    "Remaining: Stopped"
                } else {
                    "Remaining: 00:00"
                }
                .into(),
            );
            // Sticky only while the summary is being published; single-track
            // messages clear the flag again so they still fade after 5 seconds.
            w.set_lyrics_action_sticky(true);
            w.set_lyrics_action_is_busy(false);
            w.set_lyrics_action_is_error(false);
            w.set_lyrics_action_status(summary.clone().into());
            load_library_into_ui(&w, &st, &ac);
            crate::notify_desktop(
                if was_cancelled {
                    "Batch Download Stopped"
                } else {
                    "Batch Download Complete"
                },
                &summary,
            );
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn run_batch_download_worker(
    event_loop: slint::Weak<MainWindow>,
    state: Arc<Mutex<AppState>>,
    art_loader: Arc<ArtLoader>,
    job_ctrl: Arc<Mutex<Option<ActiveBatchJob>>>,
    cancelled: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    mode: DownloadMode,
    mut logs: Vec<BatchLogEntry>,
) {
    let db = match open_database() {
        Ok(db) => db,
        Err(e) => {
            logs.push(BatchLogEntry {
                timestamp: current_timestamp().into(),
                track_title: "Database Error".into(),
                track_artist: "System".into(),
                details: format!("Could not open database: {e}").into(),
                action_text: "".into(),
                badge_text: "ERROR".into(),
                badge_type: "error".into(),
                audio_path: "".into(),
            });
            let el = event_loop.clone();
            let logs_clone = logs.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = el.upgrade() {
                    w.set_batch_logs(ModelRc::new(VecModel::from(logs_clone)));
                    w.set_batch_is_running(false);
                    w.set_batch_is_finished(true);
                    w.set_batch_phase_text("Error opening database".into());
                }
            });
            return;
        }
    };

    let all_tracks = rescan_batch_directories(&db, &cancelled);
    let el = event_loop.clone();
    let st = Arc::clone(&state);
    let ac = Arc::clone(&art_loader);
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(w) = el.upgrade() {
            ac.reset_after_scan();
            load_library_into_ui(&w, &st, &ac);
        }
    });

    logs.push(BatchLogEntry {
        timestamp: current_timestamp().into(),
        track_title: "Rescan Complete".into(),
        track_artist: "Library".into(),
        details: format!("Discovered {} total tracks in library.", all_tracks.len()).into(),
        action_text: "".into(),
        badge_text: "SCAN".into(),
        badge_type: "scan".into(),
        audio_path: "".into(),
    });

    let el = event_loop.clone();
    let logs_clone = logs.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(w) = el.upgrade() {
            w.set_batch_logs(ModelRc::new(VecModel::from(logs_clone)));
        }
    });

    if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }

    let scope = state
        .lock()
        .map(|s| s.batch_scope.clone())
        .unwrap_or_default();
    let candidates: Vec<Track> = all_tracks
        .into_iter()
        .filter(|t| scope.matches(t) && t.should_download(mode))
        .collect();
    let total_candidates = candidates.len();
    if total_candidates == 0 {
        logs.push(BatchLogEntry {
            timestamp: current_timestamp().into(),
            track_title: "No Matching Songs".into(),
            track_artist: "Batch".into(),
            details: "No tracks matching this download criteria were found in your library.".into(),
            action_text: "".into(),
            badge_text: "INFO".into(),
            badge_type: "info".into(),
            audio_path: "".into(),
        });
        let el = event_loop.clone();
        let logs_clone = logs.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(w) = el.upgrade() {
                w.set_batch_logs(ModelRc::new(VecModel::from(logs_clone)));
                w.set_batch_progress(1.0);
                w.set_batch_progress_text("0 / 0".into());
                w.set_batch_phase_text("Completed: No matching tracks found".into());
                w.set_batch_current_track("No tracks to download".into());
                w.set_batch_is_running(false);
                w.set_batch_is_finished(true);
                w.set_batch_eta_text("Remaining: 00:00".into());
                w.set_lyrics_action_sticky(true);
                w.set_lyrics_action_is_busy(false);
                w.set_lyrics_action_is_error(false);
                let summary = "Batch download complete: no matching tracks found.";
                w.set_lyrics_action_status(summary.into());
                crate::notify_desktop("Batch Download Complete", summary);
            }
        });
        return;
    }

    let settings = load_settings().unwrap_or_default();
    let el = event_loop.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(w) = el.upgrade() {
            w.set_batch_phase_text(
                format!("Phase 2: Downloading lyrics ({} tracks)", total_candidates).into(),
            );
        }
    });

    // Workers share one database handle behind a mutex; it is only held for the
    // brief cache lookups and status writes, never across network I/O.
    let db_lock = Mutex::new(db);
    let (stats, was_cancelled) = execute_batch_download_loop(
        &db_lock,
        &candidates,
        mode,
        &settings,
        &cancelled,
        &paused,
        &event_loop,
        &state,
        &art_loader,
        &mut logs,
    );

    logs.push(BatchLogEntry {
        timestamp: current_timestamp().into(),
        track_title: if was_cancelled {
            "Process Stopped"
        } else {
            "Process Finished"
        }
        .into(),
        track_artist: "Batch".into(),
        details: format!(
            "Processed {}/{} tracks. Synced: {}, Plain: {}, Not Found: {}, Errors: {}",
            stats.processed,
            total_candidates,
            stats.synced,
            stats.plain,
            stats.not_found,
            stats.errors
        )
        .into(),
        action_text: "".into(),
        badge_text: if was_cancelled { "STOPPED" } else { "DONE" }.into(),
        badge_type: if was_cancelled { "missing" } else { "synced" }.into(),
        audio_path: "".into(),
    });

    finish_batch_worker(
        &event_loop,
        &state,
        &art_loader,
        &job_ctrl,
        logs,
        stats,
        total_candidates,
        was_cancelled,
        mode,
    );
}

// ---------------------------------------------------------------------------
// Wiring Helpers (<150 lines each)
// ---------------------------------------------------------------------------

pub(crate) fn open_batch_dialog(w: &MainWindow, state: &Arc<Mutex<AppState>>) {
    if w.get_batch_is_running() {
        w.set_batch_download_open(true);
        return;
    }
    let Ok(s) = state.lock() else { return };
    let scope_tracks: Vec<&Track> = s
        .all_tracks
        .iter()
        .filter(|t| s.batch_scope.matches(t))
        .collect();
    let total = scope_tracks.len() as i32;
    let missing = scope_tracks
        .iter()
        .filter(|t| t.status == LyricsStatus::Missing)
        .count() as i32;
    let plain = scope_tracks
        .iter()
        .filter(|t| t.status == LyricsStatus::Plain)
        .count() as i32;
    let suspicious = scope_tracks
        .iter()
        .filter(|t| t.status == LyricsStatus::Suspicious)
        .count() as i32;
    let scope_label = s
        .batch_scope
        .label()
        .map(|(kind, name)| format!("{kind}: {name}"))
        .unwrap_or_default();
    drop(s);

    w.set_batch_scope_label(scope_label.into());
    w.set_batch_total_count(total);
    w.set_batch_missing_count(missing);
    w.set_batch_plain_count(plain);
    w.set_batch_suspicious_count(suspicious);
    w.set_batch_download_stage(0);
    w.set_batch_download_open(true);
}

pub(crate) fn wire_batch_dialog(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
    job_ctrl: &Arc<Mutex<Option<ActiveBatchJob>>>,
) {
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        window.on_download_all(move || {
            let Some(w) = weak.upgrade() else { return };
            if let Ok(mut s) = state.lock() {
                s.batch_scope = crate::library_model::BatchScope::Library;
            }
            open_batch_dialog(&w, &state);
        });
    }
    {
        let weak = window.as_weak();
        window.on_batch_close(move || {
            if let Some(w) = weak.upgrade() {
                if !w.get_batch_is_running() && w.get_batch_is_finished() {
                    w.set_batch_is_finished(false);
                    w.set_batch_pill_dismissed(true);
                    w.set_batch_download_stage(0);
                }
                w.set_batch_download_open(false);
            }
        });
    }
    {
        let job = Arc::clone(job_ctrl);
        let weak = window.as_weak();
        window.on_batch_pause_resume(move || {
            if let Ok(lock) = job.lock() {
                if let Some(ref handle) = *lock {
                    let was_paused = handle.paused.load(std::sync::atomic::Ordering::Relaxed);
                    handle
                        .paused
                        .store(!was_paused, std::sync::atomic::Ordering::Relaxed);
                    if let Some(w) = weak.upgrade() {
                        w.set_batch_is_paused(!was_paused);
                    }
                }
            }
        });
    }
    {
        let job = Arc::clone(job_ctrl);
        let weak = window.as_weak();
        window.on_batch_stop(move || {
            if let Ok(mut lock) = job.lock() {
                if let Some(ref handle) = *lock {
                    handle
                        .cancelled
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    if let Some(w) = weak.upgrade() {
                        w.set_batch_is_running(false);
                        w.set_batch_is_finished(true);
                        w.set_batch_phase_text("Stopping process...".into());
                    }
                }
                *lock = None;
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let cache = Arc::clone(art_loader);
        let job_ctrl = Arc::clone(job_ctrl);
        window.on_batch_start_mode(move |mode_idx| {
            let Some(w) = weak.upgrade() else { return };
            let (mode, mode_title) = match mode_idx {
                0 => (DownloadMode::ReplaceAll, "Batch Download: Whole Directory"),
                1 => (DownloadMode::MissingOnly, "Batch Download: Missing Only"),
                2 => (
                    DownloadMode::UpgradePlain,
                    "Batch Download: Upgrade Plain to Synced",
                ),
                3 => (
                    DownloadMode::FixSuspicious,
                    "Batch Download: Fix Suspicious",
                ),
                _ => (DownloadMode::MissingOnly, "Batch Download"),
            };

            let cancelled = Arc::new(AtomicBool::new(false));
            let paused = Arc::new(AtomicBool::new(false));
            if let Ok(mut lock) = job_ctrl.lock() {
                *lock = Some(ActiveBatchJob {
                    cancelled: Arc::clone(&cancelled),
                    paused: Arc::clone(&paused),
                });
            }

            w.set_batch_scope_label("".into());
            w.set_batch_mode_title(SharedString::from(mode_title));
            w.set_batch_phase_text(SharedString::from(
                "Phase 1: Rescanning music directories...",
            ));
            w.set_batch_current_track(SharedString::from("Rescanning music directories..."));
            w.set_batch_progress(0.0);
            w.set_batch_progress_text(SharedString::from("Rescanning..."));
            w.set_batch_elapsed_text("Elapsed: 00:00".into());
            w.set_batch_eta_text("Remaining: Calculating…".into());
            w.set_batch_live_status("".into());
            w.set_batch_stats(BatchStats {
                total: 0,
                processed: 0,
                remaining: 0,
                synced: 0,
                plain: 0,
                not_found: 0,
                errors: 0,
            });

            let initial_logs = vec![BatchLogEntry {
                timestamp: current_timestamp().into(),
                track_title: "Rescan Directories".into(),
                track_artist: "Library".into(),
                details: "Rescanning music folders to update tracks before starting download..."
                    .into(),
                action_text: "".into(),
                badge_text: "SCAN".into(),
                badge_type: "scan".into(),
                audio_path: "".into(),
            }];
            w.set_batch_logs(ModelRc::new(VecModel::from(initial_logs.clone())));

            w.set_batch_download_stage(1);
            w.set_batch_is_running(true);
            w.set_batch_is_paused(false);
            w.set_batch_pill_dismissed(false);
            w.set_batch_is_finished(false);

            let event_loop = w.as_weak();
            let state = Arc::clone(&state);
            let art_loader = Arc::clone(&cache);
            let job_ctrl = Arc::clone(&job_ctrl);
            thread::spawn(move || {
                run_batch_download_worker(
                    event_loop,
                    state,
                    art_loader,
                    job_ctrl,
                    cancelled,
                    paused,
                    mode,
                    initial_logs,
                );
            });
        });
    }
}

pub(crate) fn wire_single_track_downloads(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    audio: &Arc<Mutex<RodioAudioEngine>>,
    art_loader: &Arc<ArtLoader>,
    lyric_state: &Arc<Mutex<Vec<LrcLine>>>,
) {
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let cache = Arc::clone(art_loader);
        let engine = Arc::clone(audio);
        let lyrics = Arc::clone(lyric_state);
        window.on_fetch_track(move |row_idx| {
            let track = {
                let Ok(s) = state.lock() else { return };
                s.filtered_tracks
                    .get(row_idx as usize)
                    .and_then(|&idx| s.all_tracks.get(idx))
                    .cloned()
            };
            let Some(track) = track else {
                if let Some(w) = weak.upgrade() {
                    w.set_lyrics_action_is_busy(false);
                    w.set_lyrics_action_is_error(false);
                    w.set_lyrics_action_sticky(false);
                    w.set_lyrics_action_status("No track selected.".into());
                }
                return;
            };
            // A row action must never silently replace the lyrics panel with the
            // playing track's lyrics: only refresh the panel when the row itself
            // is the playing track.
            let is_current = engine
                .lock()
                .ok()
                .and_then(|e| e.current_path.clone())
                .as_deref()
                == Some(track.audio_path.as_str());
            if let Some(w) = weak.upgrade() {
                w.set_lyrics_action_is_error(false);
                w.set_lyrics_action_is_busy(true);
                // A single-track message must still auto-clear after the batch
                // left the toast sticky.
                w.set_lyrics_action_sticky(false);
                w.set_lyrics_action_status(
                    format!("Fetching lyrics for {} — {}…", track.artist, track.title).into(),
                );
            }
            spawn_slow_fetch_notice(weak.clone(), format!("{} — {}", track.artist, track.title));
            let event_loop = weak.clone();
            let state = Arc::clone(&state);
            let art_loader = Arc::clone(&cache);
            let lyric_state = Arc::clone(&lyrics);
            thread::spawn(move || {
                let progress_weak = event_loop.clone();
                let result = fetch_and_save_track_lyrics_with_events(
                    &track,
                    DownloadMode::ReplaceAll,
                    move |event| {
                        if let Some(text) = fetch_progress_text(&event) {
                            let weak = progress_weak.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(w) = weak.upgrade() {
                                    w.set_lyrics_action_is_busy(true);
                                    w.set_lyrics_action_is_error(false);
                                    w.set_lyrics_action_status(text.into());
                                }
                            });
                        }
                    },
                );
                let (message, is_error) = lyrics_action_message(&result);
                let refreshed = refreshed_track(&track, &result);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = event_loop.upgrade() {
                        w.set_lyrics_action_is_busy(false);
                        w.set_lyrics_action_is_error(is_error);
                        w.set_lyrics_action_status(message.into());
                        load_library_into_ui(&w, &state, &art_loader);
                        if is_current {
                            if let Some(track) = refreshed {
                                refresh_lyrics_panel(&w, &track, &lyric_state);
                            }
                        }
                    }
                });
            });
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let cache = Arc::clone(art_loader);
        window.on_health_fetch_lyrics_by_path(move |audio_path| {
            let track = {
                let Ok(s) = state.lock() else { return };
                let p_str = audio_path.as_str();
                s.all_tracks
                    .iter()
                    .find(|t| {
                        t.audio_path == p_str
                            || t.audio_path.eq_ignore_ascii_case(p_str)
                            || std::path::Path::new(&t.audio_path) == std::path::Path::new(p_str)
                    })
                    .cloned()
                    .or_else(|| {
                        let target_stem = std::path::Path::new(p_str).file_stem()?.to_str()?;
                        s.all_tracks
                            .iter()
                            .find(|t| {
                                std::path::Path::new(&t.audio_path)
                                    .file_stem()
                                    .and_then(|st| st.to_str())
                                    == Some(target_stem)
                            })
                            .cloned()
                    })
            };
            let Some(track) = track else {
                if let Some(w) = weak.upgrade() {
                    w.set_lyrics_action_is_busy(false);
                    w.set_lyrics_action_is_error(false);
                    w.set_lyrics_action_status(
                        "This song is no longer in the library. Run Refresh audit.".into(),
                    );
                }
                return;
            };
            if let Some(w) = weak.upgrade() {
                w.set_lyrics_action_is_error(false);
                w.set_lyrics_action_is_busy(true);
                // A single-track message must still auto-clear after the batch
                // left the toast sticky.
                w.set_lyrics_action_sticky(false);
                w.set_lyrics_action_status(
                    format!("Fetching lyrics for {} — {}…", track.artist, track.title).into(),
                );
            }
            let event_loop = weak.clone();
            let state = Arc::clone(&state);
            let art_loader = Arc::clone(&cache);
            thread::spawn(move || {
                let progress_weak = event_loop.clone();
                let result = fetch_and_save_track_lyrics_with_events(
                    &track,
                    DownloadMode::ReplaceAll,
                    move |event| {
                        if let Some(text) = fetch_progress_text(&event) {
                            let weak = progress_weak.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(w) = weak.upgrade() {
                                    w.set_lyrics_action_is_busy(true);
                                    w.set_lyrics_action_is_error(false);
                                    w.set_lyrics_action_status(text.into());
                                }
                            });
                        }
                    },
                );
                let (message, is_error) = lyrics_action_message(&result);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = event_loop.upgrade() {
                        w.set_lyrics_action_is_busy(false);
                        w.set_lyrics_action_is_error(is_error);
                        w.set_lyrics_action_status(message.into());
                        load_library_into_ui(&w, &state, &art_loader);
                    }
                });
            });
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let engine = Arc::clone(audio);
        let cache = Arc::clone(art_loader);
        let lyrics = Arc::clone(lyric_state);
        window.on_fetch_current_lyrics(move || {
            let current_path = engine.lock().ok().and_then(|e| e.current_path.clone());
            let track = current_path.and_then(|path| {
                state
                    .lock()
                    .ok()
                    .and_then(|s| s.all_tracks.iter().find(|t| t.audio_path == path).cloned())
            });
            let Some(track) = track else {
                if let Some(w) = weak.upgrade() {
                    w.set_lyrics_action_is_busy(false);
                    w.set_lyrics_action_is_error(false);
                    w.set_lyrics_action_sticky(false);
                    w.set_lyrics_action_status("No track selected.".into());
                }
                return;
            };
            if let Some(w) = weak.upgrade() {
                w.set_lyrics_action_is_error(false);
                w.set_lyrics_action_is_busy(true);
                // A single-track message must still auto-clear after the batch
                // left the toast sticky.
                w.set_lyrics_action_sticky(false);
                w.set_lyrics_action_status(
                    format!("Fetching lyrics for {} — {}…", track.artist, track.title).into(),
                );
            }
            spawn_slow_fetch_notice(weak.clone(), format!("{} — {}", track.artist, track.title));
            let event_loop = weak.clone();
            let state = Arc::clone(&state);
            let art_loader = Arc::clone(&cache);
            let lyric_state = Arc::clone(&lyrics);
            thread::spawn(move || {
                let progress_weak = event_loop.clone();
                let result = fetch_and_save_track_lyrics_with_events(
                    &track,
                    DownloadMode::ReplaceAll,
                    move |event| {
                        if let Some(text) = fetch_progress_text(&event) {
                            let weak = progress_weak.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(w) = weak.upgrade() {
                                    w.set_lyrics_action_is_busy(true);
                                    w.set_lyrics_action_is_error(false);
                                    w.set_lyrics_action_status(text.into());
                                }
                            });
                        }
                    },
                );
                let (message, is_error) = lyrics_action_message(&result);
                let refreshed = refreshed_track(&track, &result);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = event_loop.upgrade() {
                        w.set_lyrics_action_is_busy(false);
                        w.set_lyrics_action_is_error(is_error);
                        w.set_lyrics_action_status(message.into());
                        load_library_into_ui(&w, &state, &art_loader);
                        if let Some(track) = refreshed {
                            refresh_lyrics_panel(&w, &track, &lyric_state);
                        }
                    }
                });
            });
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let audio_eng = Arc::clone(audio);
        let lyric_st = Arc::clone(lyric_state);
        let cache = Arc::clone(art_loader);
        window.on_replace_lyrics(move || {
            let current_path = audio_eng.lock().ok().and_then(|e| e.current_path.clone());
            let Ok(s) = state.lock() else { return };
            let track_opt = if let Some(ref path) = current_path {
                s.all_tracks.iter().find(|t| &t.audio_path == path).cloned()
            } else if let Some(row) = s.current_filtered_row {
                s.filtered_tracks
                    .get(row)
                    .and_then(|&idx| s.all_tracks.get(idx))
                    .cloned()
            } else {
                None
            };
            let Some(track) = track_opt else {
                if let Some(w) = weak.upgrade() {
                    w.set_lyrics_action_is_busy(false);
                    w.set_lyrics_action_is_error(false);
                    w.set_lyrics_action_sticky(false);
                    w.set_lyrics_action_status("No track selected.".into());
                }
                return;
            };
            drop(s);

            if let Some(w) = weak.upgrade() {
                w.set_lyrics_action_is_error(false);
                w.set_lyrics_action_is_busy(true);
                w.set_lyrics_action_sticky(false);
                w.set_lyrics_action_status(
                    format!("Replacing lyrics for {} — {}…", track.artist, track.title).into(),
                );
            }

            let event_loop = weak.clone();
            let state = Arc::clone(&state);
            let art_loader = Arc::clone(&cache);
            let lyric_state = Arc::clone(&lyric_st);
            thread::spawn(move || {
                let result = (|| -> Result<Option<(LyricsStatus, ProviderName)>, String> {
                    let db = open_database()?;
                    let settings = load_settings().map_err(|e| e.to_string())?;
                    // A replacement must not be answered from the cache: the
                    // cached row is the file the user is trying to replace.
                    let providers =
                        providers_for_settings_with_cache(&db, &track, &settings, false)?;
                    let cancelled = AtomicBool::new(false);
                    let options = DownloadOptions {
                        embed_lyrics_in_tags: settings.embed_lyrics_in_tags,
                        backup_before_overwrite: settings.backup_lyrics_before_overwrite,
                        ..Default::default()
                    };
                    let outcome = download_track_with_options(
                        &track,
                        DownloadMode::ReplaceAll,
                        &providers,
                        &cancelled,
                        options,
                        |_| {},
                    )
                    .map_err(|e| e.to_string())?;
                    match outcome {
                        DownloadOutcome::Downloaded { provider, synced } => {
                            let status = if synced {
                                LyricsStatus::Synced
                            } else {
                                LyricsStatus::Plain
                            };
                            db.update_lyrics_status(
                                &track.audio_path,
                                status,
                                Some(provider.label()),
                            )
                            .map_err(|e| e.to_string())?;
                            Ok(Some((status, provider)))
                        }
                        DownloadOutcome::NotFound
                        | DownloadOutcome::Skipped
                        | DownloadOutcome::Cancelled => Ok(None),
                        DownloadOutcome::DryRun { .. } => {
                            Err("Provider returned a preview instead of saving lyrics.".to_string())
                        }
                    }
                })();
                let (message, is_error) = lyrics_action_message(&result);
                let refreshed = refreshed_track(&track, &result);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = event_loop.upgrade() {
                        w.set_lyrics_action_is_busy(false);
                        w.set_lyrics_action_is_error(is_error);
                        w.set_lyrics_action_status(message.into());
                        load_library_into_ui(&w, &state, &art_loader);
                        if let Some(track) = refreshed {
                            refresh_lyrics_panel(&w, &track, &lyric_state);
                        }
                    }
                });
            });
        });
    }
}

/// Presents an Identify result without pretending an unchanged tag is a match,
/// and fills the suggestion card's confidence/reason so the user can judge it.
fn finish_identification(
    window: &MainWindow,
    track: &Track,
    suggestion: Option<IdentificationSuggestion>,
) {
    window.set_lyrics_is_identifying(false);
    window.set_lyrics_action_is_busy(false);
    window.set_lyrics_action_is_error(false);
    // A single-track identify result auto-clears like any other action message.
    window.set_lyrics_action_sticky(false);
    match suggestion {
        Some(sug) => {
            let percent = (sug.confidence * 100.0).round().clamp(0.0, 100.0) as i32;
            let same_tags = sug
                .suggested_artist
                .trim()
                .eq_ignore_ascii_case(track.artist.trim())
                && sug
                    .suggested_title
                    .trim()
                    .eq_ignore_ascii_case(track.title.trim());
            window.set_lyrics_suggestion_confidence(percent);
            window.set_lyrics_suggestion_reason(sug.reason.clone().into());
            if same_tags {
                window.set_lyrics_has_identification_suggestion(false);
                window.set_lyrics_action_status(
                    format!("Tags already look correct ({percent}% confidence).").into(),
                );
            } else {
                window.set_lyrics_suggested_artist(sug.suggested_artist.clone().into());
                window.set_lyrics_suggested_title(sug.suggested_title.clone().into());
                window.set_lyrics_suggested_album(sug.suggested_album.unwrap_or_default().into());
                window.set_lyrics_has_identification_suggestion(true);
                window.set_lyrics_action_status(
                    format!(
                        "Match found: {} — {} ({percent}%).",
                        sug.suggested_artist, sug.suggested_title
                    )
                    .into(),
                );
            }
        }
        None => {
            window.set_lyrics_has_identification_suggestion(false);
            window.set_lyrics_action_status(
                "No better match found. Use Search all platforms to pick lyrics manually.".into(),
            );
        }
    }
}

fn wire_identify_track_actions(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    audio: &Arc<Mutex<RodioAudioEngine>>,
) {
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        window.on_identify_track(move |row_idx| {
            let Ok(s) = state.lock() else { return };
            let row = row_idx as usize;
            let Some(&track_idx) = s.filtered_tracks.get(row) else {
                if let Some(w) = weak.upgrade() {
                    w.set_lyrics_action_is_busy(false);
                    w.set_lyrics_action_status("No track selected.".into());
                }
                return;
            };
            let Some(track) = s.all_tracks.get(track_idx).cloned() else {
                if let Some(w) = weak.upgrade() {
                    w.set_lyrics_action_is_busy(false);
                    w.set_lyrics_action_status("No track selected.".into());
                }
                return;
            };
            drop(s);
            let event_loop = weak.clone();
            if let Some(w) = event_loop.upgrade() {
                w.set_lyrics_is_identifying(true);
                w.set_lyrics_action_is_busy(true);
                w.set_lyrics_action_sticky(false);
            }
            thread::spawn(move || {
                let settings = load_settings().unwrap_or_default();
                let lrclib_url = if settings.lrclib_enabled {
                    Some(settings.lrclib_base_url.as_str())
                } else {
                    None
                };
                let suggestion = lyrics_core::identify_track(&track, lrclib_url);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = event_loop.upgrade() {
                        finish_identification(&w, &track, suggestion);
                    }
                });
            });
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let engine = Arc::clone(audio);
        window.on_identify_current_track(move || {
            let Ok(eng) = engine.lock() else { return };
            let Some(current_path) = eng.current_path.clone() else {
                if let Some(w) = weak.upgrade() {
                    w.set_lyrics_is_identifying(false);
                    w.set_lyrics_action_is_busy(false);
                    w.set_lyrics_action_status("No track selected.".into());
                }
                return;
            };
            drop(eng);
            let Ok(s) = state.lock() else { return };
            let Some(track) = s
                .all_tracks
                .iter()
                .find(|t| t.audio_path == current_path)
                .cloned()
            else {
                if let Some(w) = weak.upgrade() {
                    w.set_lyrics_is_identifying(false);
                    w.set_lyrics_action_is_busy(false);
                    w.set_lyrics_action_status("No track selected.".into());
                }
                return;
            };
            drop(s);
            let event_loop = weak.clone();
            if let Some(w) = event_loop.upgrade() {
                w.set_lyrics_is_identifying(true);
                w.set_lyrics_action_is_busy(true);
                w.set_lyrics_action_sticky(false);
            }
            thread::spawn(move || {
                let settings = load_settings().unwrap_or_default();
                let lrclib_url = if settings.lrclib_enabled {
                    Some(settings.lrclib_base_url.as_str())
                } else {
                    None
                };
                let suggestion = lyrics_core::identify_track(&track, lrclib_url);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = event_loop.upgrade() {
                        finish_identification(&w, &track, suggestion);
                    }
                });
            });
        });
    }
}

fn wire_accept_and_ignore_identification(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    audio: &Arc<Mutex<RodioAudioEngine>>,
    art_loader: &Arc<ArtLoader>,
) {
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let audio_eng = Arc::clone(audio);
        let cache = Arc::clone(art_loader);
        window.on_accept_current_identification(move || {
            let Some(w) = weak.upgrade() else { return };
            let current_path = audio_eng.lock().ok().and_then(|e| e.current_path.clone());
            let Ok(s) = state.lock() else { return };
            let track_opt = if let Some(ref path) = current_path {
                s.all_tracks.iter().find(|t| &t.audio_path == path).cloned()
            } else if let Some(row) = s.current_filtered_row {
                s.filtered_tracks
                    .get(row)
                    .and_then(|&idx| s.all_tracks.get(idx))
                    .cloned()
            } else {
                None
            };
            let Some(mut track) = track_opt else { return };
            drop(s);

            let suggested_artist = w.get_lyrics_suggested_artist().to_string();
            let suggested_title = w.get_lyrics_suggested_title().to_string();
            let suggested_album = w.get_lyrics_suggested_album().to_string();
            w.set_lyrics_has_identification_suggestion(false);

            let suggestion = lyrics_core::IdentificationSuggestion {
                current_artist: track.artist.clone(),
                current_title: track.title.clone(),
                current_album: track.album.clone(),
                suggested_artist: suggested_artist.clone(),
                suggested_title: suggested_title.clone(),
                suggested_album: if suggested_album.trim().is_empty() {
                    None
                } else {
                    Some(suggested_album)
                },
                confidence: 1.0,
                source: "user_accepted".to_string(),
                reason: "Accepted by user".to_string(),
            };

            let event_loop = weak.clone();
            let state = Arc::clone(&state);
            let art_loader = Arc::clone(&cache);
            thread::spawn(move || {
                let _ = (|| -> Result<(), String> {
                    apply_accepted_identification(&mut track, &suggestion)?;
                    if let Ok(mut s) = state.lock() {
                        if let Some(t) = s
                            .all_tracks
                            .iter_mut()
                            .find(|t| t.audio_path == track.audio_path)
                        {
                            t.artist = track.artist.clone();
                            t.title = track.title.clone();
                            t.album = track.album.clone();
                        }
                    }
                    let updated_track = track.clone();
                    let el1 = event_loop.clone();
                    let st1 = Arc::clone(&state);
                    let al1 = Arc::clone(&art_loader);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = el1.upgrade() {
                            w.set_track_title(updated_track.title.clone().into());
                            w.set_track_subtitle(
                                format!("{} • {}", updated_track.artist, updated_track.album)
                                    .into(),
                            );
                            load_library_into_ui(&w, &st1, &al1);
                        }
                    });
                    let _ = fetch_and_save_track_lyrics(&track, DownloadMode::ReplaceAll);
                    let el2 = event_loop.clone();
                    let st2 = Arc::clone(&state);
                    let al2 = Arc::clone(&art_loader);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = el2.upgrade() {
                            load_library_into_ui(&w, &st2, &al2);
                        }
                    });
                    Ok(())
                })();
            });
        });
    }
    {
        let weak = window.as_weak();
        window.on_ignore_current_identification(move || {
            if let Some(w) = weak.upgrade() {
                w.set_lyrics_has_identification_suggestion(false);
            }
        });
    }
}

pub(crate) fn wire_track_identification(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    audio: &Arc<Mutex<RodioAudioEngine>>,
    art_loader: &Arc<ArtLoader>,
) {
    wire_identify_track_actions(window, app_state, audio);
    wire_accept_and_ignore_identification(window, app_state, audio, art_loader);
}

pub(crate) fn wire_downloads(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    audio: &Arc<Mutex<RodioAudioEngine>>,
    art_loader: &Arc<ArtLoader>,
    job_ctrl: &Arc<Mutex<Option<ActiveBatchJob>>>,
    lyric_state: &Arc<Mutex<Vec<LrcLine>>>,
) {
    wire_batch_dialog(window, app_state, art_loader, job_ctrl);
    wire_single_track_downloads(window, app_state, audio, art_loader, lyric_state);
    wire_track_identification(window, app_state, audio, art_loader);
}
