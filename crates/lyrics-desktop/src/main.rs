#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

slint::include_modules!();

mod applog;
mod art_loader;
mod audio_source;
pub(crate) use art_loader::*;
mod library_model;
pub(crate) use library_model::*;
mod playback;
pub(crate) use playback::*;
mod lyrics_sync;
mod mini_player;
pub(crate) use lyrics_sync::*;
mod lyrics_chooser;
pub(crate) use lyrics_chooser::*;
mod lyrics_editor;
pub(crate) use lyrics_editor::*;
mod tag_editor;
pub(crate) use tag_editor::*;
mod library_tools_wiring;
pub(crate) use library_tools_wiring::*;
mod downloads;
pub(crate) use downloads::*;
mod cover_fetch;
mod health_wiring;
mod tray;
pub(crate) use health_wiring::*;
#[allow(dead_code)]
mod notifications;
#[allow(unused_imports)]
pub(crate) use notifications::*;
#[cfg(target_os = "linux")]
mod linux_desktop;
mod logs_wiring;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod media_keys;
mod settings_wiring;
mod update_install;
mod watch_wiring;
pub(crate) use settings_wiring::*;
pub(crate) use watch_wiring::*;
mod scan_wiring;
pub(crate) use scan_wiring::*;
mod drop_wiring;

use lyrics_core::{load_settings, AudioEngine, LrcLine};
use slint::{Model, ModelRc, VecModel};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

