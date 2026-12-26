use crate::downloads::format_duration_hms;
use crate::playback::{
    crossfade_label, nearest_step_index, sleep_timer_index, sleep_timer_label, speed_label,
    CROSSFADE_STEPS, SPEED_STEPS,
};
use crate::MainWindow;
use lyrics_core::{
    app_data_dir, provider_quota_snapshots, save_settings, AppSettings, LyricsStatus, ProviderName,
    ProviderQuotaSnapshot,
};
use slint::{ComponentHandle, Timer, TimerMode};
use std::thread;
use std::time::Duration;

// ---------------------------------------------------------------------------
// Updates and links
// ---------------------------------------------------------------------------

pub(crate) const REPOSITORY_URL: &str = "https://github.com/Sandeep2062/Synced-Lyrics-GUI";
pub(crate) const LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/Sandeep2062/Synced-Lyrics-GUI/releases/latest";

/// One line describing whether a newer release exists. Never fails: an offline
/// machine or a repository with no releases yet gets a sentence, not an error.
pub(crate) fn latest_release_status() -> String {
    let current = env!("CARGO_PKG_VERSION");
    let client = match reqwest::blocking::Client::builder()
        .user_agent(concat!("SyncedLyrics/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(10))
        .build()
    {
        Ok(client) => client,
        Err(e) => return format!("Could not check for updates: {e}"),
    };

    let response = match client.get(LATEST_RELEASE_API).send() {
        Ok(response) => response,
        Err(e) => return format!("Could not reach GitHub: {e}"),
    };
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return "No releases published yet".to_string();
    }
    if !response.status().is_success() {
        return format!("GitHub returned {} — try again later", response.status());
    }

    let body: serde_json::Value = match response.json() {
        Ok(body) => body,
        Err(e) => return format!("Unexpected reply from GitHub: {e}"),
    };
    let Some(tag) = body.get("tag_name").and_then(|tag| tag.as_str()) else {
        return "No releases published yet".to_string();
    };

    if version_is_newer(tag.trim_start_matches(['v', 'V']), current) {
        format!("Version {tag} is available")
    } else {
        format!("Up to date (v{current})")
    }
}

/// Dotted-numeric comparison. Anything it cannot parse (a pre-release suffix,
/// say) counts as "not newer", so it can never nag about a tag it does not
/// understand.
pub(crate) fn version_is_newer(candidate: &str, current: &str) -> bool {
    fn numbers(version: &str) -> Option<Vec<u32>> {
        version
            .split('.')
            .map(|part| part.trim().parse().ok())
            .collect()
    }
    let (Some(candidate), Some(current)) = (numbers(candidate), numbers(current)) else {
        return false;
    };
    for index in 0..candidate.len().max(current.len()) {
        let new = candidate.get(index).copied().unwrap_or(0);
        let old = current.get(index).copied().unwrap_or(0);
        if new != old {
            return new > old;
        }
    }
    false
}

/// Hands `url` to the desktop's default browser. `std` has no "open a link",
/// but every platform has a one-liner for it.
pub(crate) fn open_in_browser(url: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut command = std::process::Command::new("cmd");
        command.args(["/C", "start", "", url]);
        command
    };
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = std::process::Command::new("open");
        command.arg(url);
        command
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = {
        let mut command = std::process::Command::new("xdg-open");
        command.arg(url);
        command
    };

    command
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Last `max_lines` lines of a text log file (lossy UTF-8), empty when the
/// file does not exist or cannot be read.
pub(crate) fn tail_lines(path: &std::path::Path, max_lines: usize) -> Vec<String> {
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].iter().map(|line| line.to_string()).collect()
}

