use crate::art_loader::ArtLoader;
use crate::library_model::{load_library_into_ui, open_database, AppState};
use crate::MainWindow;
use lyrics_core::{scan_directory_incremental_with_backfill, MutexExt};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

// ---------------------------------------------------------------------------
// Background Startup Scan
// ---------------------------------------------------------------------------

/// Optional loudness backfill after a scan (Settings → "Measure loudness
/// on scan"): measure up to 25 tracks that have no stored loudness yet on
/// a background thread, then reload so the LUFS column picks them up.
/// Bounded per scan so a refresh never becomes a full-library decode
/// marathon; repeat scans converge as measured tracks drop out.
pub(crate) fn spawn_loudness_backfill(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
) {
    let enabled = lyrics_core::load_settings()
        .map(|s| s.measure_loudness_on_scan)
        .unwrap_or(false);
    if !enabled {
        return;
    }
    let weak = window.as_weak();
    let state = Arc::clone(app_state);
    let cache = Arc::clone(art_loader);
    thread::spawn(move || {
        let Ok(db) = open_database() else { return };
        let meta = db.track_metadata_map().unwrap_or_default();
        let missing: Vec<String> = db
            .tracks()
            .unwrap_or_default()
            .iter()
            .filter(|t| {
                meta.get(&t.audio_path)
                    .and_then(|m| m.loudness_lufs)
                    .is_none()
            })
            .take(25)
            .map(|t| t.audio_path.clone())
            .collect();
        if missing.is_empty() {
            return;
        }
        let mut done = 0usize;
        for path in &missing {
            if let Ok(lufs) = lyrics_core::measure_loudness(std::path::Path::new(path)) {
                let _ = db.set_track_loudness(path, lufs);
                done += 1;
            }
        }
        crate::applog_info!(
            "Loudness backfill measured {done}/{} missing track(s)",
            missing.len()
        );
        if done > 0 {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = weak.upgrade() {
                    load_library_into_ui(&w, &state, &cache);
                }
            });
        }
    });
}

pub(crate) fn spawn_startup_scan(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
) {
    let event_loop = window.as_weak();
    let state = Arc::clone(app_state);
    let cache = Arc::clone(art_loader);
    thread::spawn(move || {
        let _ = (|| -> Result<(), String> {
            let db = open_database()?;
            let dirs = db.directories().map_err(|e| e.to_string())?;
            if dirs.is_empty() {
                return Ok(());
            }
            let existing_map = db.get_tracks_map().map_err(|e| e.to_string())?;
            let backfill = db.paths_missing_tag_metadata().unwrap_or_default();
            let mut any_changed = false;
            for dir in &dirs {
                if let Ok(res) = scan_directory_incremental_with_backfill(
                    dir,
                    Some(&existing_map),
                    &backfill,
                    |_, _| {},
                ) {
                    if !res.changed_tracks.is_empty() {
                        any_changed = true;
                    }
                    // Metadata rows (file size, word-timings) are emitted for
                    // every scanned track, changed or not — persist them all.
                    let _ = db.upsert_scan(&res.changed_tracks, &res.metadata);
                    let present: HashSet<String> = res
                        .all_tracks
                        .iter()
                        .map(|t| t.audio_path.clone())
                        .collect();
                    match db.prune_missing_tracks_under(std::path::Path::new(dir), &present) {
                        Ok(pruned) if pruned > 0 => {
                            any_changed = true;
                            if let Ok(mut s) = state.lock() {
                                s.last_pruned_count = pruned;
                            }
                            crate::applog_info!("Pruned {pruned} missing track(s) under {dir}");
                        }
                        Ok(_) => {}
                        Err(e) => {
                            crate::applog_warn!("Could not prune missing tracks under {dir}: {e}")
                        }
                    }
                }
            }
            if any_changed {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = event_loop.upgrade() {
                        load_library_into_ui(&w, &state, &cache);
                        spawn_loudness_backfill(&w, &state, &cache);
                    }
                });
            }
            Ok(())
        })();
    });
}

// ---------------------------------------------------------------------------
// Directory Management & Scan Wiring
// ---------------------------------------------------------------------------

