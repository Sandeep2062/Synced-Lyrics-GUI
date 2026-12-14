use crate::art_loader::{album_image_key, cached_cover_image, track_art_key, ArtLoader};
use crate::downloads::{
    build_shared_providers, format_duration_hms, format_eta_text, providers_for_settings,
    providers_from_shared, ActiveBatchJob, SharedProviderSet,
};
use crate::library_model::{format_unix_timestamp, load_library_into_ui, open_database, AppState};
use crate::playback::{setup_track_for_playback, RodioAudioEngine, WaveformCacheMap};
use crate::{HealthResultLog, HealthTrackRow, MainWindow, PreviewDiffItem};
use lyrics_core::{
    apply_offset_to_lrc, compute_health_summary, download_track_dry_run,
    download_track_with_options, generate_unified_diff, load_settings, parse_offset_from_reason,
    save_settings, write_atomic_with_backup, AppSettings, BatchJobItemDraft, BatchJobItemRecord,
    BatchJobRecord, DownloadMode, DownloadOptions, DownloadOutcome, FingerprintRecord,
    HealthCategory, HealthIssue, LibraryDb, LrcLine, LyricsStatus, Track,
};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Health summary & filtering helpers
// ---------------------------------------------------------------------------

pub(crate) fn load_health_into_ui(window: &MainWindow, all_tracks: &[Track]) {
    let (stats, _) = compute_health_summary(all_tracks);
    window.set_health_total_count(stats.total as i32);
    window.set_health_synced_count(stats.synced as i32);
    window.set_health_plain_count(stats.plain as i32);
    window.set_health_missing_count(stats.missing as i32);
    window.set_health_suspicious_count(stats.suspicious as i32);
    window.set_health_safe_issues_count(stats.safe_issues as i32);
    window.set_health_wrong_song_count(stats.wrong_song_count as i32);
    window.set_health_offset_count(stats.offset_count as i32);
    window.set_health_too_short_long_count(stats.too_short_long_count as i32);

    // Check for resumable batch run in SQLite
    if let Ok(db) = open_database() {
        // Fingerprint mismatches count as wrong-song issues on top of the
        // lyrics-based audit (see filtered_health_tracks_with_fingerprints).
        let fingerprints = db.fingerprint_map().unwrap_or_default();
        let mismatch_count = all_tracks
            .iter()
            .filter(|track| {
                fingerprints
                    .get(&track.audio_path)
                    .and_then(|record| record.mismatch_reason(track))
                    .is_some()
            })
            .count();
        if mismatch_count > 0 {
            window.set_health_wrong_song_count((stats.wrong_song_count + mismatch_count) as i32);
        }
        if let Ok(Some(job)) = db.get_resumable_batch_job() {
            window.set_health_has_resumable_job(true);
            window.set_health_resumable_progress_text(
                format!(
                    "{} / {} tracks completed",
                    job.completed_tracks, job.total_tracks
                )
                .into(),
            );
        } else {
            window.set_health_has_resumable_job(false);
            window.set_health_resumable_progress_text("".into());
        }

        // Load latest result logs (showing provider, score, why chosen)
        if let Ok(results) = db.get_latest_batch_results(60) {
            let log_rows: Vec<HealthResultLog> = results
                .into_iter()
                .map(|r| {
                    let (status_text, status_type) = match r.status.as_str() {
                        "completed" => ("✓ Fixed", "synced"),
                        "failed" => ("✗ Failed", "error"),
                        "skipped" => ("Skipped", "plain"),
                        _ => ("In progress", "plain"),
                    };
                    let score_str = r
                        .score
                        .map(|s| format!("{:.0}%", s * 100.0))
                        .unwrap_or_else(|| "--".to_string());
                    HealthResultLog {
                        timestamp: format_unix_timestamp(r.updated_at).into(),
                        title: r.title.into(),
                        artist: r.artist.into(),
                        provider: r.provider.unwrap_or_default().into(),
                        score_text: score_str.into(),
                        selection_reason: r
                            .selection_reason
                            .unwrap_or_else(|| "Standard match".to_string())
                            .into(),
                        status_text: status_text.into(),
                        status_type: status_type.into(),
                    }
                })
                .collect();
            window.set_health_result_logs(ModelRc::new(VecModel::from(log_rows)));
        }
    }

    refresh_filtered_health_issues(window, all_tracks);
}

/// Cached AcoustID fingerprints keyed by audio path (empty when the
/// database has none yet).
fn load_fingerprint_map() -> std::collections::HashMap<String, FingerprintRecord> {
    open_database()
        .and_then(|db| db.fingerprint_map().map_err(|e| e.to_string()))
        .unwrap_or_default()
}

#[allow(dead_code)] // exercised by tests; production uses the fingerprint-aware variant
/// A copy of `track` retitled to its confident AcoustID fingerprint match
/// when the tags disagree with it — provider searches then query the
/// recording the audio actually is, not the file's (wrong) tags.
fn fingerprint_search_track(track: &Track) -> Track {
    let fingerprints = load_fingerprint_map();
    match fingerprints.get(&track.audio_path) {
        Some(record)
            if record.mismatch_reason(track).is_some() && !record.match_title.trim().is_empty() =>
        {
            let mut adjusted = track.clone();
            adjusted.title = record.match_title.clone();
            if !record.match_artist.trim().is_empty() {
                adjusted.artist = record.match_artist.clone();
            }
            adjusted
        }
        _ => track.clone(),
    }
}

#[allow(dead_code)] // exercised by tests; production uses the fingerprint-aware variant
fn filtered_health_tracks(tracks: &[Track], filter: i32, search: &str) -> Vec<HealthIssue> {
    filtered_health_tracks_with_fingerprints(
        tracks,
        filter,
        search,
        &std::collections::HashMap::new(),
    )
}

/// Complete Health browser, kept separate from the repair-only core summary.
/// Both the list and inspection use this selector so a row always refers to
/// the same song, including when search and a status filter are combined.
/// Fingerprint mismatches (confident AcoustID match disagreeing with the
/// tags) surface as wrong-song issues.
fn filtered_health_tracks_with_fingerprints(
    tracks: &[Track],
    filter: i32,
    search: &str,
    fingerprints: &std::collections::HashMap<String, FingerprintRecord>,
) -> Vec<HealthIssue> {
    let search = search.trim().to_lowercase();
    tracks
        .iter()
        .filter_map(|track| {
            if !search.is_empty()
                && !format!("{} {} {}", track.title, track.artist, track.album)
                    .to_lowercase()
                    .contains(&search)
            {
                return None;
            }
            let issue =
                lyrics_core::health::categorize_track_issue(track).unwrap_or_else(|| HealthIssue {
                    audio_path: track.audio_path.clone(),
                    lrc_path: track.lrc_path.clone(),
                    title: track.title.clone(),
                    artist: track.artist.clone(),
                    album: track.album.clone(),
                    duration_seconds: track.duration_seconds,
                    status: track.status,
                    category: HealthCategory::Other,
                    reason: "Time-synced lyrics ready to play".into(),
                    is_safe: false,
                    suggested_offset_ms: None,
                });
            // A confident AcoustID fingerprint that disagrees with the
            // tags is a wrong-song issue regardless of lyrics status.
            let mut issue = issue;
            if let Some(reason) = fingerprints
                .get(&track.audio_path)
                .and_then(|record| record.mismatch_reason(track))
            {
                issue = HealthIssue {
                    category: HealthCategory::WrongSong,
                    reason,
                    is_safe: false,
                    ..issue
                };
            }
            let matches = match filter {
                1 => issue.status == LyricsStatus::Missing,
                2 => issue.category == HealthCategory::WrongSong,
                3 => issue.category == HealthCategory::Offset,
                4 => issue.category == HealthCategory::TooShortOrLong,
                5 => issue.status == LyricsStatus::Synced,
                6 => issue.status == LyricsStatus::Plain,
                7 => issue.status == LyricsStatus::Suspicious,
                _ => true,
            };
            matches.then_some(issue)
        })
        .collect()
}

pub(crate) fn refresh_filtered_health_issues(window: &MainWindow, tracks: &[Track]) {
    let filter = window.get_health_issue_filter();
    let search = window.get_health_search_text();

    let fingerprints = load_fingerprint_map();
    let rows: Vec<HealthTrackRow> =
        filtered_health_tracks_with_fingerprints(tracks, filter, &search, &fingerprints)
            .iter()
            .map(|issue| {
                let duration_str = issue
                    .duration_seconds
                    .map(|d| format!("{}:{:02}", d as u64 / 60, d as u64 % 60))
                    .unwrap_or_else(|| "--:--".to_string());
                let status_str = match issue.status {
                    LyricsStatus::Missing => "missing",
                    LyricsStatus::Plain => "plain",
                    LyricsStatus::Synced => "synced",
                    LyricsStatus::Suspicious => "suspicious",
                };
                let cover_opt = cached_cover_image(&track_art_key(&issue.audio_path))
                    .flatten()
                    .or_else(|| {
                        if !issue.album.is_empty() {
                            cached_cover_image(&album_image_key(&issue.album)).flatten()
                        } else {
                            None
                        }
                    });
                let has_cover = cover_opt.is_some();
                let cover = cover_opt.unwrap_or_default();
                HealthTrackRow {
                    path: issue.audio_path.clone().into(),
                    title: issue.title.clone().into(),
                    artist: issue.artist.clone().into(),
                    album: issue.album.clone().into(),
                    duration: duration_str.into(),
                    status: status_str.into(),
                    category: issue.category.as_str().into(),
                    category_label: if issue.status == LyricsStatus::Synced {
                        "Healthy".into()
                    } else {
                        issue.category.display_label().into()
                    },
                    reason: issue.reason.clone().into(),
                    is_safe: issue.is_safe,
                    suggested_offset_ms: issue.suggested_offset_ms.unwrap_or(0) as i32,
                    cover,
                    has_cover,
                }
            })
            .collect();

    window.set_health_issues(ModelRc::new(VecModel::from(rows)));
}