/// A support diagnostics report: versions, library health, provider toggles
/// and quotas, and log tails. It deliberately contains file paths and log
/// lines (the user copies it themselves) but never credential values —
/// API keys live in the OS keyring and are reported only as configured or not.
pub(crate) fn build_diagnostics_report() -> String {
    let mut out = String::new();
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    out.push_str("Synced Lyrics GUI diagnostics\n");
    out.push_str(&format!("Version: {}\n", env!("CARGO_PKG_VERSION")));
    out.push_str(&format!("Generated (unix): {now_secs}\n"));

    let data_dir = app_data_dir().unwrap_or_else(|_| std::path::PathBuf::from("<unknown>"));
    out.push_str(&format!("App data dir: {}\n", data_dir.display()));

    match crate::library_model::open_database() {
        Ok(db) => {
            let integrity = db
                .integrity_check()
                .unwrap_or_else(|e| format!("error: {e}"));
            out.push_str(&format!("Database integrity: {integrity}\n"));
            match db.tracks() {
                Ok(tracks) => {
                    let count =
                        |status: LyricsStatus| tracks.iter().filter(|t| t.status == status).count();
                    out.push_str(&format!(
                        "Tracks: total {} · synced {} · plain {} · missing {} · suspicious {}\n",
                        tracks.len(),
                        count(LyricsStatus::Synced),
                        count(LyricsStatus::Plain),
                        count(LyricsStatus::Missing),
                        count(LyricsStatus::Suspicious),
                    ));
                }
                Err(error) => out.push_str(&format!("Tracks: error reading ({error})\n")),
            }
            match db.directories() {
                Ok(dirs) => {
                    out.push_str(&format!("Library folders ({}):\n", dirs.len()));
                    for dir in dirs.iter().take(50) {
                        out.push_str(&format!("  {dir}\n"));
                    }
                    if dirs.len() > 50 {
                        out.push_str(&format!("  … and {} more\n", dirs.len() - 50));
                    }
                }
                Err(error) => out.push_str(&format!("Library folders: error ({error})\n")),
            }
        }
        Err(error) => out.push_str(&format!("Database: error opening ({error})\n")),
    }

    let settings = lyrics_core::load_settings().unwrap_or_default();
    let enabled: Vec<&str> = [
        (settings.lrclib_enabled, "LRCLib"),
        (settings.musixmatch_enabled, "Musixmatch"),
        (settings.netease_enabled, "NetEase"),
        (settings.megalobiz_enabled, "Megalobiz"),
        (settings.genius_enabled, "Genius"),
        (settings.lrcmux_enabled, "LRCmux"),
        (settings.betterlyrics_enabled, "BetterLyrics"),
        (settings.amll_enabled, "AMLL"),
        (settings.unison_enabled, "Unison"),
        (settings.qqmusic_enabled, "QQ Music"),
    ]
    .into_iter()
    .filter(|(on, _)| *on)
    .map(|(_, label)| label)
    .collect();
    out.push_str(&format!("Providers enabled: {}\n", enabled.join(", ")));
    out.push_str(&format!(
        "Musixmatch key configured: {} · Genius token configured: {} · AcoustID key configured: {} · Discogs token configured: {} · Last.fm key configured: {} · Spotify credentials configured: {}\n",
        !settings.musixmatch_api_key.trim().is_empty(),
        !settings.genius_api_token.trim().is_empty(),
        !settings.acoustid_api_key.trim().is_empty(),
        !settings.discogs_token.trim().is_empty(),
        !settings.lastfm_api_key.trim().is_empty(),
        !settings.spotify_client_id.trim().is_empty()
            && !settings.spotify_client_secret.trim().is_empty(),
    ));
    out.push_str(&format!(
        "Prefer word-sync: {} · Lyrics cache period (retry_days): {} · Backup before overwrite: {} · Embed in tags: {} · Scan on startup: {}\n",
        settings.prefer_word_sync,
        settings.retry_days,
        settings.backup_lyrics_before_overwrite,
        settings.embed_lyrics_in_tags,
        settings.scan_on_startup,
    ));
    out.push_str("Provider quotas:\n");
    for snapshot in provider_quota_snapshots() {
        out.push_str(&format!(
            "  {}: {}/min · {}/day used · {} remaining/min{}\n",
            snapshot.provider.label(),
            snapshot.requests_per_minute(),
            snapshot.daily_used(),
            snapshot.minute_remaining(),
            snapshot
                .cooldown_seconds()
                .map(|secs| format!(" · cooldown {secs}s"))
                .unwrap_or_default(),
        ));
    }

    for (label, file) in [("app.log", "app.log"), ("panic.log", "panic.log")] {
        let path = data_dir.join(file);
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        out.push_str(&format!(
            "\n--- {label} ({} bytes, last 120 lines) ---\n",
            size
        ));
        for line in tail_lines(&path, 120) {
            out.push_str(&line);
            out.push('\n');
        }
    }
    out
}

/// Writes a timestamped single-file backup of the library database into
/// `<data dir>/backups/` and returns its path.
/// Current cover-cache footprint as `(files, bytes)` for the status line.
pub(crate) fn cover_cache_stats() -> (usize, u64) {
    lyrics_core::ThumbnailStore::default_location()
        .map(|store| store.cache_stats())
        .unwrap_or((0, 0))
}

/// Delete stale cover-thumbnail entries (re-tagged/deleted files),
/// keeping exactly the current library's entries. Returns the status
/// sentence for the Settings data row.
pub(crate) fn prune_cover_cache_now() -> String {
    let Some(store) = lyrics_core::ThumbnailStore::default_location() else {
        return "Cover cache unavailable.".to_string();
    };
    let (before_files, before_bytes) = store.cache_stats();
    let db = match crate::library_model::open_database() {
        Ok(db) => db,
        Err(error) => return format!("Could not open library: {error}"),
    };
    let tracks = db.tracks().unwrap_or_default();
    let keep: std::collections::HashSet<String> = tracks
        .iter()
        .map(|track| {
            let stamp = lyrics_core::artwork_stamp(
                std::path::Path::new(&track.audio_path),
                crate::art_loader::art_stamp(track),
            );
            store.entry_filename(&track.audio_path, stamp)
        })
        .collect();
    let (removed, freed) = store.prune_except(&keep);
    format!(
        "Cover cache: kept {} entr{} · pruned {} stale ({}) · now {} ({})",
        keep.len(),
        if keep.len() == 1 { "y" } else { "ies" },
        removed,
        lyrics_core::format_size(freed),
        before_files - removed,
        lyrics_core::format_size(before_bytes - freed),
    )
}