pub(crate) fn wire_add_directory(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
) {
    let weak = window.as_weak();
    let state = Arc::clone(app_state);
    let cache = Arc::clone(art_loader);
    window.on_add_directory(move || {
        let Some(folder) = rfd::FileDialog::new()
            .set_title("Choose music folder")
            .pick_folder()
        else {
            return;
        };
        let Some(w) = weak.upgrade() else { return };

        // Persist and show the folder immediately so the list updates before
        // the background scan starts, and keep the dialog open throughout.
        let dirs = match (|| -> Result<Vec<String>, String> {
            let db = open_database()?;
            db.add_directory(folder.to_string_lossy().as_ref())
                .map_err(|e| e.to_string())?;
            db.directories().map_err(|e| e.to_string())
        })() {
            Ok(dirs) => dirs,
            Err(e) => {
                w.set_directories_scanning(false);
                w.set_directories_scan_status(SharedString::from(format!(
                    "Could not add folder: {e}"
                )));
                return;
            }
        };
        w.set_settings_music_dirs(ModelRc::new(VecModel::from(
            dirs.into_iter().map(SharedString::from).collect::<Vec<_>>(),
        )));
        w.set_directories_scanning(true);
        w.set_directories_scan_status(SharedString::from(format!(
            "Scanning {}…",
            folder.display()
        )));

        let event_loop = weak.clone();
        let state = Arc::clone(&state);
        let art_loader = Arc::clone(&cache);
        thread::spawn(move || {
            let result = (|| -> Result<usize, String> {
                let db = open_database()?;
                let existing_map = db.get_tracks_map().map_err(|e| e.to_string())?;
                let backfill = db.paths_missing_tag_metadata().unwrap_or_default();
                let res = scan_directory_incremental_with_backfill(
                    &folder,
                    Some(&existing_map),
                    &backfill,
                    |_, _| {},
                )
                .map_err(|e| format!("{e:?}"))?;
                db.upsert_scan(&res.changed_tracks, &res.metadata)
                    .map_err(|e| e.to_string())?;
                let present: HashSet<String> = res
                    .all_tracks
                    .iter()
                    .map(|t| t.audio_path.clone())
                    .collect();
                let pruned = db
                    .prune_missing_tracks_under(&folder, &present)
                    .unwrap_or(0);
                if pruned > 0 {
                    if let Ok(mut s) = state.lock() {
                        s.last_pruned_count = pruned;
                    }
                }
                Ok(res.all_tracks.len())
            })();
            let scan_status = match &result {
                Ok(count) => format!("Scanned {count} track(s)."),
                Err(e) => format!("Scan failed: {e}"),
            };
            if let Err(e) = &result {
                crate::applog_error!("Scan error: {e}");
            }
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = event_loop.upgrade() {
                    art_loader.reset_after_scan();
                    load_library_into_ui(&w, &state, &art_loader);
                    spawn_loudness_backfill(&w, &state, &art_loader);
                    w.set_directories_scanning(false);
                    w.set_directories_scan_status(SharedString::from(scan_status));
                }
            });
        });
    });
}

