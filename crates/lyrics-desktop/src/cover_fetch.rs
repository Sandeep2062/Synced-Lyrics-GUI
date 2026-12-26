//! Batch cover fetching: finds front covers for albums that have none and
//! embeds them into every track of the album. Runs as a background job with
//! its own dialog and floating pill (like the batch lyrics download), queries
//! every configured cover source in parallel per album, and skips sources that
//! keep failing so one dead host cannot stall the whole run.

use crate::library_model::CatalogHealth;
use crate::{
    format_duration_hms, format_eta_text, load_library_into_ui, AppState, ArtLoader, BatchLogEntry,
    CoverFetchStats, MainWindow,
};
use lyrics_core::{
    active_cover_sources, cover_source_label, fetch_cover_art_sources, read_tags, write_tags_patch,
    AlbumSourceCredentials, CoverAction, TagPatch, Track,
};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) struct ActiveCoverJob {
    pub(crate) cancelled: Arc<AtomicBool>,
    pub(crate) paused: Arc<AtomicBool>,
}

struct CoverAlbum {
    album: String,
    artist: String,
    tracks: Vec<Track>,
}

enum AlbumOutcome {
    Skipped,
    Filled,
    NotFound,
    Error,
}

pub(crate) fn wire_cover_fetch(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
    job_ctrl: &Arc<Mutex<Option<ActiveCoverJob>>>,
) {
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let loader = Arc::clone(art_loader);
        let job = Arc::clone(job_ctrl);
        window.on_fetch_missing_covers(move || {
            let Some(w) = weak.upgrade() else { return };
            start_cover_fetch(&w, &state, &loader, &job, None);
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let loader = Arc::clone(art_loader);
        let job = Arc::clone(job_ctrl);
        window.on_fetch_album_cover(move |album_idx| {
            let Some(w) = weak.upgrade() else { return };
            let name = w
                .get_albums()
                .row_data(album_idx as usize)
                .map(|album| album.name.to_string());
            match name {
                Some(name) => start_cover_fetch(&w, &state, &loader, &job, Some(name)),
                None => {
                    w.set_lyrics_action_is_busy(false);
                    w.set_lyrics_action_is_error(false);
                    w.set_lyrics_action_status("No album selected.".into());
                }
            }
        });
    }
    {
        let weak = window.as_weak();
        window.on_cover_fetch_close(move || {
            if let Some(w) = weak.upgrade() {
                if !w.get_cover_fetch_is_running() && w.get_cover_fetch_is_finished() {
                    w.set_cover_fetch_is_finished(false);
                    w.set_cover_fetch_pill_dismissed(true);
                }
                w.set_cover_fetch_open(false);
            }
        });
    }
    {
        let job = Arc::clone(job_ctrl);
        let weak = window.as_weak();
        window.on_cover_fetch_pause_resume(move || {
            if let Ok(lock) = job.lock() {
                if let Some(handle) = lock.as_ref() {
                    let was_paused = handle.paused.load(Ordering::Relaxed);
                    handle.paused.store(!was_paused, Ordering::Relaxed);
                    if let Some(w) = weak.upgrade() {
                        w.set_cover_fetch_is_paused(!was_paused);
                    }
                }
            }
        });
    }
    {
        let job = Arc::clone(job_ctrl);
        let weak = window.as_weak();
        window.on_cover_fetch_stop(move || {
            if let Ok(mut lock) = job.lock() {
                if let Some(handle) = lock.as_ref() {
                    handle.cancelled.store(true, Ordering::Relaxed);
                    if let Some(w) = weak.upgrade() {
                        w.set_cover_fetch_is_running(false);
                        w.set_cover_fetch_is_finished(true);
                        w.set_cover_fetch_phase_text("Stopping cover fetch…".into());
                    }
                }
                *lock = None;
            }
        });
    }
}

fn start_cover_fetch(
    window: &MainWindow,
    state: &Arc<Mutex<AppState>>,
    loader: &Arc<ArtLoader>,
    job_ctrl: &Arc<Mutex<Option<ActiveCoverJob>>>,
    only_album: Option<String>,
) {
    // One cover fetch at a time: a second click just brings the running job's
    // dialog back to the front.
    if let Ok(lock) = job_ctrl.lock() {
        if lock.is_some() {
            window.set_cover_fetch_open(true);
            return;
        }
    }
    let mut groups: Vec<CoverAlbum> = Vec::new();
    if let Ok(guard) = state.lock() {
        let mut by_album: std::collections::BTreeMap<String, (String, Vec<Track>)> =
            Default::default();
        for track in &guard.all_tracks {
            if let Some(wanted) = &only_album {
                if !track.album.eq_ignore_ascii_case(wanted) {
                    continue;
                }
            }
            let entry = by_album
                .entry(track.album.clone())
                .or_insert_with(|| (track.artist.clone(), Vec::new()));
            entry.1.push(track.clone());
        }
        groups = by_album
            .into_iter()
            .map(|(album, (artist, tracks))| CoverAlbum {
                album,
                artist,
                tracks,
            })
            .collect();
    }
    if groups.is_empty() {
        window.set_lyrics_action_is_busy(false);
        window.set_lyrics_action_is_error(false);
        window.set_lyrics_action_sticky(false);
        window.set_lyrics_action_status("No albums to fetch covers for.".into());
        return;
    }

    let total = groups.len();
    let mode_title = match &only_album {
        Some(name) => format!("Fetch Album Cover: {name}"),
        None => "Fetch Missing Covers".to_string(),
    };
    let settings = lyrics_core::load_settings().unwrap_or_default();
    let credentials = AlbumSourceCredentials::from_settings(&settings);
    let sources = active_cover_sources(&credentials);
    let source_labels: Vec<&'static str> = sources.iter().map(|s| cover_source_label(s)).collect();

    window.set_cover_fetch_mode_title(mode_title.into());
    window.set_cover_fetch_phase_text(format!("Searching {}…", source_labels.join(", ")).into());
    window.set_cover_fetch_current_album("".into());
    window.set_cover_fetch_live_status("".into());
    window.set_cover_fetch_progress(0.0);
    window.set_cover_fetch_progress_text(format!("0 / {total} albums").into());
    window.set_cover_fetch_elapsed_text("Elapsed: 00:00".into());
    window.set_cover_fetch_eta_text("Remaining: Calculating…".into());
    window.set_cover_fetch_stats(CoverFetchStats {
        total: total as i32,
        processed: 0,
        remaining: total as i32,
        filled: 0,
        not_found: 0,
        errors: 0,
    });
    let initial_logs = vec![BatchLogEntry {
        timestamp: crate::current_timestamp().into(),
        track_title: "Cover fetch".into(),
        track_artist: "".into(),
        details: format!("Sources: {}", source_labels.join(", ")).into(),
        action_text: "".into(),
        badge_text: "SCAN".into(),
        badge_type: "scan".into(),
        audio_path: "".into(),
    }];
    window.set_cover_fetch_logs(ModelRc::new(VecModel::from(initial_logs.clone())));
    window.set_cover_fetch_is_running(true);
    window.set_cover_fetch_is_paused(false);
    window.set_cover_fetch_is_finished(false);
    window.set_cover_fetch_pill_dismissed(false);
    window.set_cover_fetch_open(true);

    let cancelled = Arc::new(AtomicBool::new(false));
    let paused = Arc::new(AtomicBool::new(false));
    if let Ok(mut lock) = job_ctrl.lock() {
        *lock = Some(ActiveCoverJob {
            cancelled: Arc::clone(&cancelled),
            paused: Arc::clone(&paused),
        });
    }

    let weak = window.as_weak();
    let state = Arc::clone(state);
    let loader = Arc::clone(loader);
    let job_ctrl = Arc::clone(job_ctrl);
    thread::spawn(move || {
        run_cover_fetch(
            weak,
            state,
            loader,
            job_ctrl,
            groups,
            credentials,
            sources,
            cancelled,
            paused,
            initial_logs,
        );
    });
}

#[allow(clippy::too_many_arguments)]
fn run_cover_fetch(
    weak: slint::Weak<MainWindow>,
    state: Arc<Mutex<AppState>>,
    loader: Arc<ArtLoader>,
    job_ctrl: Arc<Mutex<Option<ActiveCoverJob>>>,
    groups: Vec<CoverAlbum>,
    credentials: AlbumSourceCredentials,
    sources: Vec<&'static str>,
    cancelled: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    initial_logs: Vec<BatchLogEntry>,
) {
    let total = groups.len();
    let active_elapsed = Arc::new(Mutex::new(Duration::ZERO));
    let processed_counter = Arc::new(AtomicUsize::new(0));
    let ticker_stop = Arc::new(AtomicBool::new(false));

    // Lightweight wall-clock ticker: owns the live Elapsed/ETA line so the
    // workers never have to touch the UI thread for timing.
    let ticker = {
        let event_loop = weak.clone();
        let active_elapsed = Arc::clone(&active_elapsed);
        let processed_counter = Arc::clone(&processed_counter);
        let ticker_stop = Arc::clone(&ticker_stop);
        let cancelled = Arc::clone(&cancelled);
        let paused = Arc::clone(&paused);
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
                    let el = event_loop.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = el.upgrade() {
                            w.set_cover_fetch_elapsed_text(elapsed_text.into());
                            w.set_cover_fetch_eta_text(eta_text.into());
                        }
                    });
                }
            }
        })
    };

    struct StopOnDrop(Arc<AtomicBool>);
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let _ticker_stop_guard = StopOnDrop(Arc::clone(&ticker_stop));

    let progress_state: Mutex<(CoverFetchStats, Vec<BatchLogEntry>)> = Mutex::new((
        CoverFetchStats {
            total: total as i32,
            processed: 0,
            remaining: total as i32,
            filled: 0,
            not_found: 0,
            errors: 0,
        },
        initial_logs,
    ));
    let health: Mutex<CatalogHealth> = Mutex::new(CatalogHealth::new());
    let next_index = AtomicUsize::new(0);
    let worker_count = 4.min(total.max(1));

    thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| loop {
                if cancelled.load(Ordering::Relaxed) {
                    break;
                }
                while paused.load(Ordering::Relaxed) && !cancelled.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(100));
                }
                if cancelled.load(Ordering::Relaxed) {
                    break;
                }
                let index = next_index.fetch_add(1, Ordering::Relaxed);
                let Some(group) = groups.get(index) else {
                    break;
                };
                process_cover_album(
                    group,
                    &credentials,
                    &sources,
                    &health,
                    &progress_state,
                    &processed_counter,
                    &weak,
                );
            });
        }
    });

    ticker_stop.store(true, Ordering::Relaxed);
    let _ = ticker.join();

    // Release the job handle so another run can start.
    if let Ok(mut lock) = job_ctrl.lock() {
        let ours = lock
            .as_ref()
            .is_some_and(|handle| Arc::ptr_eq(&handle.cancelled, &cancelled));
        if ours {
            *lock = None;
        }
    }

    let stopped = cancelled.load(Ordering::Relaxed);
    let (stats, logs) = {
        let guard = progress_state.lock().unwrap_or_else(|p| p.into_inner());
        (guard.0.clone(), guard.1.clone())
    };
    let elapsed = active_elapsed.lock().map(|d| *d).unwrap_or_default();
    let summary = if stopped {
        format!(
            "Stopped: {} filled, {} not found, {} errors ({} of {} albums)",
            stats.filled, stats.not_found, stats.errors, stats.processed, stats.total
        )
    } else {
        format!(
            "Completed: {} filled, {} not found, {} errors",
            stats.filled, stats.not_found, stats.errors
        )
    };
    let phase = if stopped {
        format!("Stopped — {summary}")
    } else {
        summary.clone()
    };
    let weak_final = weak.clone();
    let state_final = Arc::clone(&state);
    let loader_final = Arc::clone(&loader);
    let _ = slint::invoke_from_event_loop(move || {
        let Some(w) = weak_final.upgrade() else {
            return;
        };
        lyrics_core::clear_folder_art_cache();
        load_library_into_ui(&w, &state_final, &loader_final);
        w.set_cover_fetch_is_running(false);
        w.set_cover_fetch_is_paused(false);
        w.set_cover_fetch_is_finished(true);
        w.set_cover_fetch_phase_text(phase.into());
        w.set_cover_fetch_current_album("".into());
        w.set_cover_fetch_live_status("".into());
        w.set_cover_fetch_progress(1.0);
        w.set_cover_fetch_progress_text(
            format!("{} / {} albums", stats.processed, stats.total).into(),
        );
        w.set_cover_fetch_elapsed_text(
            format!("Elapsed: {}", format_duration_hms(elapsed.as_secs())).into(),
        );
        w.set_cover_fetch_eta_text("Remaining: 00:00".into());
        w.set_cover_fetch_stats(stats);
        w.set_cover_fetch_logs(ModelRc::new(VecModel::from(logs)));
    });
    crate::notify_desktop("Cover fetch complete", &summary);
}