// ---------------------------------------------------------------------------
// Preview generator for an issue
// ---------------------------------------------------------------------------

/// Builds one preview row. `shared_providers` is `Some` for the fix-all scan,
/// which builds the provider chain once for every song; a single-issue preview
/// passes `None` and falls back to a per-track chain.
fn preview_diff_item_for_issue(
    db: &LibraryDb,
    settings: &AppSettings,
    issue: &HealthIssue,
    cancel_token: &AtomicBool,
    shared_providers: Option<&SharedProviderSet>,
) -> PreviewDiffItem {
    let old_text = fs::read_to_string(&issue.lrc_path).unwrap_or_default();

    if issue.status == LyricsStatus::Synced {
        let diff_text = if old_text.trim().is_empty() {
            "The lyrics file is unavailable. Rescan your library to update this song's status."
                .to_string()
        } else {
            old_text
        };
        PreviewDiffItem {
            path: issue.audio_path.clone().into(),
            title: issue.title.clone().into(),
            artist: issue.artist.clone().into(),
            issue_category: "Healthy".into(),
            action_label: "View Lyrics".into(),
            provider: "Local file".into(),
            score_text: "--".into(),
            selection_reason: "Time-synced lyrics — no repair needed".into(),
            diff_text: diff_text.into(),
        }
    } else if issue.category == HealthCategory::Offset {
        let offset_ms = issue.suggested_offset_ms.unwrap_or(0);
        let new_text = apply_offset_to_lrc(&old_text, offset_ms);
        let diff_text = generate_unified_diff(
            &old_text,
            &new_text,
            "Current Lyrics (Offset)",
            "Adjusted Lyrics",
        );
        PreviewDiffItem {
            path: issue.audio_path.clone().into(),
            title: issue.title.clone().into(),
            artist: issue.artist.clone().into(),
            issue_category: issue.category.display_label().into(),
            action_label: format!("Adjust offset ({:+.2}s)", offset_ms as f64 / 1000.0).into(),
            provider: "Internal (Offset)".into(),
            score_text: "100%".into(),
            selection_reason: "Detected timestamp offset correction".into(),
            diff_text: diff_text.into(),
        }
    } else {
        let fake_track = Track {
            audio_path: issue.audio_path.clone(),
            lrc_path: issue.lrc_path.clone(),
            artist: issue.artist.clone(),
            title: issue.title.clone(),
            album: issue.album.clone(),
            duration_seconds: issue.duration_seconds,
            status: issue.status,
            mtime: None,
            last_checked: None,
            suspicious_reason: None,
            lyrics_offset_ms: 0,
            audit_approved: false,
        };

        // Search by the fingerprint-matched recording when tags disagree.
        let fake_track = fingerprint_search_track(&fake_track);

        let mode = match issue.status {
            LyricsStatus::Missing => DownloadMode::MissingOnly,
            _ => DownloadMode::SmartUpdate,
        };

        let providers_result = match shared_providers {
            Some(shared) => providers_from_shared(db, &fake_track, shared, true),
            None => providers_for_settings(db, &fake_track, settings),
        };
        let candidates = providers_result
            .ok()
            .and_then(|providers| {
                download_track_dry_run(&fake_track, mode, &providers, cancel_token, Some(0.70)).ok()
            })
            .unwrap_or_default();

        let (diff_text, provider_name, score_text, reason) = if let Some(best) = candidates.first()
        {
            let new_text = best.candidate.best_text().unwrap_or_default();
            (
                generate_unified_diff(
                    &old_text,
                    new_text,
                    if old_text.is_empty() {
                        "Missing"
                    } else {
                        "Current Lyrics"
                    },
                    &format!("Proposed ({})", best.candidate.provider.label()),
                ),
                best.candidate.provider.label().to_string(),
                format!("{:.0}%", (best.match_score * 100.0).clamp(0.0, 100.0)),
                best.selection_reason
                    .clone()
                    .unwrap_or_else(|| "Highest score match".to_string()),
            )
        } else {
            (
                format!(
                    "--- Current Lyrics\n{}\n\n(No online provider candidates found)",
                    old_text
                ),
                "None".to_string(),
                "--".to_string(),
                "No provider match found".to_string(),
            )
        };

        PreviewDiffItem {
            path: issue.audio_path.clone().into(),
            title: issue.title.clone().into(),
            artist: issue.artist.clone().into(),
            issue_category: issue.category.display_label().into(),
            action_label: "Inspect / Fix".into(),
            provider: provider_name.into(),
            score_text: score_text.into(),
            selection_reason: reason.into(),
            diff_text: diff_text.into(),
        }
    }
}

// ---------------------------------------------------------------------------
// Health Navigation & Filters
// ---------------------------------------------------------------------------

