use crate::art_loader::ArtLoader;
use crate::library_model::{load_library_into_ui, open_database, AppState};
use crate::MainWindow;
use notify::{RecursiveMode, Watcher};
use slint::ComponentHandle;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

/// How long the folder must be quiet after the last filesystem event before
/// a rescan starts. Copying a whole album produces hundreds of events; this
/// turns the burst into one incremental scan.
const QUIET_PERIOD: Duration = Duration::from_millis(1500);
/// Idle reconcile cadence: re-read the configured directories from the
/// database so folders added/removed in the GUI join/leave the watch set
/// without restarting the thread.
const RECONCILE_INTERVAL: Duration = Duration::from_secs(30);

fn configured_directories() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = match open_database() {
        Ok(db) => db
            .directories()
            .unwrap_or_default()
            .into_iter()
            .map(PathBuf::from)
            .collect(),
        Err(_) => Vec::new(),
    };
    if let Ok(settings) = lyrics_core::load_settings() {
        let inbox = settings.inbox_dir.trim();
        if !inbox.is_empty() {
            let inbox_path = PathBuf::from(inbox);
            if !dirs.contains(&inbox_path) {
                dirs.push(inbox_path);
            }
        }
    }
    dirs
}

/// Watched-folder automation for newly scanned tracks: optionally fetch
/// missing lyrics, embed a MusicBrainz cover when none exists, and
/// measure loudness (writing ReplayGain tags when that setting is on).
/// Runs on the watcher thread after the debounced scan, so a burst of
/// copied files is processed once, sequentially.
fn process_new_tracks(
    db: &lyrics_core::LibraryDb,
    new_tracks: &[lyrics_core::Track],
    settings: &lyrics_core::AppSettings,
) {
    let anything = settings.watch_auto_lyrics
        || settings.watch_auto_covers
        || settings.watch_auto_loudness;
    if !anything || new_tracks.is_empty() {
        return;
    }
    let mut rescan_paths: Vec<String> = Vec::new();
    for track in new_tracks {
        if !std::path::Path::new(&track.audio_path).is_file() {
            continue;
        }
        if settings.watch_auto_lyrics
            && track.status == lyrics_core::LyricsStatus::Missing
        {
            match crate::downloads::providers_for_settings(db, track, settings) {
                Ok(providers) if !providers.is_empty() => {
                    let (cache_ttl, negative_ttl) = settings.cache_ttls();
                    let options = lyrics_core::DownloadOptions {
                        match_threshold: lyrics_core::download::DEFAULT_MATCH_THRESHOLD,
                        dry_run: false,
                        max_threads: 4,
                        backup_before_overwrite: settings.backup_lyrics_before_overwrite,
                        fast_synced_short_circuit: true,
                        embed_lyrics_in_tags: settings.embed_lyrics_in_tags,
                        prefer_word_sync: settings.prefer_word_sync,
                        cache_ttl_secs: cache_ttl,
                        negative_cache_ttl_secs: negative_ttl,
                    };
                    match lyrics_core::download_track_with_options(
                        track,
                        lyrics_core::DownloadMode::MissingOnly,
                        &providers,
                        &std::sync::atomic::AtomicBool::new(false),
                        options,
                        |_| {},
                    ) {
                        Ok(outcome) => {
                            if !matches!(outcome, lyrics_core::DownloadOutcome::NotFound) {
                                rescan_paths.push(track.audio_path.clone());
                                let _ = db.add_history(
                                    &track.audio_path,
                                    "watch-auto-lyrics",
                                    None,
                                    "Fetched lyrics for a newly scanned file",
                                );
                            }
                        }
                        Err(error) => {
                            crate::applog_error!(
                                "Watch automation lyrics failed for {}: {error}",
                                track.audio_path
                            );
                        }
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    crate::applog_error!(
                        "Watch automation providers failed for {}: {error}",
                        track.audio_path
                    );
                }
            }
        }
        if settings.watch_auto_covers {
            let tags = lyrics_core::read_tags(&track.audio_path).unwrap_or_default();
            if tags.cover.is_none() {
                let artist = if tags.album_artist.trim().is_empty() {
                    if tags.artist.trim().is_empty() {
                        track.artist.as_str()
                    } else {
                        tags.artist.as_str()
                    }
                } else {
                    tags.album_artist.as_str()
                };
                let album = if tags.album.trim().is_empty() {
                    track.album.as_str()
                } else {
                    tags.album.as_str()
                };
                if let Ok(Some(bytes)) = lyrics_core::fetch_cover_art(artist, album) {
                    if lyrics_core::replace_embedded_cover(&track.audio_path, &bytes).is_ok() {
                        rescan_paths.push(track.audio_path.clone());
                        let _ = db.add_history(
                            &track.audio_path,
                            "watch-auto-cover",
                            None,
                            "Fetched MusicBrainz cover for a newly scanned file",
                        );
                    }
                }
            }
        }
        if settings.watch_auto_loudness {
            match lyrics_core::measure_loudness_detailed(std::path::Path::new(
                &track.audio_path,
            )) {
                Ok(measurement) => {
                    let _ = db.set_track_loudness(
                        &track.audio_path,
                        measurement.integrated_lufs,
                    );
                    if settings.write_replaygain_tags {
                        let _ = lyrics_core::write_replay_gain(
                            &track.audio_path,
                            &lyrics_core::ReplayGainValues {
                                track_gain_db: Some(-14.0 - measurement.integrated_lufs),
                                track_peak: Some(measurement.peak_linear),
                                album_gain_db: None,
                                album_peak: None,
                            },
                        );
                    }
                }
                Err(error) => {
                    crate::applog_error!(
                        "Watch automation loudness failed for {}: {error}",
                        track.audio_path
                    );
                }
            }
        }
    }
    if !rescan_paths.is_empty() {
        if let Ok(existing) = db.get_tracks_map() {
            let path_bufs: Vec<PathBuf> = rescan_paths.iter().map(PathBuf::from).collect();
            let result =
                lyrics_core::scan_audio_paths_incremental(path_bufs, Some(&existing), |_, _| {});
            let _ = db.upsert_scan(&result.changed_tracks, &result.metadata);
        }
    }
}

/// One incremental pass over every configured directory, reusing the
/// startup-scan logic. Returns true when anything changed on disk.
fn scan_all_directories(app_state: &Arc<Mutex<AppState>>) -> bool {
    let Ok(db) = open_database() else {
        return false;
    };
    // Library folders plus the optional inbox folder (watched and
    // scanned like a library folder so its files can be auto-processed
    // and then organized).
    let dirs = configured_directories();
    let Ok(existing_map) = db.get_tracks_map() else {
        return false;
    };
    let backfill = db.paths_missing_tag_metadata().unwrap_or_default();
    let mut any_changed = false;
    let mut new_tracks: Vec<lyrics_core::Track> = Vec::new();
    for dir in &dirs {
        if let Ok(result) = lyrics_core::scan_directory_incremental_with_backfill(
            dir,
            Some(&existing_map),
            &backfill,
            |_, _| {},
        ) {
            for track in &result.changed_tracks {
                if !existing_map.contains_key(&track.audio_path) {
                    new_tracks.push(track.clone());
                }
            }
            let _ = db.upsert_scan(&result.changed_tracks, &result.metadata);
            let present: HashSet<String> = result
                .all_tracks
                .iter()
                .map(|t| t.audio_path.clone())
                .collect();
            let pruned = db
                .prune_missing_tracks_under(std::path::Path::new(dir), &present)
                .unwrap_or(0);
            if pruned > 0 {
                if let Ok(mut s) = app_state.lock() {
                    s.last_pruned_count = pruned;
                }
            }
            if !result.changed_tracks.is_empty() || pruned > 0 {
                any_changed = true;
            }
        }
    }
    if !new_tracks.is_empty() {
        if let Ok(settings) = lyrics_core::load_settings() {
            process_new_tracks(&db, &new_tracks, &settings);
        }
    }
    any_changed
}

/// Watch the library folders and rescan incrementally when files change
/// underneath the app (new downloads, files copied in, tags edited by
/// another tool). The watcher lives on its own thread, which also owns the
/// `notify` watcher so it stays alive for the app's lifetime; after each
/// scan it hops back to the UI thread through the event loop, exactly like
/// the startup scan.
pub(crate) fn spawn_folder_watcher(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
) {
    let event_loop = window.as_weak();
    let state = Arc::clone(app_state);
    let cache = Arc::clone(art_loader);

    thread::spawn(move || {
        let (tx, rx) = mpsc::channel::<()>();
        let mut watcher =
            match notify::recommended_watcher(move |event: Result<notify::Event, notify::Error>| {
                // Any event kind counts: creates, writes and removals all mean
                // the incremental scan should re-check its mtime diff.
                if event.is_ok() {
                    let _ = tx.send(());
                }
            }) {
                Ok(watcher) => watcher,
                Err(error) => {
                    crate::applog_error!("Folder watcher unavailable: {error}");
                    return;
                }
            };

        let mut watched: Vec<PathBuf> = Vec::new();
        let reconcile = |watcher: &mut notify::RecommendedWatcher, watched: &mut Vec<PathBuf>| {
            let dirs = configured_directories();
            for dir in &dirs {
                if !watched.contains(dir)
                    && dir.is_dir()
                    && watcher.watch(dir, RecursiveMode::Recursive).is_ok()
                {
                    watched.push(dir.clone());
                }
            }
            watched.retain(|dir| {
                if dirs.contains(dir) {
                    true
                } else {
                    let _ = watcher.unwatch(dir);
                    false
                }
            });
        };
        reconcile(&mut watcher, &mut watched);

        loop {
            // Wait for the first event, but wake periodically anyway so
            // directory-list changes are picked up while idle.
            let first = rx.recv_timeout(RECONCILE_INTERVAL);
            match first {
                Ok(()) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    reconcile(&mut watcher, &mut watched);
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }

            // Debounce: drain events until the folder has been quiet for
            // QUIET_PERIOD, so one burst of writes costs one scan.
            loop {
                match rx.recv_timeout(QUIET_PERIOD) {
                    Ok(()) => continue,
                    Err(mpsc::RecvTimeoutError::Timeout) => break,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }

            if scan_all_directories(&state) {
                let event_loop = event_loop.clone();
                let state = Arc::clone(&state);
                let cache = Arc::clone(&cache);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = event_loop.upgrade() {
                        load_library_into_ui(&w, &state, &cache);
                    }
                });
            }
            reconcile(&mut watcher, &mut watched);
        }
    });
}