pub(crate) fn wire_refresh(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
) {
    let weak = window.as_weak();
    let state = Arc::clone(app_state);
    let cache = Arc::clone(art_loader);
    window.on_refresh(move || {
        let Some(w) = weak.upgrade() else { return };
        if w.get_is_refreshing() {
            return;
        }
        w.set_is_refreshing(true);
        w.set_refresh_progress(0.0);
        w.set_refresh_text(SharedString::from("Refreshing..."));
        w.set_directories_scanning(true);
        w.set_directories_scan_status(SharedString::from("Scanning library…"));

        let event_loop = weak.clone();
        let state = Arc::clone(&state);
        let art_loader = Arc::clone(&cache);
        thread::spawn(move || {
            let result = (|| -> Result<usize, String> {
                let db = open_database()?;
                let dirs = db.directories().map_err(|e| e.to_string())?;
                let existing_map = db.get_tracks_map().map_err(|e| e.to_string())?;
                let backfill = db.paths_missing_tag_metadata().unwrap_or_default();

                let mut all_paths = Vec::new();
                for dir in &dirs {
                    let mut dir_paths = Vec::new();
                    if lyrics_core::collect_audio_paths(std::path::Path::new(dir), &mut dir_paths)
                        .is_ok()
                    {
                        dir_paths.sort();
                        all_paths.extend(dir_paths);
                    }
                }

                let total_files = all_paths.len();
                if total_files == 0 {
                    return Ok(0);
                }

                let last_update = Arc::new(Mutex::new(std::time::Instant::now()));
                let event_loop_cb = event_loop.clone();
                let last_update_cb = Arc::clone(&last_update);

                let res = lyrics_core::scan_audio_paths_incremental_with_backfill(
                    all_paths,
                    Some(&existing_map),
                    &backfill,
                    move |idx, total| {
                        let should_update = {
                            let mut last = last_update_cb.lock_ignore_poison();
                            if idx == 0
                                || idx == total
                                || last.elapsed() >= Duration::from_millis(50)
                            {
                                *last = std::time::Instant::now();
                                true
                            } else {
                                false
                            }
                        };

                        if should_update {
                            let prog = if total > 0 {
                                idx as f32 / total as f32
                            } else {
                                1.0
                            };
                            let pct = (prog * 100.0).round() as u32;
                            let el = event_loop_cb.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(w) = el.upgrade() {
                                    w.set_refresh_progress(prog);
                                    w.set_refresh_text(SharedString::from(format!(
                                        "Refreshing... {pct}%"
                                    )));
                                    w.set_directories_scan_status(SharedString::from(format!(
                                        "Scanning library… {pct}%"
                                    )));
                                }
                            });
                        }
                    },
                );

                let _ = db.upsert_scan(&res.changed_tracks, &res.metadata);
                let present: HashSet<String> = res
                    .all_tracks
                    .iter()
                    .map(|t| t.audio_path.clone())
                    .collect();
                for dir in &dirs {
                    if let Ok(pruned) =
                        db.prune_missing_tracks_under(std::path::Path::new(dir), &present)
                    {
                        if pruned > 0 {
                            if let Ok(mut s) = state.lock() {
                                s.last_pruned_count = pruned;
                            }
                            crate::applog_info!("Pruned {pruned} missing track(s) under {dir}");
                        }
                    }
                }
                Ok(res.all_tracks.len())
            })();

            let scan_status = match &result {
                Ok(count) => format!("Scanned {count} track(s)."),
                Err(e) => format!("Scan failed: {e}"),
            };
            if let Err(e) = &result {
                crate::applog_error!("Refresh scan error: {e}");
            }

            let el = event_loop.clone();
            let st = Arc::clone(&state);
            let ac = Arc::clone(&art_loader);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = el.upgrade() {
                    art_loader.reset_after_scan();
                    load_library_into_ui(&w, &st, &ac);
                    spawn_loudness_backfill(&w, &st, &ac);
                    w.set_directories_scanning(false);
                    w.set_directories_scan_status(SharedString::from(scan_status));
                    w.set_refresh_progress(1.0);
                    w.set_refresh_text(SharedString::from("Done!"));
                }
            });

            // Keep completion state briefly visible for feedback
            thread::sleep(Duration::from_millis(700));
            let el_reset = event_loop.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = el_reset.upgrade() {
                    w.set_is_refreshing(false);
                    w.set_refresh_progress(0.0);
                    w.set_refresh_text(SharedString::from("Refresh Directory"));
                }
            });
        });
    });
}

pub(crate) fn wire_directory_dialog(window: &MainWindow) {
    {
        let weak = window.as_weak();
        window.on_manage_directories(move || {
            if let Some(w) = weak.upgrade() {
                w.set_directories_scan_status(SharedString::from(""));
                w.set_directories_open(true);
            }
        });
    }
    {
        let weak = window.as_weak();
        window.on_close_directories(move || {
            if let Some(w) = weak.upgrade() {
                w.set_directories_open(false);
                w.set_directories_scan_status(SharedString::from(""));
            }
        });
    }
    {
        let weak = window.as_weak();
        window.on_remove_directory(move |dir_idx| {
            let _ = (|| -> Result<(), String> {
                let db = open_database()?;
                let dirs = db.directories().map_err(|e| e.to_string())?;
                if let Some(path) = dirs.get(dir_idx as usize) {
                    db.remove_directory(path).map_err(|e| e.to_string())?;
                }
                let remaining = db.directories().map_err(|e| e.to_string())?;
                if let Some(w) = weak.upgrade() {
                    w.set_settings_music_dirs(ModelRc::new(VecModel::from(
                        remaining
                            .into_iter()
                            .map(SharedString::from)
                            .collect::<Vec<_>>(),
                    )));
                }
                Ok(())
            })();
        });
    }
}

