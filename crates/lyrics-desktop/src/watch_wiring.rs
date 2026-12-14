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
    match open_database() {
        Ok(db) => db
            .directories()
            .unwrap_or_default()
            .into_iter()
            .map(PathBuf::from)
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// One incremental pass over every configured directory, reusing the
/// startup-scan logic. Returns true when anything changed on disk.
fn scan_all_directories(app_state: &Arc<Mutex<AppState>>) -> bool {
    let Ok(db) = open_database() else {
        return false;
    };
    let Ok(dirs) = db.directories() else {
        return false;
    };
    let Ok(existing_map) = db.get_tracks_map() else {
        return false;
    };
    let backfill = db.paths_missing_tag_metadata().unwrap_or_default();
    let mut any_changed = false;
    for dir in &dirs {
        if let Ok(result) = lyrics_core::scan_directory_incremental_with_backfill(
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
                if let Ok(mut s) = app_state.lock() {
                    s.last_pruned_count = pruned;
                }
            }
            if !result.changed_tracks.is_empty() || pruned > 0 {
                any_changed = true;
            }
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