fn main() -> Result<(), slint::PlatformError> {
    lyrics_core::setup_panic_hook();
    applog::init();
    crate::applog_info!(
        "Synced Lyrics GUI starting (version {})",
        env!("CARGO_PKG_VERSION")
    );
    // Files/folders from the command line ("Open with" in the file manager):
    // folders join the library and the first audio file starts playing.
    // `--edit-tags <file>` (the shell context-menu verbs on Windows/Linux/
    // macOS) instead opens that file straight in the tag editor.
    let mut launch_paths: Vec<std::path::PathBuf> = Vec::new();
    let mut edit_tags_path: Option<std::path::PathBuf> = None;
    let mut edit_tags_next = false;
    for arg in std::env::args_os().skip(1) {
        let text = arg.to_string_lossy();
        if edit_tags_next {
            edit_tags_next = false;
            let path = std::path::PathBuf::from(&arg);
            if path.exists() {
                edit_tags_path = Some(path.clone());
                launch_paths.push(path);
            }
            continue;
        }
        if text == "--edit-tags" || text == "--tag-editor" {
            edit_tags_next = true;
            continue;
        }
        if let Some(rest) = text.strip_prefix("--edit-tags=") {
            let path = std::path::PathBuf::from(rest);
            if path.exists() {
                edit_tags_path = Some(path.clone());
                launch_paths.push(path);
            }
            continue;
        }
        let path = std::path::PathBuf::from(&arg);
        if path.exists() {
            launch_paths.push(path);
        }
    }
    #[cfg(target_os = "linux")]
    linux_desktop::ensure_desktop_integration();
    let window = MainWindow::new()?;
    #[allow(clippy::arc_with_non_send_sync)]
    let audio = Arc::new(Mutex::new(RodioAudioEngine::new()));
    let lyric_state = Arc::new(Mutex::new(Vec::<LrcLine>::new()));
    let app_state = Arc::new(Mutex::new(AppState::new()));
    let art_loader = Arc::new(ArtLoader::new());
    art_loader.spawn_workers(window.as_weak());
    let waveform_cache: WaveformCacheMap = Arc::new(Mutex::new(HashMap::new()));
    let batch_job_control: Arc<Mutex<Option<ActiveBatchJob>>> = Arc::new(Mutex::new(None));
    let health_job_control: Arc<Mutex<Option<ActiveBatchJob>>> = Arc::new(Mutex::new(None));
    let cover_job_control: Arc<Mutex<Option<cover_fetch::ActiveCoverJob>>> =
        Arc::new(Mutex::new(None));

    // Set initial default waveform in UI
    window.set_waveform_data(ModelRc::new(VecModel::from(default_waveform())));

    // Load settings into UI
    let settings = load_settings().unwrap_or_default();
    apply_settings_to_ui(&window, &settings);
    if let Ok(mut state) = app_state.lock() {
        state.radio_mode = settings.radio_mode;
    }
    if let Ok(mut eng) = audio.lock() {
        if settings.muted {
            eng.set_volume(0.0);
        } else {
            eng.set_volume(settings.volume);
        }
        let speed = if settings.playback_speed.is_finite() {
            settings.playback_speed.clamp(0.5, 2.0)
        } else {
            1.0
        };
        eng.set_speed(speed);
    }

    // Load saved library immediately
    load_library_into_ui(&window, &app_state, &art_loader);

    // Nothing can be done in an empty library, so on a first run (or after every
    // folder has been removed) the directory picker opens itself. It stays open
    // after a folder is added so more folders can be added or rescanned, and
    // closes only when the user clicks Done or presses Escape.
    if window.get_settings_music_dirs().row_count() == 0 && launch_paths.is_empty() {
        window.set_directories_open(true);
    }

    // Automatically scan library in background on open if enabled in settings
    if settings.scan_on_startup {
        spawn_startup_scan(&window, &app_state, &art_loader);
    }

    // -----------------------------------------------------------------------
    // Playback engine, waveforms, controls & timer
    // -----------------------------------------------------------------------
    let _position_timer = wire_playback(
        &window,
        &app_state,
        &audio,
        &lyric_state,
        &art_loader,
        &waveform_cache,
    );

    // Floating mini-player window (shown when mini-player mode toggles on).
    mini_player::wire_mini_player(
        &window,
        &app_state,
        &audio,
        &lyric_state,
        &art_loader,
        &waveform_cache,
    );

    // Watch the library folders so music added by other tools appears
    // without a manual refresh, and import anything passed on the command
    // line (see spawn_launch_import).
    spawn_folder_watcher(&window, &app_state, &art_loader);
    if !launch_paths.is_empty() {
        if let Some(path) = &edit_tags_path {
            if let Ok(mut guard) = app_state.lock() {
                guard.pending_tag_path = Some(path.to_string_lossy().into_owned());
            }
        }
        spawn_launch_import(
            &window,
            &app_state,
            &art_loader,
            launch_paths,
            edit_tags_path.clone(),
        );
    }

    wire_scan_and_directories(&window, &app_state, &art_loader);
    drop_wiring::wire_file_drop(&window, &app_state, &art_loader);

    // -----------------------------------------------------------------------
    // Batch Download & Track Fetch / Identification
    // -----------------------------------------------------------------------
    wire_downloads(
        &window,
        &app_state,
        &audio,
        &art_loader,
        &batch_job_control,
        &lyric_state,
    );

    // Batch cover fetch (multi-source, background job with its own dialog/pill).
    cover_fetch::wire_cover_fetch(&window, &app_state, &art_loader, &cover_job_control);

    // -----------------------------------------------------------------------
    // Library Health View: Audits, safe fixes, preview diff, result logs & crash resumption
    // -----------------------------------------------------------------------
    wire_health_audit(
        &window,
        &app_state,
        &art_loader,
        &health_job_control,
        &audio,
        &lyric_state,
        &waveform_cache,
    );

    // -----------------------------------------------------------------------
    // Search and filter
    // -----------------------------------------------------------------------
    wire_search_and_filters(&window, &app_state, &art_loader);
    wire_favorites(&window, &app_state, &art_loader);
    wire_ratings(&window, &app_state, &art_loader);
    wire_track_selection(&window, &app_state, &art_loader);
    crate::logs_wiring::wire_logs_view(&window);

    // -----------------------------------------------------------------------
    // Lyrics: synchronization, offsets, clipboard & fixing
    // -----------------------------------------------------------------------
    wire_lyrics_sync(
        &window,
        &app_state,
        &audio,
        &lyric_state,
        &art_loader,
        &waveform_cache,
    );

    // Multi-provider lyrics chooser: show every provider's answer and let the
    // user pick one before anything is written to disk. The returned timer
    // drives the audition preview, so it must outlive `main`.
    let _chooser_timer = wire_lyrics_chooser(&window, &app_state, &audio, &art_loader);

    // Dedicated LRCGET-style lyrics editor: edit plain & synced lyrics. Its
    // audition timer must outlive `main` just like the chooser's.
    let _editor_timer = wire_lyrics_editor(&window, &app_state, &audio, &art_loader, &lyric_state);

    // Mp3tag-style tag editor. Its poll timer (for `--edit-tags` launches)
    // must outlive `main` like the chooser's does.
    let _tag_editor_timer = wire_tag_editor(&window, &app_state, &audio, &art_loader);

    // Restore Center, listening insights, online playlist import, and
    // the organizer launcher (dialogs with their own callbacks).
    wire_library_tools(&window, &app_state, &art_loader);

    // -----------------------------------------------------------------------
    // Albums and Artists views
    // -----------------------------------------------------------------------
    wire_album_and_artist_views(&window, &app_state, &art_loader);
    wire_browse_and_smart_views(&window, &app_state, &art_loader);

    // -----------------------------------------------------------------------
    // Settings and Updates
    // -----------------------------------------------------------------------
    wire_settings_and_updates(&window);

    // System tray icon + menu, close-to-tray and minimize-to-tray.
    tray::wire_tray(
        &window,
        &app_state,
        &audio,
        &lyric_state,
        &art_loader,
        &waveform_cache,
    );

    // Every view is wired and the saved library is already in the model. Only
    // now is the window shown, so the first frame is the real UI rather than a
    // white rectangle while the database and covers load.
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    media_keys::spawn_media_key_listener(window.as_weak());

    // Ask for the first frame while every model is already populated, then show
    // the window. This avoids the blank white surface the OS would otherwise
    // display between window creation and the renderer's first paint.
    window.window().request_redraw();
    window.show()?;
    window.run()
}
#[cfg(test)]
mod ui_audit;

#[cfg(test)]
pub(crate) mod ui_snapshot;

#[cfg(test)]
mod headless_tests;