/// Audio extensions the scanner indexes; a launch path with one of these
/// (and only those) is treated as "play this file" rather than a folder.
const LAUNCH_AUDIO_EXTENSIONS: &[&str] = &[
    "flac", "mp3", "m4a", "mp4", "m4b", "opus", "ogg", "oga", "wav", "wave", "wma", "aac", "aiff",
    "aif", "ape", "wv", "alac", "webm",
];

/// Handle files/folders passed on the command line ("Open with Synced
/// Lyrics" from the file manager, or `lyrics-desktop ~/Music/song.mp3`):
/// folders join the library, the first audio file starts playing. This is
/// the launch-time equivalent of drag-and-drop, which Slint cannot receive
/// from other applications on this version. Playback itself is handed to
/// the playback timer via `pending_play_path` because the audio engine is
/// not Send and so cannot move into an event-loop closure.
pub(crate) fn spawn_launch_import(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
    paths: Vec<std::path::PathBuf>,
    suppress_play_for: Option<std::path::PathBuf>,
) {
    let mut dirs: Vec<String> = Vec::new();
    let mut play_path: Option<std::path::PathBuf> = None;
    for path in &paths {
        if path.is_dir() {
            let dir = path.to_string_lossy().to_string();
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        } else if path.is_file() {
            if let Some(parent) = path.parent() {
                let dir = parent.to_string_lossy().to_string();
                if !dirs.contains(&dir) {
                    dirs.push(dir);
                }
            }
            let is_audio = path
                .extension()
                .map(|ext| {
                    LAUNCH_AUDIO_EXTENSIONS
                        .contains(&ext.to_string_lossy().to_ascii_lowercase().as_str())
                })
                .unwrap_or(false);
            // `--edit-tags <file>` launches straight into the tag editor;
            // that file must not also start playing behind the dialog.
            if is_audio && play_path.is_none() && suppress_play_for.as_ref() != Some(path) {
                play_path = Some(path.clone());
            }
        }
    }
    if dirs.is_empty() {
        return;
    }

    let event_loop = window.as_weak();
    let state = Arc::clone(app_state);
    let cache = Arc::clone(art_loader);
    thread::spawn(move || {
        let scan_result = (|| -> Result<(), String> {
            let db = open_database()?;
            for dir in &dirs {
                db.add_directory(dir).map_err(|e| e.to_string())?;
            }
            let existing_map = db.get_tracks_map().map_err(|e| e.to_string())?;
            let backfill = db.paths_missing_tag_metadata().unwrap_or_default();
            for dir in &dirs {
                if let Ok(result) = scan_directory_incremental_with_backfill(
                    dir,
                    Some(&existing_map),
                    &backfill,
                    |_, _| {},
                ) {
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
                        if let Ok(mut s) = state.lock() {
                            s.last_pruned_count = pruned;
                        }
                    }
                }
            }
            Ok(())
        })();
        if let Err(error) = &scan_result {
            crate::applog_error!("Launch import failed: {error}");
        }

        let _ = slint::invoke_from_event_loop(move || {
            let Some(w) = event_loop.upgrade() else {
                return;
            };
            cache.reset_after_scan();
            load_library_into_ui(&w, &state, &cache);
            if let Some(play_path) = play_path {
                if let Ok(mut guard) = state.lock() {
                    guard.pending_play_path = Some(play_path.to_string_lossy().to_string());
                }
            }
        });
    });
}

pub(crate) fn wire_scan_and_directories(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
) {
    wire_add_directory(window, app_state, art_loader);
    wire_refresh(window, app_state, art_loader);
    wire_directory_dialog(window);
}