pub(crate) fn wire_health_navigation_and_filters(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
) {
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        window.on_health_re_audit(move || {
            let Some(w) = weak.upgrade() else { return };
            if let Ok(s) = state.lock() {
                load_health_into_ui(&w, &s.all_tracks);
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        window.on_health_filter_changed(move |filter| {
            let Some(w) = weak.upgrade() else { return };
            if let Ok(s) = state.lock() {
                w.set_health_issue_filter(filter);
                w.set_health_active_view_tab(0);
                refresh_filtered_health_issues(&w, &s.all_tracks);
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        window.on_health_search_changed(move |search| {
            let Some(w) = weak.upgrade() else { return };
            if let Ok(s) = state.lock() {
                w.set_health_search_text(search);
                refresh_filtered_health_issues(&w, &s.all_tracks);
            }
        });
    }
    {
        let weak = window.as_weak();
        window.on_health_view_tab_changed(move |tab| {
            let Some(w) = weak.upgrade() else { return };
            w.set_health_active_view_tab(tab);
            if tab == 1 {
                if let Ok(db) = open_database() {
                    if let Ok(results) = db.get_latest_batch_results(60) {
                        let log_rows: Vec<HealthResultLog> = results
                            .into_iter()
                            .map(|r| {
                                let (status_text, status_type) = match r.status.as_str() {
                                    "completed" => ("✓ Fixed", "synced"),
                                    "failed" => ("✗ Failed", "error"),
                                    "skipped" => ("Skipped", "plain"),
                                    _ => ("In progress", "plain"),
                                };
                                let score_str = r
                                    .score
                                    .map(|s| format!("{:.0}%", s * 100.0))
                                    .unwrap_or_else(|| "--".to_string());
                                HealthResultLog {
                                    timestamp: format_unix_timestamp(r.updated_at).into(),
                                    title: r.title.into(),
                                    artist: r.artist.into(),
                                    provider: r.provider.unwrap_or_default().into(),
                                    score_text: score_str.into(),
                                    selection_reason: r
                                        .selection_reason
                                        .unwrap_or_else(|| "Standard match".to_string())
                                        .into(),
                                    status_text: status_text.into(),
                                    status_type: status_type.into(),
                                }
                            })
                            .collect();
                        w.set_health_result_logs(ModelRc::new(VecModel::from(log_rows)));
                    }
                }
            }
        });
    }
    {
        let weak = window.as_weak();
        window.on_health_toggle_backup(move |enabled| {
            let Some(w) = weak.upgrade() else { return };
            w.set_settings_backup_before_overwrite(enabled);
            if let Ok(mut settings) = load_settings() {
                settings.backup_lyrics_before_overwrite = enabled;
                let _ = save_settings(&settings);
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Health Preview
// ---------------------------------------------------------------------------

pub(crate) fn wire_health_preview(window: &MainWindow, app_state: &Arc<Mutex<AppState>>) {
    // Token of the preview currently being built. Cancel flips it so the worker
    // can stop mid-scan, including inside an in-flight provider download.
    let preview_cancelled: Arc<Mutex<Arc<AtomicBool>>> =
        Arc::new(Mutex::new(Arc::new(AtomicBool::new(false))));
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let cancelled_shared = Arc::clone(&preview_cancelled);
        window.on_health_fix_all_safe(move || {
            let Some(w) = weak.upgrade() else { return };
            // A preview is already being built; a second click must not start a
            // competing worker or reset the progress text.
            if w.get_health_preview_is_loading() || w.get_health_is_running() {
                return;
            }
            let Ok(s) = state.lock() else { return };
            let (_, issues) = compute_health_summary(&s.all_tracks);
            let safe_issues: Vec<HealthIssue> = issues.into_iter().filter(|i| i.is_safe).collect();
            drop(s);

            if safe_issues.is_empty() {
                w.set_health_current_track_text(
                    "No safe fixes found. Run Refresh audit after changing your library.".into(),
                );
                return;
            }

            let db = match open_database() {
                Ok(db) => db,
                Err(error) => {
                    w.set_health_current_track_text(
                        format!("Could not prepare the preview: {error}").into(),
                    );
                    return;
                }
            };
            let settings = match load_settings() {
                Ok(settings) => settings,
                Err(error) => {
                    w.set_health_current_track_text(
                        format!("Could not prepare the preview: {error}").into(),
                    );
                    return;
                }
            };

            let cancel_token = Arc::new(AtomicBool::new(false));
            if let Ok(mut shared) = cancelled_shared.lock() {
                *shared = Arc::clone(&cancel_token);
            }

            // One provider chain for the whole scan: rebuilding four HTTP clients
            // per track is what made the safe-fix preview crawl on big libraries.
            let shared_providers = build_shared_providers(&settings, true).ok();

            w.set_health_preview_items(ModelRc::new(VecModel::<PreviewDiffItem>::from(Vec::new())));
            w.set_health_preview_selected_index(0);
            w.set_health_preview_is_loading(true);
            w.set_health_preview_loading_text("Preparing safe-fix preview…".into());
            w.set_health_preview_loading_progress(0.0);
            w.set_health_preview_modal_open(true);

            let event_loop = w.as_weak();
            std::thread::spawn(move || {
                let total = safe_issues.len();
                let total_f = total.max(1) as f32;
                let mut items: Vec<PreviewDiffItem> = Vec::with_capacity(total);
                for (idx, issue) in safe_issues.iter().enumerate() {
                    // Cancel stores into this token; stop before starting another
                    // provider lookup once the dialog has been dismissed.
                    if cancel_token.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    let progress_weak = event_loop.clone();
                    let current = idx + 1;
                    let track_label = format!("{} — {}", issue.artist, issue.title);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = progress_weak.upgrade() {
                            w.set_health_preview_loading_text(
                                format!("Checking {current}/{total}: {track_label}").into(),
                            );
                            w.set_health_preview_loading_progress(current as f32 / total_f);
                        }
                    });
                    items.push(preview_diff_item_for_issue(
                        &db,
                        &settings,
                        issue,
                        &cancel_token,
                        shared_providers.as_ref(),
                    ));
                }

                let was_cancelled = cancel_token.load(std::sync::atomic::Ordering::Relaxed);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = event_loop.upgrade() {
                        // Cancel already closed the dialog and reset the bar; a
                        // late worker must not reopen or repopulate it.
                        if was_cancelled {
                            w.set_health_preview_loading_progress(0.0);
                            return;
                        }
                        w.set_health_preview_items(ModelRc::new(VecModel::from(items)));
                        w.set_health_preview_selected_index(0);
                        w.set_health_preview_is_loading(false);
                        w.set_health_preview_loading_text(String::new().into());
                        w.set_health_preview_loading_progress(0.0);
                    }
                });
            });
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let cancelled_shared = Arc::clone(&preview_cancelled);
        window.on_health_preview_single_issue(move |idx| {
            let Some(w) = weak.upgrade() else { return };
            if w.get_health_preview_is_loading() || w.get_health_is_running() {
                return;
            }
            let Ok(s) = state.lock() else { return };
            let filter = w.get_health_issue_filter();
            let search = w.get_health_search_text();
            let fingerprints = load_fingerprint_map();
            let filtered_issues = filtered_health_tracks_with_fingerprints(
                &s.all_tracks,
                filter,
                &search,
                &fingerprints,
            );
            drop(s);

            let Some(issue) = filtered_issues.get(idx.max(0) as usize).cloned() else {
                w.set_health_current_track_text(
                    "This song is no longer in the library. Run Refresh audit.".into(),
                );
                return;
            };
            let db = match open_database() {
                Ok(db) => db,
                Err(error) => {
                    w.set_health_current_track_text(
                        format!("Could not prepare the preview: {error}").into(),
                    );
                    return;
                }
            };
            let settings = match load_settings() {
                Ok(settings) => settings,
                Err(error) => {
                    w.set_health_current_track_text(
                        format!("Could not prepare the preview: {error}").into(),
                    );
                    return;
                }
            };

            let cancel_token = Arc::new(AtomicBool::new(false));
            if let Ok(mut shared) = cancelled_shared.lock() {
                *shared = Arc::clone(&cancel_token);
            }

            w.set_health_preview_items(ModelRc::new(VecModel::<PreviewDiffItem>::from(Vec::new())));
            w.set_health_preview_selected_index(0);
            w.set_health_preview_is_loading(true);
            w.set_health_preview_loading_text(
                format!("Checking providers for {} — {}…", issue.artist, issue.title).into(),
            );
            w.set_health_preview_loading_progress(0.3);
            w.set_health_preview_modal_open(true);

            let event_loop = w.as_weak();
            std::thread::spawn(move || {
                let preview_items = vec![preview_diff_item_for_issue(
                    &db,
                    &settings,
                    &issue,
                    &cancel_token,
                    None,
                )];
                let was_cancelled = cancel_token.load(std::sync::atomic::Ordering::Relaxed);

                // The single-item scan has two visible stages: provider lookup,
                // then rendering the diff.
                let stage_done = event_loop.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = stage_done.upgrade() {
                        w.set_health_preview_loading_progress(1.0);
                    }
                });

                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = event_loop.upgrade() {
                        w.set_health_preview_loading_progress(0.0);
                        if was_cancelled {
                            return;
                        }
                        w.set_health_preview_items(ModelRc::new(VecModel::from(preview_items)));
                        w.set_health_preview_selected_index(0);
                        w.set_health_preview_is_loading(false);
                        w.set_health_preview_loading_text(String::new().into());
                    }
                });
            });
        });
    }
    {
        let weak = window.as_weak();
        window.on_health_select_preview_item(move |idx| {
            let Some(w) = weak.upgrade() else { return };
            // Keep the selected index inside the current model. A preview can be
            // replaced while its list is still on screen, and an out-of-range
            // index would blank the title and diff panes.
            let count = w.get_health_preview_items().row_count();
            if count == 0 {
                w.set_health_preview_selected_index(0);
                return;
            }
            w.set_health_preview_selected_index(idx.clamp(0, count as i32 - 1));
        });
    }
    {
        let weak = window.as_weak();
        let cancelled_shared = Arc::clone(&preview_cancelled);
        window.on_health_cancel_preview(move || {
            // Interrupt the active worker immediately, including a provider
            // download that is already in flight.
            if let Ok(shared) = cancelled_shared.lock() {
                shared.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            if let Some(w) = weak.upgrade() {
                w.set_health_preview_modal_open(false);
                w.set_health_preview_is_loading(false);
                w.set_health_preview_loading_text(String::new().into());
                w.set_health_preview_loading_progress(0.0);
            }
        });
    }
}
// ---------------------------------------------------------------------------
// Health Batch Execution Helpers
// ---------------------------------------------------------------------------

fn health_completion_text(completed: usize, failed: usize, was_cancelled: bool) -> String {
    if was_cancelled {
        format!("Batch fix cancelled: {completed} completed, {failed} failed.")
    } else {
        format!("Batch fix finished: {completed} completed, {failed} failed.")
    }
}

/// Stops the Elapsed/ETA ticker even if the job returns early or panics. The
/// flag is read by the loop, so a detached ticker can never keep posting UI
/// updates after the batch is over.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Handle to the live Elapsed/ETA ticker shared by Apply Fixes and Resume.
struct HealthTicker {
    stop: StopOnDrop,
    handle: thread::JoinHandle<()>,
}

impl HealthTicker {
    fn finish(self) {
        self.stop.0.store(true, Ordering::Relaxed);
        let _ = self.handle.join();
    }
}

/// Spawns the one wall-clock ticker that owns the live Elapsed/ETA line for a
/// Health batch. It accumulates only while the job is neither paused nor
/// cancelled and repaints once a second, so both jobs share this code instead
/// of carrying their own copy.
fn spawn_health_ticker(
    event_loop: slint::Weak<MainWindow>,
    active_elapsed: Arc<Mutex<Duration>>,
    processed_counter: Arc<AtomicUsize>,
    total: usize,
    paused: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
) -> HealthTicker {
    let ticker_stop = Arc::new(AtomicBool::new(false));
    let loop_stop = Arc::clone(&ticker_stop);
    let handle = thread::spawn(move || {
        let mut last_tick = Instant::now();
        let mut last_ui = Instant::now();
        while !loop_stop.load(Ordering::Relaxed) {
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
                if loop_stop.load(Ordering::Relaxed) {
                    break;
                }
                let elapsed = active_elapsed.lock().map(|d| *d).unwrap_or_default();
                let processed = processed_counter.load(Ordering::Relaxed).min(total);
                let elapsed_text = format!("Elapsed: {}", format_duration_hms(elapsed.as_secs()));
                let eta_text = format_eta_text(elapsed.as_secs_f64(), processed, total);
                let el = event_loop.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = el.upgrade() {
                        w.set_health_elapsed_text(elapsed_text.into());
                        w.set_health_eta_text(eta_text.into());
                    }
                });
            }
        }
    });
    HealthTicker {
        stop: StopOnDrop(ticker_stop),
        handle,
    }
}

fn set_health_terminal_state(
    window: &MainWindow,
    completed: usize,
    failed: usize,
    total: usize,
    was_cancelled: bool,
    setup_error: Option<&str>,
) {
    let processed = completed.saturating_add(failed);
    let progress = if total == 0 {
        0.0
    } else {
        (processed.min(total) as f32) / (total as f32)
    };
    let message = setup_error.map_or_else(
        || health_completion_text(completed, failed, was_cancelled),
        |error| format!("Batch fix failed: {error}"),
    );

    let is_error = setup_error.is_some() || (failed > 0 && completed == 0);
    let title = if setup_error.is_some() {
        "Health Repair Failed"
    } else if was_cancelled {
        "Health Repair Stopped"
    } else {
        "Health Repair Complete"
    };

    window.set_health_is_running(false);
    window.set_health_is_paused(false);
    window.set_health_progress(progress);
    window.set_health_progress_text(format!("{completed} completed, {failed} failed").into());
    window.set_health_current_track_text(message.clone().into());
    // The live bar closes with health-is-running; drop its timing line so the
    // next run starts from a clean Elapsed: 00:00.
    window.set_health_elapsed_text("".into());
    window.set_health_eta_text("".into());
    window.set_lyrics_action_sticky(true);
    window.set_lyrics_action_is_busy(false);
    window.set_lyrics_action_is_error(is_error);
    window.set_lyrics_action_status(message.clone().into());
    crate::notify_desktop(title, &message);
}

#[allow(clippy::too_many_arguments)]
fn queue_health_terminal_state(
    event_loop: slint::Weak<MainWindow>,
    completed: usize,
    failed: usize,
    total: usize,
    was_cancelled: bool,
    setup_error: Option<String>,
    state: Arc<Mutex<AppState>>,
    art: Arc<ArtLoader>,
) {
    let should_reload = setup_error.is_none();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(window) = event_loop.upgrade() {
            set_health_terminal_state(
                &window,
                completed,
                failed,
                total,
                was_cancelled,
                setup_error.as_deref(),
            );
            if should_reload {
                load_library_into_ui(&window, &state, &art);
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn spawn_apply_fixes_job(
    preview_items: Vec<PreviewDiffItem>,
    backup_enabled: bool,
    cancelled: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    job_id: i64,
    event_loop: slint::Weak<MainWindow>,
    state: Arc<Mutex<AppState>>,
    art: Arc<ArtLoader>,
) {
    let total = preview_items.len();
    thread::spawn(move || {
        let db = match open_database() {
            Ok(db) => db,
            Err(error) => {
                queue_health_terminal_state(
                    event_loop,
                    0,
                    0,
                    total,
                    false,
                    Some(format!("Could not open the library database: {error}")),
                    state,
                    art,
                );
                return;
            }
        };
        let settings = match load_settings() {
            Ok(settings) => settings,
            Err(error) => {
                let _ = db.update_batch_job_status(job_id, "failed");
                queue_health_terminal_state(
                    event_loop,
                    0,
                    0,
                    total,
                    false,
                    Some(format!("Could not load settings: {error}")),
                    state,
                    art,
                );
                return;
            }
        };
        let mut completed = 0usize;
        let mut failed = 0usize;
        let mut was_cancelled = false;

        // One provider chain for the whole run, like the batch downloader: a
        // per-track rebuild would allocate a TLS stack for every song.
        let shared_providers = match build_shared_providers(&settings, true) {
            Ok(shared) => shared,
            Err(error) => {
                let _ = db.update_batch_job_status(job_id, "failed");
                queue_health_terminal_state(
                    event_loop,
                    0,
                    0,
                    total,
                    false,
                    Some(format!("Could not prepare providers: {error}")),
                    state,
                    art,
                );
                return;
            }
        };

        let active_elapsed = Arc::new(Mutex::new(Duration::ZERO));
        let processed_counter = Arc::new(AtomicUsize::new(0));
        let ticker = spawn_health_ticker(
            event_loop.clone(),
            Arc::clone(&active_elapsed),
            Arc::clone(&processed_counter),
            total,
            Arc::clone(&paused),
            Arc::clone(&cancelled),
        );

        for item in preview_items {
            if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                was_cancelled = true;
                break;
            }

            while paused.load(std::sync::atomic::Ordering::Relaxed)
                && !cancelled.load(std::sync::atomic::Ordering::Relaxed)
            {
                thread::sleep(Duration::from_millis(150));
            }
            if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                was_cancelled = true;
                break;
            }

            let el = event_loop.clone();
            let cur_title = format!("{} — {}", item.artist, item.title);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = el.upgrade() {
                    w.set_health_current_track_text(cur_title.into());
                }
            });

            let audio_path = item.path.to_string();
            let lrc_path = PathBuf::from(&audio_path).with_extension("lrc");
            let track = Track {
                audio_path: audio_path.clone(),
                lrc_path: lrc_path.to_string_lossy().to_string(),
                artist: item.artist.to_string(),
                title: item.title.to_string(),
                album: String::new(),
                duration_seconds: None,
                status: LyricsStatus::Suspicious,
                mtime: None,
                last_checked: None,
                suspicious_reason: None,
                lyrics_offset_ms: 0,
                audit_approved: false,
            };

            let mut chosen_provider = item.provider.to_string();
            let chosen_score: Option<f64> = item
                .score_text
                .trim_end_matches('%')
                .parse::<f64>()
                .ok()
                .map(|s| s / 100.0);
            let chosen_reason = item.selection_reason.to_string();

            let item_result: Result<(), String> = if item.issue_category == "Offset" {
                fs::read_to_string(&lrc_path)
                    .map_err(|error| format!("Could not read lyrics: {error}"))
                    .and_then(|old_text| {
                        let offset_ms =
                            parse_offset_from_reason(&item.action_label).ok_or_else(|| {
                                "Could not determine the offset correction.".to_string()
                            })?;
                        let new_text = apply_offset_to_lrc(&old_text, offset_ms);
                        write_atomic_with_backup(&lrc_path, &new_text, backup_enabled)
                            .map_err(|error| format!("Could not write lyrics: {error}"))?;
                        crate::lyrics_sync::embed_lyrics_if_enabled(
                            &settings,
                            &audio_path,
                            &new_text,
                        );
                        db.update_lyrics_status(&audio_path, LyricsStatus::Synced, Some("Internal"))
                            .map_err(|error| format!("Could not update library status: {error}"))
                    })
            } else {
                let (cache_ttl, negative_ttl) = crate::downloads::lyrics_cache_ttls(&settings);
                let dl_opts = DownloadOptions {
                    backup_before_overwrite: backup_enabled,
                    embed_lyrics_in_tags: settings.embed_lyrics_in_tags,
                    prefer_word_sync: settings.prefer_word_sync,
                    cache_ttl_secs: cache_ttl,
                    negative_cache_ttl_secs: negative_ttl,
                    ..Default::default()
                };
                let mode = if item.issue_category == "Missing" {
                    DownloadMode::MissingOnly
                } else {
                    DownloadMode::SmartUpdate
                };

                let track = fingerprint_search_track(&track);
                providers_from_shared(&db, &track, &shared_providers, true)
                    .map_err(|error| format!("Could not configure providers: {error}"))
                    .and_then(|providers| {
                        download_track_with_options(
                            &track,
                            mode,
                            &providers,
                            &cancelled,
                            dl_opts,
                            |_| {},
                        )
                        .map_err(|error| error.to_string())
                    })
                    .and_then(|outcome| match outcome {
                        DownloadOutcome::Downloaded { provider, synced } => {
                            chosen_provider = provider.label().to_string();
                            let status = if synced {
                                LyricsStatus::Synced
                            } else {
                                LyricsStatus::Plain
                            };
                            crate::downloads::cache_winner_lyrics(
                                &db, &track, provider, synced, cache_ttl,
                            );
                            db.update_lyrics_status(&audio_path, status, Some(provider.label()))
                                .map_err(|error| {
                                    format!("Could not update library status: {error}")
                                })
                        }
                        DownloadOutcome::NotFound => Err("No provider match found.".to_string()),
                        DownloadOutcome::Skipped => Err("Lyrics update was skipped.".to_string()),
                        DownloadOutcome::Cancelled => {
                            Err("Lyrics update was cancelled.".to_string())
                        }
                        DownloadOutcome::DryRun { .. } => {
                            Err("Provider returned a preview instead of saving lyrics.".to_string())
                        }
                    })
            };

            let item_succeeded = item_result.is_ok();
            let error_message = item_result.err();
            let progress_saved = db.update_batch_job_item_progress(
                job_id,
                &audio_path,
                if item_succeeded {
                    "completed"
                } else {
                    "failed"
                },
                Some(&chosen_provider),
                chosen_score,
                Some(&chosen_reason),
                Some(item.diff_text.as_str()),
                error_message.as_deref(),
            );
            if item_succeeded && progress_saved.is_ok() {
                completed += 1;
            } else {
                failed += 1;
            }
            processed_counter.store(completed + failed, Ordering::Relaxed);

            let el = event_loop.clone();
            let processed = completed + failed;
            let progress = processed as f32 / total.max(1) as f32;
            let progress_text = format!("{completed} completed, {failed} failed");
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = el.upgrade() {
                    w.set_health_progress(progress);
                    w.set_health_progress_text(progress_text.into());
                }
            });
        }

        // Stop the live ticker before publishing the terminal state, so no late
        // Elapsed/ETA update can land after the bar has been cleared.
        ticker.finish();

        let final_status = if was_cancelled {
            "cancelled"
        } else if failed > 0 {
            "completed_with_errors"
        } else {
            "completed"
        };
        let final_error = db
            .update_batch_job_status(job_id, final_status)
            .err()
            .map(|error| format!("Could not finalize the batch record: {error}"));
        queue_health_terminal_state(
            event_loop,
            completed,
            failed,
            total,
            was_cancelled,
            final_error,
            state,
            art,
        );
    });
}

