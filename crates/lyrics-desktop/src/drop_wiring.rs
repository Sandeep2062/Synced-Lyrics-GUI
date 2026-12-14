//! Drag & drop: files or folders dropped on the main window are imported
//! (folders registered as library directories, files scanned individually
//! with their parent folders registered) — the same flow as Add Folder.
//!
//! Slint's `DropArea` element only receives drags started inside the app
//! on the winit backend, so OS file drops are taken from winit itself:
//! `WinitWindowAccessor::on_winit_window_event` sees winit's
//! `WindowEvent::DroppedFile` (one per file). The window has exactly one
//! such filter slot; this module owns it. Dropped paths are coalesced for
//! a moment (one OS drop arrives as a burst of per-file events) and then
//! handled together on the UI thread; the scan itself runs on a worker
//! thread like the other scans.

use crate::art_loader::ArtLoader;
use crate::library_model::{load_library_into_ui, open_database, AppState};
use crate::MainWindow;
use slint::winit_030::winit::event::WindowEvent;
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::{ComponentHandle, Timer, TimerMode};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const COALESCE: Duration = Duration::from_millis(120);

/// Audio extensions the drop filter accepts before scanning (mirrors the
/// scanner's list). Non-audio drops are reported, not silently swallowed.
const AUDIO_EXTENSIONS: &[&str] = &[
    "flac", "mp3", "m4a", "mp4", "m4b", "opus", "ogg", "oga", "wav", "wave", "wma", "aac", "aiff",
    "aif", "ape", "wv", "alac", "webm",
];

fn is_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| AUDIO_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
}

/// Split one finished drop into the work to do: folders to register +
/// scan, loose audio files to scan in place (parents registered), and
/// everything else to name back at the user. Folders are expanded by the
/// recursive directory scan, so only their own path is needed here.
fn classify_drops(paths: &[PathBuf]) -> (Vec<PathBuf>, Vec<PathBuf>, Vec<String>) {
    let mut folders = Vec::new();
    let mut files = Vec::new();
    let mut ignored = Vec::new();
    for path in paths {
        if path.is_dir() {
            folders.push(path.clone());
        } else if path.is_file() && is_audio(path) {
            files.push(path.clone());
        } else {
            ignored.push(
                path.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string()),
            );
        }
    }
    (folders, files, ignored)
}

/// Import one coalesced drop. Runs on the UI thread; the scans run on a
/// worker thread and report back through the event loop, exactly like
/// the Add Folder / Refresh flows in `scan_wiring`.
fn handle_drop(
    window: &MainWindow,
    state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
    dropped: Vec<PathBuf>,
) {
    let (folders, files, ignored) = classify_drops(&dropped);
    if folders.is_empty() && files.is_empty() {
        if let Some(first) = ignored.first() {
            window.set_directories_scanning(false);
            window.set_directories_scan_status(
                format!("Ignored drop: {first} is not an audio file or folder").into(),
            );
        }
        return;
    }

    // Register every dropped folder plus loose files' parents up front,
    // so the refresh/prune machinery treats them as library folders.
    let mut register: Vec<PathBuf> = folders.clone();
    for file in &files {
        if let Some(parent) = file.parent() {
            if !parent.as_os_str().is_empty() {
                register.push(parent.to_path_buf());
            }
        }
    }
    let registration = (|| -> Result<(), String> {
        let db = open_database().map_err(|e| e.to_string())?;
        for dir in &register {
            db.add_directory(&dir.to_string_lossy())
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    })();
    if let Err(error) = registration {
        window.set_directories_scanning(false);
        window.set_directories_scan_status(format!("Could not import drop: {error}").into());
        return;
    }

    let total = folders.len() + files.len();
    window.set_directories_scanning(true);
    window.set_directories_scan_status(format!("Importing {total} dropped item(s)…").into());

    let weak = window.as_weak();
    let state = Arc::clone(state);
    let art_loader = Arc::clone(art_loader);
    std::thread::spawn(move || {
        let result = (|| -> Result<usize, String> {
            let db = open_database().map_err(|e| e.to_string())?;
            let existing = db.get_tracks_map().map_err(|e| e.to_string())?;
            let backfill = db.paths_missing_tag_metadata().unwrap_or_default();
            let mut imported = 0usize;
            for folder in &folders {
                let res = lyrics_core::scan_directory_incremental_with_backfill(
                    folder,
                    Some(&existing),
                    &backfill,
                    |_, _| {},
                )
                .map_err(|e| format!("{e:?}"))?;
                db.upsert_scan(&res.changed_tracks, &res.metadata)
                    .map_err(|e| e.to_string())?;
                imported += res.all_tracks.len();
            }
            if !files.is_empty() {
                let res = lyrics_core::scan_audio_paths_incremental_with_backfill(
                    files.clone(),
                    Some(&existing),
                    &backfill,
                    |_, _| {},
                );
                db.upsert_scan(&res.changed_tracks, &res.metadata)
                    .map_err(|e| e.to_string())?;
                imported += res.all_tracks.len();
            }
            Ok(imported)
        })();

        let scan_status = match &result {
            Ok(count) => format!("Imported {count} track(s)."),
            Err(e) => format!("Import failed: {e}"),
        };
        if let Err(e) = &result {
            crate::applog_error!("Dropped-file import error: {e}");
        }
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(w) = weak.upgrade() {
                art_loader.reset_after_scan();
                load_library_into_ui(&w, &state, &art_loader);
                crate::scan_wiring::spawn_loudness_backfill(&w, &state, &art_loader);
                w.set_directories_scanning(false);
                w.set_directories_scan_status(scan_status.into());
            }
        });
    });
}

/// Register the window's file-drop filter. Must be called once, before
/// the window runs: a second registration would replace this one.
pub(crate) fn wire_file_drop(
    window: &MainWindow,
    state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
) {
    let pending: Rc<RefCell<Vec<PathBuf>>> = Rc::new(RefCell::new(Vec::new()));
    let timer = Rc::new(Timer::default());
    let weak = window.as_weak();
    let state = Arc::clone(state);
    let art_loader = Arc::clone(art_loader);

    window
        .window()
        .on_winit_window_event(move |_window, event| {
            if let WindowEvent::DroppedFile(path) = event {
                pending.borrow_mut().push(path.clone());
                let pending = Rc::clone(&pending);
                let state = Arc::clone(&state);
                let art_loader = Arc::clone(&art_loader);
                let weak = weak.clone();
                // Restarting postpones handling until the burst settles.
                timer.start(TimerMode::SingleShot, COALESCE, move || {
                    let Some(w) = weak.upgrade() else { return };
                    let batch = std::mem::take(&mut *pending.borrow_mut());
                    if !batch.is_empty() {
                        handle_drop(&w, &state, &art_loader, batch);
                    }
                });
            }
            EventResult::Propagate
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_drops_sorts_folders_audio_and_rest() {
        let dir = std::env::temp_dir().join("slg-drop-test");
        std::fs::create_dir_all(&dir).unwrap();
        let folder = dir.join("album");
        std::fs::create_dir_all(&folder).unwrap();
        let mp3 = dir.join("song.mp3");
        std::fs::write(&mp3, b"x").unwrap();
        let txt = dir.join("notes.txt");
        std::fs::write(&txt, b"x").unwrap();
        let missing = dir.join("gone.flac");

        let (folders, files, ignored) =
            classify_drops(&[folder.clone(), mp3.clone(), txt, missing]);
        assert_eq!(folders, vec![folder]);
        assert_eq!(files, vec![mp3]);
        assert_eq!(ignored.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