#[allow(clippy::too_many_arguments)]
fn process_cover_album(
    group: &CoverAlbum,
    credentials: &AlbumSourceCredentials,
    sources: &[&'static str],
    health: &Mutex<CatalogHealth>,
    progress_state: &Mutex<(CoverFetchStats, Vec<BatchLogEntry>)>,
    processed_counter: &AtomicUsize,
    weak: &slint::Weak<MainWindow>,
) {
    // An album only needs a fetch when no track carries an embedded cover and
    // the folder has no cover image either.
    let needs_cover = group.tracks.iter().all(|track| {
        read_tags(&track.audio_path)
            .map(|tags| tags.cover.is_none())
            .unwrap_or(true)
            && lyrics_core::folder_cover_art(Path::new(&track.audio_path)).is_none()
    });
    if !needs_cover {
        record_album_result(
            progress_state,
            processed_counter,
            weak,
            Vec::new(),
            AlbumOutcome::Skipped,
        );
        return;
    }

    let allowed: Vec<&'static str> = {
        let guard = health.lock().unwrap_or_else(|p| p.into_inner());
        sources
            .iter()
            .copied()
            .filter(|source| guard.allows(source))
            .collect()
    };
    if allowed.is_empty() {
        let entry = cover_log_entry(
            &group.artist,
            &group.album,
            "Every cover source failed earlier in this run",
            "ERROR",
            "error",
            "Cover lookup failed",
        );
        record_album_result(
            progress_state,
            processed_counter,
            weak,
            vec![entry],
            AlbumOutcome::Error,
        );
        return;
    }

    let el = weak.clone();
    let album_label = format!("{} — {}", group.artist, group.album);
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(w) = el.upgrade() {
            w.set_cover_fetch_current_album(album_label.into());
        }
    });

    let result = fetch_cover_art_sources(&group.artist, &group.album, credentials, &allowed);

    // Update the circuit breaker for every source that was actually queried.
    let skipped: Vec<&'static str> = {
        let mut guard = health.lock().unwrap_or_else(|p| p.into_inner());
        for attempt in &result.attempts {
            let ok = attempt.outcome.is_ok();
            guard.record(attempt.source, ok);
        }
        guard.take_newly_disabled()
    };
    let mut new_logs: Vec<BatchLogEntry> = Vec::new();
    for source in skipped {
        new_logs.push(cover_log_entry(
            &format!("{} unavailable", cover_source_label(source)),
            "",
            "Skipping for the rest of this fetch",
            "SKIP",
            "scan",
            "",
        ));
    }

    if let Some((source, bytes)) = result.best() {
        let data = bytes.to_vec();
        let mut files_written = 0usize;
        for track in &group.tracks {
            if write_tags_patch(
                &track.audio_path,
                &TagPatch::default(),
                &CoverAction::Replace { data: data.clone() },
            )
            .is_ok()
            {
                files_written += 1;
            }
        }
        let label = cover_source_label(source);
        if files_written > 0 {
            new_logs.push(cover_log_entry(
                &group.artist,
                &group.album,
                &format!("Cover found on {label}"),
                "FILLED",
                "synced",
                &format!("Embedded front cover from {label} into {files_written} file(s)"),
            ));
            record_album_result(
                progress_state,
                processed_counter,
                weak,
                new_logs,
                AlbumOutcome::Filled,
            );
        } else {
            new_logs.push(cover_log_entry(
                &group.artist,
                &group.album,
                &format!("Cover found on {label} but no file could be written"),
                "ERROR",
                "error",
                "Could not embed the cover",
            ));
            record_album_result(
                progress_state,
                processed_counter,
                weak,
                new_logs,
                AlbumOutcome::Error,
            );
        }
    } else if result.all_not_found() {
        let tried: Vec<&'static str> = result
            .attempts
            .iter()
            .map(|attempt| cover_source_label(attempt.source))
            .collect();
        new_logs.push(cover_log_entry(
            &group.artist,
            &group.album,
            &format!("No cover on {}", tried.join(", ")),
            "NOT FOUND",
            "missing",
            "No matching cover found",
        ));
        record_album_result(
            progress_state,
            processed_counter,
            weak,
            new_logs,
            AlbumOutcome::NotFound,
        );
    } else {
        let details: Vec<String> = result
            .attempts
            .iter()
            .filter_map(|attempt| match &attempt.outcome {
                Err(error) => Some(format!("{}: {error}", cover_source_label(attempt.source))),
                _ => None,
            })
            .collect();
        new_logs.push(cover_log_entry(
            &group.artist,
            &group.album,
            &details.join(" · "),
            "ERROR",
            "error",
            "Cover lookup failed",
        ));
        record_album_result(
            progress_state,
            processed_counter,
            weak,
            new_logs,
            AlbumOutcome::Error,
        );
    }
}