#[allow(clippy::too_many_arguments)]
fn spawn_resume_job(
    pending_items: Vec<BatchJobItemRecord>,
    job: BatchJobRecord,
    initial_completed: usize,
    initial_failed: usize,
    backup_enabled: bool,
    cancelled: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    event_loop: slint::Weak<MainWindow>,
    state: Arc<Mutex<AppState>>,
    art: Arc<ArtLoader>,
) {
    let total = job.total_tracks;
    let job_id = job.id;

    thread::spawn(move || {
        let db = match open_database() {
            Ok(db) => db,
            Err(error) => {
                queue_health_terminal_state(
                    event_loop,
                    initial_completed,
                    initial_failed,
                    total,
                    false,
                    Some(format!("Could not open the library database: {error}")),
                    state,
                    art,
                );
                return;
            }
        };
        let settings = match load_settings() {
            Ok(settings) => settings,
            Err(error) => {
                let _ = db.update_batch_job_status(job_id, "failed");
                queue_health_terminal_state(
                    event_loop,
                    initial_completed,
                    initial_failed,
                    total,
                    false,
                    Some(format!("Could not load settings: {error}")),
                    state,
                    art,
                );
                return;
            }
        };
        let mut completed = initial_completed;
        let mut failed = initial_failed;
        let mut was_cancelled = false;

        // One provider chain for the whole resumed run; same reasoning as the
        // Apply Fixes job.
        let shared_providers = match build_shared_providers(&settings, true) {
            Ok(shared) => shared,
            Err(error) => {
                let _ = db.update_batch_job_status(job_id, "failed");
                queue_health_terminal_state(
                    event_loop,
                    initial_completed,
                    initial_failed,
                    total,
                    false,
                    Some(format!("Could not prepare providers: {error}")),
                    state,
                    art,
                );
                return;
            }
        };

        let active_elapsed = Arc::new(Mutex::new(Duration::ZERO));
        let processed_counter = Arc::new(AtomicUsize::new(initial_completed + initial_failed));
        let ticker = spawn_health_ticker(
            event_loop.clone(),
            Arc::clone(&active_elapsed),
            Arc::clone(&processed_counter),
            total,
            Arc::clone(&paused),
            Arc::clone(&cancelled),
        );

        for item in pending_items {
            if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                was_cancelled = true;
                break;
            }

            while paused.load(std::sync::atomic::Ordering::Relaxed)
                && !cancelled.load(std::sync::atomic::Ordering::Relaxed)
            {
                thread::sleep(Duration::from_millis(150));
            }
            if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                was_cancelled = true;
                break;
            }

            let el = event_loop.clone();
            let cur_title = format!("{} — {}", item.artist, item.title);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = el.upgrade() {
                    w.set_health_current_track_text(cur_title.into());
                }
            });

            let audio_path = item.audio_path.clone();
            let lrc_path = item.lrc_path.clone();
            let track = Track {
                audio_path: audio_path.clone(),
                lrc_path: item.lrc_path.clone(),
                artist: item.artist.clone(),
                title: item.title.clone(),
                album: item.album.clone(),
                duration_seconds: None,
                status: LyricsStatus::Suspicious,
                mtime: None,
                last_checked: None,
                suspicious_reason: item.issue_reason.clone(),
                lyrics_offset_ms: 0,
                audit_approved: false,
            };

            let mut chosen_provider = item
                .provider
                .clone()
                .unwrap_or_else(|| "LRCLIB".to_string());
            let mut chosen_score = item.score.unwrap_or(0.95);
            let chosen_reason = item
                .selection_reason
                .clone()
                .unwrap_or_else(|| "Resumed batch fix".to_string());

            let item_result: Result<(), String> = if item
                .issue_reason
                .as_deref()
                .unwrap_or("")
                .starts_with("Offset")
            {
                fs::read_to_string(&lrc_path)
                    .map_err(|error| format!("Could not read lyrics: {error}"))
                    .and_then(|old_text| {
                        let offset_ms =
                            parse_offset_from_reason(item.issue_reason.as_deref().unwrap_or(""))
                                .ok_or_else(|| {
                                    "Could not determine the offset correction.".to_string()
                                })?;
                        let new_text = apply_offset_to_lrc(&old_text, offset_ms);
                        write_atomic_with_backup(
                            std::path::Path::new(&lrc_path),
                            &new_text,
                            backup_enabled,
                        )
                        .map_err(|error| format!("Could not write lyrics: {error}"))?;
                        crate::lyrics_sync::embed_lyrics_if_enabled(
                            &settings,
                            &audio_path,
                            &new_text,
                        );
                        db.update_lyrics_status(
                            &audio_path,
                            LyricsStatus::Synced,
                            Some("Internal"),
                        )
                        .map_err(|error| format!("Could not update library status: {error}"))?;
                        chosen_provider = "Internal".to_string();
                        chosen_score = 1.0;
                        Ok(())
                    })
            } else {
                let (cache_ttl, negative_ttl) = crate::downloads::lyrics_cache_ttls(&settings);
                let dl_opts = DownloadOptions {
                    backup_before_overwrite: backup_enabled,
                    embed_lyrics_in_tags: settings.embed_lyrics_in_tags,
                    prefer_word_sync: settings.prefer_word_sync,
                    cache_ttl_secs: cache_ttl,
                    negative_cache_ttl_secs: negative_ttl,
                    ..Default::default()
                };

                let track = fingerprint_search_track(&track);
                providers_from_shared(&db, &track, &shared_providers, true)
                    .map_err(|error| format!("Could not configure providers: {error}"))
                    .and_then(|providers| {
                        download_track_with_options(
                            &track,
                            DownloadMode::SmartUpdate,
                            &providers,
                            &cancelled,
                            dl_opts,
                            |_| {},
                        )
                        .map_err(|error| error.to_string())
                    })
                    .and_then(|outcome| match outcome {
                        DownloadOutcome::Downloaded { provider, synced } => {
                            chosen_provider = provider.label().to_string();
                            let status = if synced {
                                LyricsStatus::Synced
                            } else {
                                LyricsStatus::Plain
                            };
                            crate::downloads::cache_winner_lyrics(
                                &db, &track, provider, synced, cache_ttl,
                            );
                            db.update_lyrics_status(&audio_path, status, Some(provider.label()))
                                .map_err(|error| {
                                    format!("Could not update library status: {error}")
                                })
                        }
                        DownloadOutcome::NotFound => Err("No provider match found.".to_string()),
                        DownloadOutcome::Skipped => Err("Lyrics update was skipped.".to_string()),
                        DownloadOutcome::Cancelled => {
                            Err("Lyrics update was cancelled.".to_string())
                        }
                        DownloadOutcome::DryRun { .. } => {
                            Err("Provider returned a preview instead of saving lyrics.".to_string())
                        }
                    })
            };

            let item_succeeded = item_result.is_ok();
            let error_message = item_result.err();
            let progress_saved = db.update_batch_job_item_progress(
                job_id,
                &audio_path,
                if item_succeeded {
                    "completed"
                } else {
                    "failed"
                },
                Some(&chosen_provider),
                Some(chosen_score),
                Some(&chosen_reason),
                item.diff_preview.as_deref(),
                error_message.as_deref(),
            );
            if item_succeeded && progress_saved.is_ok() {
                completed += 1;
            } else {
                failed += 1;
            }
            processed_counter.store(completed + failed, Ordering::Relaxed);

            let el = event_loop.clone();
            let processed = completed + failed;
            let progress = processed as f32 / total.max(1) as f32;
            let progress_text = format!("{completed} completed, {failed} failed");
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = el.upgrade() {
                    w.set_health_progress(progress);
                    w.set_health_progress_text(progress_text.into());
                }
            });
        }

        // Same teardown as the Apply Fixes job: join the ticker before the
        // terminal state clears the live line.
        ticker.finish();

        let final_status = if was_cancelled {
            "cancelled"
        } else if failed > 0 {
            "completed_with_errors"
        } else {
            "completed"
        };
        let final_error = db
            .update_batch_job_status(job_id, final_status)
            .err()
            .map(|error| format!("Could not finalize the batch record: {error}"));
        queue_health_terminal_state(
            event_loop,
            completed,
            failed,
            total,
            was_cancelled,
            final_error,
            state,
            art,
        );
    });
}