/// Delete everything that is safe to lose from the app data directory so the
/// disk does not fill up: stale cover thumbnails, stale waveform envelopes,
/// expired lyrics-cache rows, and old library backups (newest 3 kept).
/// Nothing in the music library itself is touched. Returns the status
/// sentence for the Settings data row.
pub(crate) fn clean_cache_now() -> String {
    let db = match crate::library_model::open_database() {
        Ok(db) => db,
        Err(error) => return format!("Could not open library: {error}"),
    };
    let tracks = db.tracks().unwrap_or_default();
    let mut freed_total = 0u64;
    let mut parts: Vec<String> = Vec::new();

    // 1. Cover thumbnails — keep exactly the current library's entries.
    if let Some(store) = lyrics_core::ThumbnailStore::default_location() {
        let keep: std::collections::HashSet<String> = tracks
            .iter()
            .map(|track| {
                let stamp = lyrics_core::artwork_stamp(
                    std::path::Path::new(&track.audio_path),
                    crate::art_loader::art_stamp(track),
                );
                store.entry_filename(&track.audio_path, stamp)
            })
            .collect();
        let (removed, freed) = store.prune_except(&keep);
        freed_total += freed;
        parts.push(format!(
            "covers: {} stale ({})",
            removed,
            lyrics_core::format_size(freed)
        ));
    }

    // 2. Waveform envelopes — keyed by (path, mtime), same keep-set idea.
    if let Some(store) = lyrics_core::WaveformStore::default_location() {
        let keep: std::collections::HashSet<String> = tracks
            .iter()
            .map(|track| {
                let stamp = track.mtime.unwrap_or(0.0) as u64;
                store.entry_filename(&track.audio_path, stamp)
            })
            .collect();
        let (removed, freed) = store.prune_except(&keep);
        freed_total += freed;
        parts.push(format!(
            "waveforms: {} stale ({})",
            removed,
            lyrics_core::format_size(freed)
        ));
    }

    // 3. Expired lyrics-cache rows inside the database.
    match db.purge_expired_lyrics_cache() {
        Ok(removed) => parts.push(format!("lyrics cache: {removed} expired row(s)")),
        Err(error) => parts.push(format!("lyrics cache: could not purge ({error})")),
    }

    // 4. Old library backups — keep the newest 3.
    if let Ok(data_dir) = app_data_dir() {
        let backups = data_dir.join("backups");
        if let Ok(entries) = std::fs::read_dir(&backups) {
            let mut files: Vec<(std::time::SystemTime, u64, std::path::PathBuf)> = entries
                .flatten()
                .filter_map(|entry| {
                    let path = entry.path();
                    if !path.is_file() {
                        return None;
                    }
                    let meta = entry.metadata().ok()?;
                    Some((meta.modified().ok()?, meta.len(), path))
                })
                .collect();
            files.sort_by_key(|a| std::cmp::Reverse(a.0));
            let mut removed = 0usize;
            let mut freed = 0u64;
            for (_, size, path) in files.into_iter().skip(3) {
                if std::fs::remove_file(&path).is_ok() {
                    removed += 1;
                    freed += size;
                }
            }
            freed_total += freed;
            parts.push(format!(
                "backups: {removed} old ({})",
                lyrics_core::format_size(freed)
            ));
        }
    }

    // 5. Cached MusicBrainz search/release replies — safe to refetch.
    if lyrics_core::clear_musicbrainz_cache() {
        parts.push("musicbrainz cache: cleared".to_string());
    }

    format!(
        "Cache cleaned — freed {} · {}",
        lyrics_core::format_size(freed_total),
        parts.join(" · ")
    )
}