fn record_album_result(
    progress_state: &Mutex<(CoverFetchStats, Vec<BatchLogEntry>)>,
    processed_counter: &AtomicUsize,
    weak: &slint::Weak<MainWindow>,
    new_logs: Vec<BatchLogEntry>,
    outcome: AlbumOutcome,
) {
    let (stats_snapshot, logs_snapshot) = {
        let mut guard = progress_state.lock().unwrap_or_else(|p| p.into_inner());
        let (stats, logs) = &mut *guard;
        stats.processed += 1;
        stats.remaining = (stats.total - stats.processed).max(0);
        match outcome {
            AlbumOutcome::Skipped => {}
            AlbumOutcome::Filled => stats.filled += 1,
            AlbumOutcome::NotFound => stats.not_found += 1,
            AlbumOutcome::Error => stats.errors += 1,
        }
        logs.extend(new_logs);
        if logs.len() > 600 {
            let excess = logs.len() - 600;
            logs.drain(0..excess);
        }
        (stats.clone(), logs.clone())
    };
    processed_counter.fetch_add(1, Ordering::Relaxed);
    let progress = if stats_snapshot.total > 0 {
        stats_snapshot.processed as f32 / stats_snapshot.total as f32
    } else {
        1.0
    };
    let progress_text = format!(
        "{} / {} albums",
        stats_snapshot.processed, stats_snapshot.total
    );
    let el = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(w) = el.upgrade() {
            w.set_cover_fetch_progress(progress);
            w.set_cover_fetch_progress_text(progress_text.into());
            w.set_cover_fetch_stats(stats_snapshot);
            w.set_cover_fetch_logs(ModelRc::new(VecModel::from(logs_snapshot)));
        }
    });
}

fn cover_log_entry(
    artist: &str,
    album: &str,
    details: &str,
    badge_text: &str,
    badge_type: &str,
    action_text: &str,
) -> BatchLogEntry {
    BatchLogEntry {
        timestamp: crate::current_timestamp().into(),
        track_title: album.into(),
        track_artist: artist.into(),
        details: details.into(),
        action_text: action_text.into(),
        badge_text: badge_text.into(),
        badge_type: badge_type.into(),
        audio_path: "".into(),
    }
}