// ---------------------------------------------------------------------------
// Health Batch Runner Wiring
// ---------------------------------------------------------------------------

pub(crate) fn wire_health_batch_controls(
    window: &MainWindow,
    health_job_control: &Arc<Mutex<Option<ActiveBatchJob>>>,
) {
    {
        let weak = window.as_weak();
        window.on_health_dismiss_resumable(move || {
            let Some(w) = weak.upgrade() else { return };
            if let Ok(db) = open_database() {
                if let Ok(Some(job)) = db.get_resumable_batch_job() {
                    let _ = db.dismiss_batch_job(job.id);
                }
            }
            w.set_health_has_resumable_job(false);
        });
    }
    {
        let weak = window.as_weak();
        let job_ctrl = Arc::clone(health_job_control);
        window.on_health_pause_resume_batch(move || {
            let Some(w) = weak.upgrade() else { return };
            if let Ok(lock) = job_ctrl.lock() {
                if let Some(ref job) = *lock {
                    let next = !job.paused.load(std::sync::atomic::Ordering::Relaxed);
                    job.paused.store(next, std::sync::atomic::Ordering::Relaxed);
                    w.set_health_is_paused(next);
                }
            }
        });
    }
    {
        let weak = window.as_weak();
        let job_ctrl = Arc::clone(health_job_control);
        window.on_health_stop_batch(move || {
            let Some(w) = weak.upgrade() else { return };
            if let Ok(mut lock) = job_ctrl.lock() {
                if let Some(ref job) = *lock {
                    job.cancelled
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    job.paused
                        .store(false, std::sync::atomic::Ordering::Relaxed);
                }
                *lock = None;
            }
            w.set_health_is_running(false);
            w.set_health_current_track_text("Batch fix stopped by user.".into());
            w.set_health_elapsed_text("".into());
            w.set_health_eta_text("".into());
            w.set_lyrics_action_sticky(true);
            w.set_lyrics_action_is_busy(false);
            w.set_lyrics_action_is_error(false);
            w.set_lyrics_action_status("Batch fix stopped by user.".into());
            crate::notify_desktop("Health Repair Stopped", "Batch fix stopped by user.");
        });
    }
}