pub(crate) fn backup_library_now() -> Result<std::path::PathBuf, String> {
    let data_dir = app_data_dir().map_err(|e| e.to_string())?;
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let destination = data_dir
        .join("backups")
        .join(format!("library-{secs}.sqlite3"));
    let db = crate::library_model::open_database()?;
    db.backup_to(&destination).map_err(|e| e.to_string())?;
    Ok(destination)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// One-line summary of the catalogs the missing-track search will try with
/// the current settings (keyless sources plus any configured token-gated one).
pub(crate) fn album_catalog_status_text(settings: &AppSettings) -> String {
    let credentials = lyrics_core::AlbumSourceCredentials::from_settings(settings);
    format!(
        "Missing-track catalogs: {}",
        lyrics_core::active_album_source_labels(&credentials).join(", ")
    )
}

/// Human summary of the credential checks, one line per configured key, plus
/// whether any check failed.
pub(crate) fn format_album_source_checks(
    checks: &[lyrics_core::AlbumSourceCheck],
) -> (String, bool) {
    if checks.is_empty() {
        return (
            "Key check: no optional keys configured — keyless catalogs active.".to_string(),
            false,
        );
    }
    let mut lines = Vec::with_capacity(checks.len() + 1);
    lines.push("Key check:".to_string());
    let mut has_errors = false;
    for check in checks {
        if check.ok {
            lines.push(format!("✓ {}: {}", check.source, check.message));
        } else {
            has_errors = true;
            lines.push(format!("✗ {}: {}", check.source, check.message));
        }
    }
    (lines.join("\n"), has_errors)
}

pub(crate) fn apply_settings_to_ui(window: &MainWindow, settings: &AppSettings) {
    window.set_app_version(env!("CARGO_PKG_VERSION").into());
    window.set_settings_album_catalog_status(album_catalog_status_text(settings).into());
    window.set_settings_enable_lrclib(settings.lrclib_enabled);
    window.set_settings_enable_musixmatch(settings.musixmatch_enabled);
    window.set_settings_musixmatch_key(settings.musixmatch_api_key.clone().into());
    window.set_settings_acoustid_key(settings.acoustid_api_key.clone().into());
    window.set_settings_discogs_token(settings.discogs_token.clone().into());
    window.set_settings_lastfm_key(settings.lastfm_api_key.clone().into());
    window.set_settings_spotify_client_id(settings.spotify_client_id.clone().into());
    window.set_settings_spotify_client_secret(settings.spotify_client_secret.clone().into());
    window.set_settings_enable_netease(settings.netease_enabled);
    window.set_settings_enable_megalobiz(settings.megalobiz_enabled);
    window.set_settings_enable_genius(settings.genius_enabled);
    window.set_settings_enable_lrcmux(settings.lrcmux_enabled);
    window.set_settings_enable_betterlyrics(settings.betterlyrics_enabled);
    window.set_settings_enable_amll(settings.amll_enabled);
    window.set_settings_enable_unison(settings.unison_enabled);
    window.set_settings_enable_qqmusic(settings.qqmusic_enabled);
    window.set_settings_genius_token(settings.genius_api_token.clone().into());
    window.set_settings_lrclib_url(settings.lrclib_base_url.clone().into());
    window.set_settings_request_interval(settings.request_interval_secs as f32);
    window.set_volume(settings.volume);
    window.set_is_muted(settings.muted);
    let cache_idx = match settings.retry_days {
        0..=7 => 0,
        8..=14 => 1,
        15..=30 => 2,
        _ => 3,
    };
    window.set_settings_cache_period_idx(cache_idx);
    window.set_settings_scan_on_startup(settings.scan_on_startup);
    window.set_settings_tray_enabled(settings.tray_enabled);
    window.set_settings_close_to_tray(settings.close_to_tray);
    window.set_settings_minimize_to_tray(settings.minimize_to_tray);
    window.set_settings_backup_before_overwrite(settings.backup_lyrics_before_overwrite);
    window.set_is_dark(settings.is_dark);
    window.set_settings_embed_lyrics_in_tags(settings.embed_lyrics_in_tags);
    window.set_repeat_mode(i32::from(settings.repeat_mode.min(2)));
    window.set_shuffle_enabled(settings.shuffle_enabled);
    let speed_index = nearest_step_index(&SPEED_STEPS, settings.playback_speed);
    window.set_playback_speed_index(speed_index);
    window.set_playback_speed(SPEED_STEPS[speed_index as usize]);
    window.set_playback_speed_label(speed_label(SPEED_STEPS[speed_index as usize]).into());
    let crossfade_index = nearest_step_index(&CROSSFADE_STEPS, settings.crossfade_secs);
    window.set_crossfade_index(crossfade_index);
    window.set_crossfade_secs(CROSSFADE_STEPS[crossfade_index as usize]);
    window.set_crossfade_label(crossfade_label(CROSSFADE_STEPS[crossfade_index as usize]).into());
    window.set_settings_prefer_word_sync(settings.prefer_word_sync);
    window.set_settings_replay_gain(settings.replay_gain_enabled);
    window.set_settings_measure_loudness_on_scan(settings.measure_loudness_on_scan);
    window.set_settings_write_replaygain_tags(settings.write_replaygain_tags);
    window.set_settings_watch_auto_lyrics(settings.watch_auto_lyrics);
    window.set_settings_watch_auto_covers(settings.watch_auto_covers);
    window.set_settings_watch_auto_loudness(settings.watch_auto_loudness);
    window.set_settings_inbox_dir(settings.inbox_dir.clone().into());
    window.set_show_translation(settings.show_translation);
    window.set_settings_translation_lang(settings.translation_lang.clone().into());
    let sleep_index = sleep_timer_index(settings.sleep_timer_mins);
    window.set_sleep_timer_index(sleep_index);
    window.set_sleep_timer_mins(settings.sleep_timer_mins);
    window.set_sleep_timer_label(sleep_timer_label(settings.sleep_timer_mins).into());
    window.set_radio_mode(settings.radio_mode);
    let (cache_files, cache_bytes) = cover_cache_stats();
    window.set_settings_data_status(
        format!(
            "Cover cache: {} files ({})",
            cache_files,
            lyrics_core::format_size(cache_bytes)
        )
        .into(),
    );
    refresh_provider_quotas(window);
}

// ---------------------------------------------------------------------------
// Provider quota
// ---------------------------------------------------------------------------

/// Groups thousands with commas so a daily cap reads as `1,000` not `1000`.
pub(crate) fn format_thousands(value: u32) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// The two display strings for one provider's quota, plus whether it is
/// currently unable to serve requests (cooldown or exhausted daily budget).
///
/// Kept pure so the wording can be unit-tested without a UI or a live limiter.
pub(crate) fn format_provider_quota_texts(
    snapshot: &ProviderQuotaSnapshot,
) -> (String, String, bool) {
    let limit_text = if snapshot.requests_per_day() == 0 {
        format!(
            "Limit: {}/min · Unlimited/day",
            snapshot.requests_per_minute()
        )
    } else {
        format!(
            "Limit: {}/min · {}/day",
            snapshot.requests_per_minute(),
            format_thousands(snapshot.requests_per_day())
        )
    };

    if snapshot.daily_limit_exhausted() {
        // Prefer the armed cooldown (the provider's own Retry-After) but fall
        // back to the daily window so the countdown is never blank.
        let seconds = snapshot
            .cooldown_seconds()
            .unwrap_or_else(|| snapshot.daily_reset_seconds());
        let remaining = format!(
            "Daily limit reached — resets in {}",
            format_duration_hms(seconds)
        );
        return (limit_text, remaining, true);
    }

    if let Some(seconds) = snapshot.cooldown_seconds().filter(|&s| s > 0) {
        let remaining = format!("Rate limited — resumes in {seconds}s");
        return (limit_text, remaining, true);
    }

    let remaining = match snapshot.daily_remaining() {
        Some(daily) => format!(
            "Remaining: {}/min · {}/day",
            snapshot.minute_remaining(),
            format_thousands(daily)
        ),
        None => format!("Remaining: {}/min", snapshot.minute_remaining()),
    };
    (limit_text, remaining, false)
}

/// Pushes every provider's live rate limit and remaining quota into the window.
pub(crate) fn refresh_provider_quotas(window: &MainWindow) {
    // "Chosen" download counts (batch history) only feed the Settings cards;
    // skip the DB read entirely on the once-a-second dialog refresh paths.
    let chosen: std::collections::HashMap<String, i64> = if window.get_active_tab() == 4 {
        crate::library_model::open_database()
            .and_then(|db| db.provider_download_counts().map_err(|e| e.to_string()))
            .unwrap_or_default()
    } else {
        std::collections::HashMap::new()
    };
    for snapshot in provider_quota_snapshots() {
        let (limit_text, remaining_text, exhausted) = format_provider_quota_texts(&snapshot);
        match snapshot.provider {
            ProviderName::Lrclib => {
                window.set_quota_lrclib_limit(limit_text.into());
                window.set_quota_lrclib_remaining(remaining_text.into());
                window.set_quota_lrclib_exhausted(exhausted);
                window.set_quota_lrclib_chosen(
                    format!("Chosen {}x", chosen.get("LRCLib").copied().unwrap_or(0)).into(),
                );
            }
            ProviderName::Musixmatch => {
                window.set_quota_musixmatch_limit(limit_text.into());
                window.set_quota_musixmatch_remaining(remaining_text.into());
                window.set_quota_musixmatch_exhausted(exhausted);
                window.set_quota_musixmatch_chosen(
                    format!("Chosen {}x", chosen.get("Musixmatch").copied().unwrap_or(0)).into(),
                );
            }
            ProviderName::Netease => {
                window.set_quota_netease_limit(limit_text.into());
                window.set_quota_netease_remaining(remaining_text.into());
                window.set_quota_netease_exhausted(exhausted);
                window.set_quota_netease_chosen(
                    format!("Chosen {}x", chosen.get("NetEase").copied().unwrap_or(0)).into(),
                );
            }
            ProviderName::Megalobiz => {
                window.set_quota_megalobiz_limit(limit_text.into());
                window.set_quota_megalobiz_remaining(remaining_text.into());
                window.set_quota_megalobiz_exhausted(exhausted);
                window.set_quota_megalobiz_chosen(
                    format!("Chosen {}x", chosen.get("Megalobiz").copied().unwrap_or(0)).into(),
                );
            }
            ProviderName::Genius => {
                window.set_quota_genius_limit(limit_text.into());
                window.set_quota_genius_remaining(remaining_text.into());
                window.set_quota_genius_exhausted(exhausted);
                window.set_quota_genius_chosen(
                    format!("Chosen {}x", chosen.get("Genius").copied().unwrap_or(0)).into(),
                );
            }
            ProviderName::Lrcmux => {
                window.set_quota_lrcmux_limit(limit_text.into());
                window.set_quota_lrcmux_remaining(remaining_text.into());
                window.set_quota_lrcmux_exhausted(exhausted);
                window.set_quota_lrcmux_chosen(
                    format!("Chosen {}x", chosen.get("LRCmux").copied().unwrap_or(0)).into(),
                );
            }
            ProviderName::BetterLyrics => {
                window.set_quota_betterlyrics_limit(limit_text.into());
                window.set_quota_betterlyrics_remaining(remaining_text.into());
                window.set_quota_betterlyrics_exhausted(exhausted);
                window.set_quota_betterlyrics_chosen(
                    format!(
                        "Chosen {}x",
                        chosen.get("BetterLyrics").copied().unwrap_or(0)
                    )
                    .into(),
                );
            }
            ProviderName::Amll => {
                window.set_quota_amll_limit(limit_text.into());
                window.set_quota_amll_remaining(remaining_text.into());
                window.set_quota_amll_exhausted(exhausted);
                window.set_quota_amll_chosen(
                    format!("Chosen {}x", chosen.get("AMLL").copied().unwrap_or(0)).into(),
                );
            }
            ProviderName::Unison => {
                window.set_quota_unison_limit(limit_text.into());
                window.set_quota_unison_remaining(remaining_text.into());
                window.set_quota_unison_exhausted(exhausted);
                window.set_quota_unison_chosen(
                    format!("Chosen {}x", chosen.get("Unison").copied().unwrap_or(0)).into(),
                );
            }
            ProviderName::QqMusic => {
                window.set_quota_qqmusic_limit(limit_text.into());
                window.set_quota_qqmusic_remaining(remaining_text.into());
                window.set_quota_qqmusic_exhausted(exhausted);
                window.set_quota_qqmusic_chosen(
                    format!("Chosen {}x", chosen.get("QQ Music").copied().unwrap_or(0)).into(),
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Wiring
// ---------------------------------------------------------------------------

// The quota ticker lives for the process lifetime. Holding it in a thread-local
// keeps it alive without leaking and without changing `wire_settings_and_updates`
// into a timer-returning function (which would churn every call site).
thread_local! {
    static QUOTA_TIMER: std::cell::RefCell<Option<Timer>> = const { std::cell::RefCell::new(None) };
}

/// Starts the once-a-second quota refresh, but only while a view that shows the
/// quota (Settings, or either download/chooser overlay) is on screen.
fn start_quota_timer(window: &MainWindow) {
    let weak = window.as_weak();
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
        let Some(w) = weak.upgrade() else { return };
        if w.get_active_tab() == 4 || w.get_batch_download_open() || w.get_chooser_open() {
            refresh_provider_quotas(&w);
        }
    });
    QUOTA_TIMER.with(|slot| {
        *slot.borrow_mut() = Some(timer);
    });
}

/// True when `platform` names a provider that the just-saved settings
/// leave unusable (toggled off, or Musixmatch without its API key).
fn platform_now_disabled(platform: &str, settings: &AppSettings) -> bool {
    match platform {
        "lrclib" => !settings.lrclib_enabled,
        "musixmatch" => {
            !(settings.musixmatch_enabled && !settings.musixmatch_api_key.trim().is_empty())
        }
        "netease" => !settings.netease_enabled,
        "megalobiz" => !settings.megalobiz_enabled,
        "genius" => !settings.genius_enabled,
        "lrcmux" => !settings.lrcmux_enabled,
        "betterlyrics" => !settings.betterlyrics_enabled,
        "amll" => !settings.amll_enabled,
        "unison" => !settings.unison_enabled,
        "qqmusic" => !settings.qqmusic_enabled,
        _ => false,
    }
}

pub(crate) fn wire_settings_and_updates(window: &MainWindow) {
    start_quota_timer(window);
    {
        let weak = window.as_weak();
        window.on_save_settings(move || {
            let Some(w) = weak.upgrade() else { return };
            let settings = AppSettings {
                lrclib_enabled: w.get_settings_enable_lrclib(),
                musixmatch_enabled: w.get_settings_enable_musixmatch(),
                musixmatch_api_key: w.get_settings_musixmatch_key().to_string(),
                netease_enabled: w.get_settings_enable_netease(),
                megalobiz_enabled: w.get_settings_enable_megalobiz(),
                genius_enabled: w.get_settings_enable_genius(),
                lrcmux_enabled: w.get_settings_enable_lrcmux(),
                betterlyrics_enabled: w.get_settings_enable_betterlyrics(),
                amll_enabled: w.get_settings_enable_amll(),
                unison_enabled: w.get_settings_enable_unison(),
                qqmusic_enabled: w.get_settings_enable_qqmusic(),
                genius_api_token: w.get_settings_genius_token().to_string(),
                acoustid_api_key: w.get_settings_acoustid_key().to_string(),
                discogs_token: w.get_settings_discogs_token().to_string(),
                lastfm_api_key: w.get_settings_lastfm_key().to_string(),
                spotify_client_id: w.get_settings_spotify_client_id().to_string(),
                spotify_client_secret: w.get_settings_spotify_client_secret().to_string(),
                lrclib_base_url: w.get_settings_lrclib_url().to_string(),
                request_interval_secs: w.get_settings_request_interval() as f64,
                retry_days: match w.get_settings_cache_period_idx() {
                    0 => 7,
                    1 => 14,
                    2 => 30,
                    _ => 0,
                },
                volume: w.get_volume(),
                muted: w.get_is_muted(),
                window_width: 1280,
                window_height: 820,
                scan_on_startup: w.get_settings_scan_on_startup(),
                tray_enabled: w.get_settings_tray_enabled(),
                close_to_tray: w.get_settings_close_to_tray(),
                minimize_to_tray: w.get_settings_minimize_to_tray(),
                backup_lyrics_before_overwrite: w.get_settings_backup_before_overwrite(),
                is_dark: w.get_is_dark(),
                embed_lyrics_in_tags: w.get_settings_embed_lyrics_in_tags(),
                repeat_mode: w.get_repeat_mode().clamp(0, 2) as u8,
                shuffle_enabled: w.get_shuffle_enabled(),
                playback_speed: w.get_playback_speed(),
                crossfade_secs: w.get_crossfade_secs(),
                prefer_word_sync: w.get_settings_prefer_word_sync(),
                sleep_timer_mins: w.get_sleep_timer_mins(),
                replay_gain_enabled: w.get_settings_replay_gain(),
                measure_loudness_on_scan: w.get_settings_measure_loudness_on_scan(),
                write_replaygain_tags: w.get_settings_write_replaygain_tags(),
                watch_auto_lyrics: w.get_settings_watch_auto_lyrics(),
                watch_auto_covers: w.get_settings_watch_auto_covers(),
                watch_auto_loudness: w.get_settings_watch_auto_loudness(),
                inbox_dir: w.get_settings_inbox_dir().to_string(),
                radio_mode: w.get_radio_mode(),
                show_translation: w.get_show_translation(),
                translation_lang: {
                    let lang = w.get_settings_translation_lang().to_string();
                    let lang = lang.trim().to_string();
                    if lang.is_empty() {
                        "es".to_string()
                    } else {
                        lang
                    }
                },
            };
            let status = match save_settings(&settings) {
                Ok(()) => "Saved".to_string(),
                Err(e) => format!("Could not save: {e}"),
            };
            if status == "Saved" {
                crate::tray::apply_settings(
                    settings.tray_enabled,
                    settings.close_to_tray,
                    settings.minimize_to_tray,
                );
                w.set_settings_album_catalog_status(album_catalog_status_text(&settings).into());
                // Validate every configured key with a lightweight API call so
                // a wrong/expired key (or a Spotify account without Premium)
                // is reported right away instead of failing silently later.
                let credentials = lyrics_core::AlbumSourceCredentials::from_settings(&settings);
                w.set_settings_key_check_has_errors(false);
                w.set_settings_key_check_status("Checking API keys…".into());
                let weak_check = w.as_weak();
                thread::spawn(move || {
                    let checks = lyrics_core::validate_album_source_credentials(&credentials);
                    let (text, has_errors) = format_album_source_checks(&checks);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = weak_check.upgrade() {
                            w.set_settings_key_check_status(text.into());
                            w.set_settings_key_check_has_errors(has_errors);
                        }
                    });
                });
            }
            // A platform the user just turned off (or whose key was
            // cleared) must not stay selected: fall back to All Enabled
            // instead of erroring on the next targeted search.
            if platform_now_disabled(w.get_track_search_platform().as_str(), &settings) {
                w.set_track_search_platform("all".into());
            }
            if platform_now_disabled(w.get_chooser_selected_platform().as_str(), &settings) {
                w.set_chooser_selected_platform("all".into());
            }
            if platform_now_disabled(w.get_batch_selected_provider().as_str(), &settings) {
                w.set_batch_selected_provider("all".into());
            }
            w.set_settings_status(status.into());
            refresh_provider_quotas(&w);
            let weak = w.as_weak();
            Timer::single_shot(Duration::from_secs(2), move || {
                if let Some(w) = weak.upgrade() {
                    w.set_settings_status("".into());
                }
            });
        });
    }
    {
        window.on_open_github(move || {
            if let Err(e) = open_in_browser(REPOSITORY_URL) {
                crate::applog_warn!("Could not open {REPOSITORY_URL}: {e}");
            }
        });
    }
    {
        window.on_open_data_folder(move || match app_data_dir() {
            Ok(dir) => {
                if let Err(e) = open_in_browser(&dir.to_string_lossy()) {
                    crate::applog_warn!("Could not open data folder {}: {e}", dir.display());
                }
            }
            Err(e) => crate::applog_warn!("Could not locate data folder: {e}"),
        });
    }
    {
        // "How to get it" links in Settings: only web URLs are ever handed to
        // the browser, never local paths or other schemes.
        window.on_open_url(move |url| {
            let url = url.to_string();
            if !(url.starts_with("https://") || url.starts_with("http://")) {
                crate::applog_warn!("Refusing to open non-web URL: {url}");
                return;
            }
            if let Err(e) = open_in_browser(&url) {
                crate::applog_warn!("Could not open {url}: {e}");
            }
        });
    }
    {
        // "Copy link" in Settings: copies the provider URL so it can be
        // pasted into a browser even when clicking the link is not possible.
        let weak = window.as_weak();
        window.on_copy_url(move |url| {
            let url = url.to_string();
            if !(url.starts_with("https://") || url.starts_with("http://")) {
                crate::applog_warn!("Refusing to copy non-web URL: {url}");
                return;
            }
            if let Err(error) =
                arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(url))
            {
                crate::applog_warn!("Could not copy link: {error}");
                if let Some(w) = weak.upgrade() {
                    w.set_settings_status("Could not copy link (clipboard unavailable)".into());
                }
            }
        });
    }
    {
        let weak = window.as_weak();
        window.on_copy_diagnostics(move || {
            let Some(w) = weak.upgrade() else { return };
            let report = build_diagnostics_report();
            match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(report)) {
                Ok(()) => w.set_settings_data_status(
                    "Diagnostics copied — includes file paths and log tails, no API keys".into(),
                ),
                Err(error) => {
                    crate::applog_warn!("Could not copy diagnostics: {error}");
                    w.set_settings_data_status(
                        "Could not copy diagnostics (clipboard unavailable)".into(),
                    );
                }
            }
        });
    }
    {
        let weak = window.as_weak();
        window.on_backup_library(move || {
            let Some(w) = weak.upgrade() else { return };
            match backup_library_now() {
                Ok(path) => {
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    w.set_settings_data_status(
                        format!("Library backup saved to backups/{name}").into(),
                    );
                }
                Err(error) => {
                    crate::applog_error!("Library backup failed: {error}");
                    w.set_settings_data_status(format!("Backup failed: {error}").into());
                }
            }
        });
    }
    {
        // Cover-thumbnail cache prune: entries are keyed by
        // (path, stamp) and never evicted automatically, so re-tags and
        // deletions leave stale files behind. Keep exactly the current
        // library's entries; report what was freed.
        let weak = window.as_weak();
        window.on_prune_cover_cache(move || {
            let Some(w) = weak.upgrade() else { return };
            w.set_settings_data_status("Pruning cover cache…".into());
            let weak = w.as_weak();
            thread::spawn(move || {
                let result = prune_cover_cache_now();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = weak.upgrade() {
                        w.set_settings_data_status(result.into());
                    }
                });
            });
        });
    }
    {
        // Full cache cleanup: covers, waveforms, expired lyrics-cache rows and
        // old backups. Never touches the music library.
        let weak = window.as_weak();
        window.on_clean_cache(move || {
            let Some(w) = weak.upgrade() else { return };
            w.set_settings_data_status("Cleaning cache…".into());
            let weak = w.as_weak();
            thread::spawn(move || {
                let result = clean_cache_now();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = weak.upgrade() {
                        w.set_settings_data_status(result.into());
                    }
                });
            });
        });
    }
    {
        let weak = window.as_weak();
        window.on_check_updates(move || {
            let Some(w) = weak.upgrade() else { return };
            w.set_updates_checking(true);
            w.set_update_available(false);
            w.set_updates_status("Checking for updates…".into());
            let weak = w.as_weak();
            thread::spawn(move || {
                let status = latest_release_status();
                let newer = status.starts_with("Version ");
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = weak.upgrade() {
                        w.set_updates_checking(false);
                        w.set_update_available(newer);
                        w.set_updates_status(status.into());
                    }
                });
            });
        });
    }
    {
        let weak = window.as_weak();
        window.on_install_update(move || {
            let Some(w) = weak.upgrade() else { return };
            if w.get_update_installing() {
                return;
            }
            w.set_update_installing(true);
            w.set_updates_status("Starting download…".into());
            let weak = w.as_weak();
            thread::spawn(move || {
                let exe = match std::env::current_exe() {
                    Ok(exe) => exe,
                    Err(error) => {
                        let message = format!("Could not locate the running app: {error}");
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(w) = weak.upgrade() {
                                w.set_update_installing(false);
                                w.set_updates_status(message.into());
                            }
                        });
                        return;
                    }
                };

                let progress_weak = weak.clone();
                let (outcome, message) =
                    crate::update_install::download_and_install(&exe, |stage| {
                        use crate::update_install::UpdateStage;
                        let text = match stage {
                            UpdateStage::Downloading(done, total) if total > 0 => format!(
                                "Downloading… {:.1} / {:.1} MB",
                                done as f64 / 1_048_576.0,
                                total as f64 / 1_048_576.0
                            ),
                            UpdateStage::Downloading(done, _) => {
                                format!("Downloading… {:.1} MB", done as f64 / 1_048_576.0)
                            }
                            UpdateStage::Installing => "Installing update…".to_string(),
                            UpdateStage::Done(text) | UpdateStage::Failed(text) => text,
                        };
                        let weak = progress_weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(w) = weak.upgrade() {
                                w.set_updates_status(text.into());
                            }
                        });
                    });

                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = weak.upgrade() {
                        w.set_update_installing(false);
                        // A finished install leaves nothing to offer; a failure
                        // keeps the button so the user can retry.
                        if outcome == crate::update_install::InstallOutcome::Installed {
                            w.set_update_available(false);
                        }
                        w.set_updates_status(message.into());
                    }
                });
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lyrics_core::QuotaStatus;

    #[allow(clippy::too_many_arguments)]
    fn snapshot(
        provider: ProviderName,
        requests_per_minute: u32,
        requests_per_day: u32,
        minute_remaining: u32,
        daily_remaining: Option<u32>,
        cooldown_seconds: Option<u64>,
        daily_limit_exhausted: bool,
        daily_reset_seconds: u64,
    ) -> ProviderQuotaSnapshot {
        ProviderQuotaSnapshot {
            provider,
            status: QuotaStatus {
                requests_per_minute,
                minute_used: requests_per_minute.saturating_sub(minute_remaining),
                minute_remaining,
                requests_per_day,
                daily_used: requests_per_day.saturating_sub(daily_remaining.unwrap_or(0)),
                daily_remaining,
                cooldown_seconds,
                daily_limit_exhausted,
                daily_reset_seconds,
            },
        }
    }

    #[test]
    fn quota_texts_show_unlimited_when_there_is_no_daily_cap() {
        let snap = snapshot(ProviderName::Lrclib, 120, 0, 118, None, None, false, 0);
        let (limit, remaining, exhausted) = format_provider_quota_texts(&snap);
        assert_eq!(limit, "Limit: 120/min · Unlimited/day");
        assert_eq!(remaining, "Remaining: 118/min");
        assert!(!exhausted);
    }

    #[test]
    fn quota_texts_show_a_grouped_daily_cap_and_remainder() {
        let snap = snapshot(
            ProviderName::Megalobiz,
            30,
            1000,
            28,
            Some(994),
            None,
            false,
            0,
        );
        let (limit, remaining, exhausted) = format_provider_quota_texts(&snap);
        assert_eq!(limit, "Limit: 30/min · 1,000/day");
        assert_eq!(remaining, "Remaining: 28/min · 994/day");
        assert!(!exhausted);
    }

    #[test]
    fn quota_texts_count_down_to_the_daily_reset_when_exhausted() {
        // Exhausted with no armed cooldown falls back to the daily window.
        let snap = snapshot(
            ProviderName::Megalobiz,
            30,
            1000,
            30,
            Some(0),
            None,
            true,
            3_725,
        );
        let (limit, remaining, exhausted) = format_provider_quota_texts(&snap);
        assert_eq!(limit, "Limit: 30/min · 1,000/day");
        assert_eq!(remaining, "Daily limit reached — resets in 1:02:05");
        assert!(exhausted);

        // An armed cooldown (the provider's own Retry-After) wins over the
        // daily window when both are present.
        let with_cooldown = snapshot(
            ProviderName::Megalobiz,
            30,
            1000,
            30,
            Some(0),
            Some(90),
            true,
            3_725,
        );
        let (_, remaining, _) = format_provider_quota_texts(&with_cooldown);
        assert_eq!(remaining, "Daily limit reached — resets in 01:30");
    }

    #[test]
    fn quota_texts_prefer_the_cooldown_when_rate_limited() {
        let snap = snapshot(ProviderName::Genius, 60, 0, 55, None, Some(42), false, 0);
        let (_, remaining, exhausted) = format_provider_quota_texts(&snap);
        assert_eq!(remaining, "Rate limited — resumes in 42s");
        assert!(exhausted);
    }

    #[test]
    fn thousands_grouping_handles_every_magnitude() {
        assert_eq!(format_thousands(0), "0");
        assert_eq!(format_thousands(999), "999");
        assert_eq!(format_thousands(1_000), "1,000");
        assert_eq!(format_thousands(12_345), "12,345");
        assert_eq!(format_thousands(1_234_567), "1,234,567");
    }

    #[test]
    fn version_compare_handles_the_shapes_a_release_tag_takes() {
        assert!(version_is_newer("1.0.1", "1.0.0"));
        assert!(version_is_newer("0.2", "0.1.9"));
        assert!(version_is_newer("2.0.0", "1.9.9"));
        assert!(!version_is_newer("1.0.0", "1.0.0"));
        assert!(!version_is_newer("0.9.9", "1.0.0"));
        // A tag we cannot parse must never report a phantom update.
        assert!(!version_is_newer("1.1.0-beta.1", "1.0.0"));
        assert!(!version_is_newer("", "1.0.0"));
    }

    #[test]
    fn appearance_and_tag_defaults_match_the_settings_model() {
        // The window defaults and `AppSettings::default()` must agree, or the
        // first launch would silently drop the user's persisted appearance.
        let defaults = AppSettings::default();
        assert!(defaults.is_dark);
        assert!(!defaults.embed_lyrics_in_tags);
    }

    #[test]
    fn album_catalog_status_lists_only_configured_sources() {
        let defaults = AppSettings::default();
        assert_eq!(
            album_catalog_status_text(&defaults),
            "Missing-track catalogs: MusicBrainz, Deezer, iTunes, QQ Music, JioSaavn"
        );
        let configured = AppSettings {
            discogs_token: "d".to_string(),
            lastfm_api_key: "l".to_string(),
            spotify_client_id: "id".to_string(),
            spotify_client_secret: "secret".to_string(),
            ..AppSettings::default()
        };
        assert_eq!(
            album_catalog_status_text(&configured),
            "Missing-track catalogs: MusicBrainz, Deezer, iTunes, QQ Music, JioSaavn, Discogs, Last.fm, Spotify"
        );
    }

    #[test]
    fn album_source_checks_format_ok_and_failed_lines() {
        let (text, has_errors) = format_album_source_checks(&[]);
        assert!(!has_errors);
        assert!(text.contains("no optional keys configured"));

        let checks = vec![
            lyrics_core::AlbumSourceCheck {
                source: "Genius",
                ok: true,
                message: "verified".to_string(),
            },
            lyrics_core::AlbumSourceCheck {
                source: "Spotify",
                ok: false,
                message: "Spotify requires the app owner to have Spotify Premium — the Web API is blocked for free accounts.".to_string(),
            },
        ];
        let (text, has_errors) = format_album_source_checks(&checks);
        assert!(has_errors);
        assert!(text.contains("✓ Genius: verified"));
        assert!(text.contains("✗ Spotify: Spotify requires the app owner to have Spotify Premium"));
    }
}