pub(crate) fn wire_health_batch_runner(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
    health_job_control: &Arc<Mutex<Option<ActiveBatchJob>>>,
) {
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let art = Arc::clone(art_loader);
        let job_ctrl = Arc::clone(health_job_control);
        window.on_health_apply_fixes(move || {
            let Some(w) = weak.upgrade() else { return };
            if w.get_health_preview_is_loading() || w.get_health_is_running() {
                return;
            }

            let preview_items: Vec<PreviewDiffItem> = {
                let model = w.get_health_preview_items();
                let count = model.row_count();
                (0..count)
                    .filter_map(|i| model.row_data(i))
                    .filter(|item| item.action_label != "View Lyrics")
                    .collect()
            };

            if preview_items.is_empty() {
                w.set_health_preview_modal_open(false);
                w.set_health_current_track_text(
                    "Nothing to apply: the preview has no fixable changes.".into(),
                );
                return;
            }

            w.set_health_preview_modal_open(false);

            let total = preview_items.len();
            let db = match open_database() {
                Ok(db) => db,
                Err(error) => {
                    set_health_terminal_state(
                        &w,
                        0,
                        0,
                        total,
                        false,
                        Some(&format!("Could not open the library database: {error}")),
                    );
                    return;
                }
            };
            let backup_enabled = w.get_settings_backup_before_overwrite();

            let drafts: Vec<BatchJobItemDraft> = preview_items
                .iter()
                .map(|item| BatchJobItemDraft {
                    audio_path: item.path.to_string(),
                    lrc_path: PathBuf::from(item.path.to_string())
                        .with_extension("lrc")
                        .to_string_lossy()
                        .to_string(),
                    artist: item.artist.to_string(),
                    title: item.title.to_string(),
                    album: String::new(),
                    issue_reason: Some(item.issue_category.to_string()),
                    diff_preview: Some(item.diff_text.to_string()),
                })
                .collect();

            let job_id = match db.create_batch_job("fix_safe_issues", "safe_issues", &drafts) {
                Ok(job_id) => job_id,
                Err(error) => {
                    set_health_terminal_state(
                        &w,
                        0,
                        0,
                        total,
                        false,
                        Some(&format!("Could not create the batch job: {error}")),
                    );
                    return;
                }
            };

            let cancelled = Arc::new(AtomicBool::new(false));
            let paused = Arc::new(AtomicBool::new(false));
            match job_ctrl.lock() {
                Ok(mut lock) => {
                    *lock = Some(ActiveBatchJob {
                        cancelled: Arc::clone(&cancelled),
                        paused: Arc::clone(&paused),
                    });
                }
                Err(_) => {
                    let _ = db.update_batch_job_status(job_id, "failed");
                    set_health_terminal_state(
                        &w,
                        0,
                        0,
                        total,
                        false,
                        Some("Could not initialize batch controls."),
                    );
                    return;
                }
            }

            w.set_health_is_running(true);
            w.set_health_is_paused(false);
            w.set_health_progress(0.0);
            w.set_health_progress_text("0 completed, 0 failed".into());
            w.set_health_elapsed_text("Elapsed: 00:00".into());
            w.set_health_eta_text("Remaining: Calculating…".into());

            spawn_apply_fixes_job(
                preview_items,
                backup_enabled,
                cancelled,
                paused,
                job_id,
                w.as_weak(),
                Arc::clone(&state),
                Arc::clone(&art),
            );
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let art = Arc::clone(art_loader);
        let job_ctrl = Arc::clone(health_job_control);
        window.on_health_resume_batch(move || {
            let Some(w) = weak.upgrade() else { return };
            let db = match open_database() {
                Ok(db) => db,
                Err(error) => {
                    set_health_terminal_state(
                        &w,
                        0,
                        0,
                        0,
                        false,
                        Some(&format!("Could not open the library database: {error}")),
                    );
                    return;
                }
            };
            let job = match db.get_resumable_batch_job() {
                Ok(Some(job)) => job,
                Ok(None) => {
                    w.set_health_current_track_text(
                        "No interrupted batch fix is available.".into(),
                    );
                    return;
                }
                Err(error) => {
                    set_health_terminal_state(
                        &w,
                        0,
                        0,
                        0,
                        false,
                        Some(&format!("Could not inspect resumable jobs: {error}")),
                    );
                    return;
                }
            };
            let all_items = match db.get_batch_job_items(job.id) {
                Ok(items) => items,
                Err(error) => {
                    set_health_terminal_state(
                        &w,
                        0,
                        0,
                        job.total_tracks,
                        false,
                        Some(&format!("Could not inspect batch results: {error}")),
                    );
                    return;
                }
            };
            let initial_completed = all_items
                .iter()
                .filter(|item| item.status == "completed")
                .count();
            let initial_failed = all_items
                .iter()
                .filter(|item| item.status == "failed")
                .count();
            let pending_items = match db.get_pending_batch_job_items(job.id) {
                Ok(items) => items,
                Err(error) => {
                    set_health_terminal_state(
                        &w,
                        initial_completed,
                        initial_failed,
                        job.total_tracks,
                        false,
                        Some(&format!("Could not load pending batch items: {error}")),
                    );
                    return;
                }
            };
            if pending_items.is_empty() {
                let final_status = if initial_failed > 0 {
                    "completed_with_errors"
                } else {
                    "completed"
                };
                let final_error = db
                    .update_batch_job_status(job.id, final_status)
                    .err()
                    .map(|error| format!("Could not finalize the batch record: {error}"));
                w.set_health_has_resumable_job(false);
                set_health_terminal_state(
                    &w,
                    initial_completed,
                    initial_failed,
                    job.total_tracks,
                    false,
                    final_error.as_deref(),
                );
                return;
            }

            let backup_enabled = w.get_settings_backup_before_overwrite();
            let cancelled = Arc::new(AtomicBool::new(false));
            let paused = Arc::new(AtomicBool::new(false));
            match job_ctrl.lock() {
                Ok(mut lock) => {
                    *lock = Some(ActiveBatchJob {
                        cancelled: Arc::clone(&cancelled),
                        paused: Arc::clone(&paused),
                    });
                }
                Err(_) => {
                    let _ = db.update_batch_job_status(job.id, "failed");
                    set_health_terminal_state(
                        &w,
                        initial_completed,
                        initial_failed,
                        job.total_tracks,
                        false,
                        Some("Could not initialize batch controls."),
                    );
                    return;
                }
            }

            let total = job.total_tracks;
            let processed = initial_completed + initial_failed;
            w.set_health_has_resumable_job(false);
            w.set_health_is_running(true);
            w.set_health_is_paused(false);
            w.set_health_progress(processed as f32 / total.max(1) as f32);
            w.set_health_progress_text(
                format!("{initial_completed} completed, {initial_failed} failed").into(),
            );
            w.set_health_elapsed_text("Elapsed: 00:00".into());
            w.set_health_eta_text("Remaining: Calculating…".into());

            spawn_resume_job(
                pending_items,
                job,
                initial_completed,
                initial_failed,
                backup_enabled,
                cancelled,
                paused,
                w.as_weak(),
                Arc::clone(&state),
                Arc::clone(&art),
            );
        });
    }
    wire_health_batch_controls(window, health_job_control);
}

// ---------------------------------------------------------------------------
// Health Audit Master Wiring
// ---------------------------------------------------------------------------

pub(crate) fn wire_health_audit(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
    health_job_control: &Arc<Mutex<Option<ActiveBatchJob>>>,
    audio: &Arc<Mutex<RodioAudioEngine>>,
    lyric_state: &Arc<Mutex<Vec<LrcLine>>>,
    waveform_cache: &WaveformCacheMap,
) {
    wire_health_navigation_and_filters(window, app_state);
    wire_health_preview(window, app_state);
    wire_health_batch_runner(window, app_state, art_loader, health_job_control);
    wire_health_mark_good(window, app_state, art_loader, audio, lyric_state);
    wire_delete_lyrics(window, app_state, art_loader, audio, lyric_state);
    wire_health_play(
        window,
        app_state,
        art_loader,
        audio,
        lyric_state,
        waveform_cache,
    );

    // Tag & Audio Health: audit tags/audio facts in the background and
    // preview the safe local fixes in the generic preview dialog
    // (kind "tag-health"; the confirm handler lives in tag_editor.rs
    // and reads the issues stashed in AppState).
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        window.on_health_tag_audit(move || {
            let Some(w) = weak.upgrade() else { return };
            let (tracks, metadata) = match state.lock() {
                Ok(guard) => (guard.all_tracks.clone(), guard.metadata.clone()),
                Err(_) => return,
            };
            if tracks.is_empty() {
                return;
            }
            w.set_lyrics_action_is_busy(true);
            w.set_lyrics_action_is_error(false);
            w.set_lyrics_action_sticky(true);
            w.set_lyrics_action_status("Auditing tags and audio…".into());
            let event_loop = weak.clone();
            let state = Arc::clone(&state);
            std::thread::spawn(move || {
                let inputs = lyrics_core::load_tag_health_inputs(&tracks, &metadata);
                let (stats, issues) = lyrics_core::audit_tag_health(&inputs);
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(w) = event_loop.upgrade() else { return };
                    w.set_lyrics_action_is_busy(false);
                    w.set_lyrics_action_sticky(false);
                    let safe_issues: Vec<_> =
                        issues.iter().filter(|issue| issue.is_safe).cloned().collect();
                    let unsafe_count = issues.len() - safe_issues.len();
                    if let Ok(mut guard) = state.lock() {
                        guard.pending_tag_health = issues.clone();
                    }
                    if safe_issues.is_empty() {
                        w.set_lyrics_action_is_error(unsafe_count > 0);
                        w.set_lyrics_action_status(
                            format!(
                                "Tag & Audio Health: {} issue(s) on {} track(s), no safe local fixes ({} need manual review).",
                                issues.len(),
                                stats.tracks_with_issues,
                                unsafe_count
                            )
                            .into(),
                        );
                        return;
                    }
                    let mut lines: Vec<String> = vec![format!(
                        "{} track(s) audited · {} with issues · {} safe fix(es) · {} manual-review issue(s)",
                        stats.total_tracks,
                        stats.tracks_with_issues,
                        safe_issues.len(),
                        unsafe_count
                    )];
                    for issue in safe_issues.iter().take(30) {
                        lines.push(format!(
                            "{} — {} [{} · {}] {}",
                            issue.artist,
                            issue.title,
                            issue.category.display_label(),
                            issue.field,
                            issue.reason
                        ));
                    }
                    if safe_issues.len() > 30 {
                        lines.push(format!(
                            "…and {} more safe fix(es)",
                            safe_issues.len() - 30
                        ));
                    }
                    w.set_preview_title("Tag & Audio Health".into());
                    w.set_preview_subtitle(
                        "Safe local fixes only (tag patches, cover shrink, loudness measurement). A tag snapshot is taken first."
                            .into(),
                    );
                    w.set_preview_lines(slint::ModelRc::new(slint::VecModel::from(
                        lines
                            .into_iter()
                            .map(slint::SharedString::from)
                            .collect::<Vec<_>>(),
                    )));
                    w.set_preview_confirm_label("Apply safe fixes".into());
                    w.set_preview_kind("tag-health".into());
                    w.set_preview_open(true);
                });
            });
        });
    }
}

/// Resolve a library track from an audio path, tolerating the case and path
/// spelling differences the Health rows can carry.
fn find_track_by_path(tracks: &[Track], audio_path: &str) -> Option<Track> {
    tracks
        .iter()
        .find(|t| {
            t.audio_path == audio_path
                || t.audio_path.eq_ignore_ascii_case(audio_path)
                || std::path::Path::new(&t.audio_path) == std::path::Path::new(audio_path)
        })
        .cloned()
        .or_else(|| {
            let target_stem = std::path::Path::new(audio_path).file_stem()?.to_str()?;
            tracks
                .iter()
                .find(|t| {
                    std::path::Path::new(&t.audio_path)
                        .file_stem()
                        .and_then(|st| st.to_str())
                        == Some(target_stem)
                })
                .cloned()
        })
}

fn apply_approval(tracks: &mut [Track], audio_path: &str) {
    if let Some(local) = tracks.iter_mut().find(|t| t.audio_path == audio_path) {
        local.audit_approved = true;
        local.status = LyricsStatus::Synced;
        local.suspicious_reason = None;
    }
}

/// Approve a song's lyrics: persist the flag, drop it from the audit warnings,
/// and refresh the open lyric surface in place when it is the loaded track.
fn mark_track_good(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    art_loader: &ArtLoader,
    audio: &Arc<Mutex<RodioAudioEngine>>,
    lyric_state: &Arc<Mutex<Vec<LrcLine>>>,
    audio_path: &str,
) {
    let found = {
        let Ok(s) = app_state.lock() else { return };
        find_track_by_path(&s.all_tracks, audio_path)
    };
    let Some(track) = found else {
        window.set_lyrics_action_sticky(false);
        window.set_lyrics_action_is_busy(false);
        window.set_lyrics_action_is_error(true);
        window.set_lyrics_action_status(
            "This song is no longer in the library. Run Refresh audit.".into(),
        );
        return;
    };

    let persisted = (|| -> Result<(), String> {
        let db = open_database()?;
        db.approve_track_audit(&track.audio_path)
            .map_err(|e| e.to_string())
    })();
    if let Err(error) = persisted {
        window.set_lyrics_action_sticky(false);
        window.set_lyrics_action_is_busy(false);
        window.set_lyrics_action_is_error(true);
        window.set_lyrics_action_status(format!("Could not mark lyrics as good: {error}").into());
        return;
    }

    if let Ok(mut s) = app_state.lock() {
        apply_approval(&mut s.all_tracks, &track.audio_path);
    }
    load_library_into_ui(window, app_state, art_loader);

    // Only the surface that is showing this exact song has to change; any other
    // loaded track keeps its own lyrics and banner.
    let is_loaded = audio
        .lock()
        .map(|a| a.current_path.as_deref() == Some(track.audio_path.as_str()))
        .unwrap_or(false);
    if is_loaded {
        let lyrics_visible = window.get_lyrics_visible();
        let approved = app_state
            .lock()
            .ok()
            .and_then(|s| {
                s.all_tracks
                    .iter()
                    .find(|t| t.audio_path == track.audio_path)
                    .cloned()
            })
            .unwrap_or(track);
        crate::lyrics_sync::setup_lyrics_for_track(&approved, window, lyric_state);
        window.set_lyrics_visible(lyrics_visible);
    }

    window.set_lyrics_action_sticky(false);
    window.set_lyrics_action_is_busy(false);
    window.set_lyrics_action_is_error(false);
    window.set_lyrics_action_status("Marked lyrics as good.".into());
}

fn wire_health_mark_good(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
    audio: &Arc<Mutex<RodioAudioEngine>>,
    lyric_state: &Arc<Mutex<Vec<LrcLine>>>,
) {
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let art = Arc::clone(art_loader);
        let engine = Arc::clone(audio);
        let lyrics = Arc::clone(lyric_state);
        window.on_health_mark_track_good(move |path| {
            let Some(w) = weak.upgrade() else { return };
            mark_track_good(&w, &state, &art, &engine, &lyrics, path.as_str());
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let art = Arc::clone(art_loader);
        let engine = Arc::clone(audio);
        let lyrics = Arc::clone(lyric_state);
        window.on_mark_current_lyrics_good(move || {
            let Some(w) = weak.upgrade() else { return };
            // Prefer what the player has loaded, but only if it still resolves;
            // otherwise fall back to the selected row so a stale path cannot
            // turn the panel action into an error.
            let loaded = engine.lock().ok().and_then(|a| a.current_path.clone());
            let resolved = {
                let Ok(s) = state.lock() else { return };
                loaded
                    .as_deref()
                    .and_then(|path| find_track_by_path(&s.all_tracks, path))
                    .or_else(|| {
                        let idx = s
                            .current_filtered_row
                            .and_then(|row| s.filtered_tracks.get(row).copied())?;
                        s.all_tracks.get(idx).cloned()
                    })
            };
            let Some(track) = resolved else {
                w.set_lyrics_action_sticky(false);
                w.set_lyrics_action_is_busy(false);
                w.set_lyrics_action_is_error(true);
                w.set_lyrics_action_status("No track selected.".into());
                return;
            };
            mark_track_good(&w, &state, &art, &engine, &lyrics, &track.audio_path);
        });
    }
}

/// Removes a track's lyrics file and resets everything that pointed at it: the
/// SQLite status/offset, the in-memory library, and any open lyric surface
/// showing this song. A missing file is the expected "already gone" case; any
/// other I/O error is surfaced instead of pretending the delete worked.
fn delete_lyrics_for_track(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    art_loader: &ArtLoader,
    audio: &Arc<Mutex<RodioAudioEngine>>,
    lyric_state: &Arc<Mutex<Vec<LrcLine>>>,
    track: &Track,
) {
    window.set_lyrics_action_sticky(false);
    window.set_lyrics_action_is_busy(false);

    let lrc_path = if track.lrc_path.trim().is_empty() {
        Path::new(&track.audio_path).with_extension("lrc")
    } else {
        PathBuf::from(&track.lrc_path)
    };

    match fs::remove_file(&lrc_path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            window.set_lyrics_action_sticky(false);
            window.set_lyrics_action_is_error(true);
            window.set_lyrics_action_status(
                format!(
                    "Could not delete lyrics for {} — {}: {error}",
                    track.artist, track.title
                )
                .into(),
            );
            return;
        }
    }

    let persisted = (|| -> Result<(), String> {
        let db = open_database()?;
        db.update_lyrics_status(&track.audio_path, LyricsStatus::Missing, None)
            .map_err(|e| e.to_string())?;
        db.update_track_offset(&track.audio_path, 0)
            .map_err(|e| e.to_string())
    })();
    if let Err(error) = persisted {
        window.set_lyrics_action_is_error(true);
        window.set_lyrics_action_status(format!("Could not delete lyrics: {error}").into());
        return;
    }

    let reset = {
        let Ok(mut s) = app_state.lock() else { return };
        s.all_tracks
            .iter_mut()
            .find(|t| t.audio_path == track.audio_path)
            .map(|local| {
                local.status = LyricsStatus::Missing;
                local.suspicious_reason = None;
                local.audit_approved = false;
                local.lyrics_offset_ms = 0;
                local.clone()
            })
    };
    load_library_into_ui(window, app_state, art_loader);

    // Only the surface showing this exact song has to change; a different
    // loaded track keeps its own lyrics.
    if let Some(reset) = reset {
        let is_loaded = audio
            .lock()
            .map(|a| a.current_path.as_deref() == Some(reset.audio_path.as_str()))
            .unwrap_or(false);
        if is_loaded {
            let lyrics_visible = window.get_lyrics_visible();
            window.set_lyrics_offset_ms(0);
            crate::lyrics_sync::setup_lyrics_for_track(&reset, window, lyric_state);
            window.set_lyrics_visible(lyrics_visible);
        }
    }

    window.set_lyrics_action_is_busy(false);
    window.set_lyrics_action_is_error(false);
    window.set_lyrics_action_status(
        format!("Deleted lyrics for {} — {}.", track.artist, track.title).into(),
    );
}

fn wire_delete_lyrics(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
    audio: &Arc<Mutex<RodioAudioEngine>>,
    lyric_state: &Arc<Mutex<Vec<LrcLine>>>,
) {
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let art = Arc::clone(art_loader);
        let engine = Arc::clone(audio);
        let lyrics = Arc::clone(lyric_state);
        window.on_delete_track_lyrics(move |row_idx| {
            let Some(w) = weak.upgrade() else { return };
            let track = {
                let Ok(s) = state.lock() else { return };
                s.filtered_tracks
                    .get(row_idx as usize)
                    .and_then(|&idx| s.all_tracks.get(idx))
                    .cloned()
            };
            let Some(track) = track else {
                w.set_lyrics_action_sticky(false);
                w.set_lyrics_action_is_busy(false);
                w.set_lyrics_action_is_error(true);
                w.set_lyrics_action_status("No track selected.".into());
                return;
            };
            delete_lyrics_for_track(&w, &state, &art, &engine, &lyrics, &track);
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let art = Arc::clone(art_loader);
        let engine = Arc::clone(audio);
        let lyrics = Arc::clone(lyric_state);
        window.on_health_delete_lyrics_by_path(move |path| {
            let Some(w) = weak.upgrade() else { return };
            let found = {
                let Ok(s) = state.lock() else { return };
                find_track_by_path(&s.all_tracks, path.as_str())
            };
            let Some(track) = found else {
                w.set_lyrics_action_sticky(false);
                w.set_lyrics_action_is_busy(false);
                w.set_lyrics_action_is_error(true);
                w.set_lyrics_action_status(
                    "This song is no longer in the library. Run Refresh audit.".into(),
                );
                return;
            };
            delete_lyrics_for_track(&w, &state, &art, &engine, &lyrics, &track);
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let art = Arc::clone(art_loader);
        let engine = Arc::clone(audio);
        let lyrics = Arc::clone(lyric_state);
        window.on_delete_current_lyrics(move || {
            let Some(w) = weak.upgrade() else { return };
            // Prefer what the player has loaded, but only if it still resolves;
            // otherwise fall back to the selected row like the good-mark action.
            let loaded = engine.lock().ok().and_then(|a| a.current_path.clone());
            let resolved = {
                let Ok(s) = state.lock() else { return };
                loaded
                    .as_deref()
                    .and_then(|path| find_track_by_path(&s.all_tracks, path))
                    .or_else(|| {
                        let idx = s
                            .current_filtered_row
                            .and_then(|row| s.filtered_tracks.get(row).copied())?;
                        s.all_tracks.get(idx).cloned()
                    })
            };
            let Some(track) = resolved else {
                w.set_lyrics_action_sticky(false);
                w.set_lyrics_action_is_busy(false);
                w.set_lyrics_action_is_error(true);
                w.set_lyrics_action_status("No track selected.".into());
                return;
            };
            delete_lyrics_for_track(&w, &state, &art, &engine, &lyrics, &track);
        });
    }
}

fn wire_health_play(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
    audio: &Arc<Mutex<RodioAudioEngine>>,
    lyric_state: &Arc<Mutex<Vec<LrcLine>>>,
    waveform_cache: &WaveformCacheMap,
) {
    let weak = window.as_weak();
    let state = Arc::clone(app_state);
    let engine = Arc::clone(audio);
    let lyrics = Arc::clone(lyric_state);
    let cache = Arc::clone(art_loader);
    let wf_cache = Arc::clone(waveform_cache);
    window.on_health_play_issue(move |row_idx| {
        let Some(w) = weak.upgrade() else { return };
        let issues = w.get_health_issues();
        let Some(issue) = issues.row_data(row_idx as usize) else {
            return;
        };
        let Ok(mut s) = state.lock() else { return };
        let p_str = issue.path.as_str();
        let track_info = s
            .all_tracks
            .iter()
            .enumerate()
            .find(|(_, t)| {
                t.audio_path == p_str
                    || t.audio_path.eq_ignore_ascii_case(p_str)
                    || std::path::Path::new(&t.audio_path) == std::path::Path::new(p_str)
            })
            .map(|(i, t)| (i, t.clone()))
            .or_else(|| {
                let target_stem = std::path::Path::new(p_str).file_stem()?.to_str()?;
                s.all_tracks
                    .iter()
                    .enumerate()
                    .find(|(_, t)| {
                        std::path::Path::new(&t.audio_path)
                            .file_stem()
                            .and_then(|st| st.to_str())
                            == Some(target_stem)
                    })
                    .map(|(i, t)| (i, t.clone()))
            });
        let Some((idx, track)) = track_info else {
            return;
        };
        s.current_filtered_row = s.filtered_tracks.iter().position(|&t_idx| t_idx == idx);
        drop(s);
        setup_track_for_playback(
            &track, &w, &state, &engine, &lyrics, &cache, &wf_cache, true,
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn library() -> Vec<Track> {
        [
            (LyricsStatus::Synced, None),
            (LyricsStatus::Plain, None),
            (LyricsStatus::Missing, None),
            (LyricsStatus::Suspicious, Some("Wrong song detected")),
            (LyricsStatus::Suspicious, Some("Offset: +1.20s")),
            (LyricsStatus::Suspicious, Some("Lyrics end too early")),
            (LyricsStatus::Suspicious, Some("Words out of order")),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (status, reason))| Track {
            audio_path: format!("/music/song-{i}.wav"),
            lrc_path: format!("/music/song-{i}.lrc"),
            artist: "Björk".into(),
            title: format!("Song {i}"),
            album: "Debut".into(),
            duration_seconds: Some(180.0),
            status,
            mtime: None,
            last_checked: None,
            suspicious_reason: reason.map(str::to_string),
            lyrics_offset_ms: 0,
            audit_approved: false,
        })
        .collect()
    }

    #[test]
    fn every_status_card_selects_exactly_its_songs() {
        let tracks = library();
        assert_eq!(filtered_health_tracks(&tracks, 0, "").len(), 7);
        for (filter, status, count) in [
            (1, LyricsStatus::Missing, 1),
            (5, LyricsStatus::Synced, 1),
            (6, LyricsStatus::Plain, 1),
            (7, LyricsStatus::Suspicious, 4),
        ] {
            let rows = filtered_health_tracks(&tracks, filter, "");
            assert_eq!(rows.len(), count);
            assert!(rows.iter().all(|row| row.status == status));
        }
        let (_, repair_issues) = compute_health_summary(&tracks);
        assert!(repair_issues
            .iter()
            .all(|row| row.status != LyricsStatus::Synced));
        assert!(!filtered_health_tracks(&tracks, 5, "")[0].is_safe);
    }

    #[test]
    fn category_filters_and_unicode_search_share_row_identity() {
        let tracks = library();
        for (filter, category) in [
            (2, HealthCategory::WrongSong),
            (3, HealthCategory::Offset),
            (4, HealthCategory::TooShortOrLong),
        ] {
            let rows = filtered_health_tracks(&tracks, filter, " BJÖRK ");
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].category, category);
        }
        let rows = filtered_health_tracks(&tracks, 7, "song 4");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].audio_path, tracks[4].audio_path);
        assert_eq!(filtered_health_tracks(&tracks, 5, "debut").len(), 1);
        assert!(filtered_health_tracks(&tracks, 5, "song 3").is_empty());
        assert!(filtered_health_tracks(&[], 0, "").is_empty());
    }

    #[test]
    fn health_completion_messages_report_completed_and_failed_counts() {
        assert_eq!(
            health_completion_text(7, 2, false),
            "Batch fix finished: 7 completed, 2 failed."
        );
        assert_eq!(
            health_completion_text(3, 0, true),
            "Batch fix cancelled: 3 completed, 0 failed."
        );
    }
}
