//! System tray integration: tray icon + menu (show/hide, mini-player,
//! transport, quit), close-to-tray and minimize-to-tray. Uses Slint's built-in
//! SystemTrayIcon (StatusNotifierItem on Linux, Shell_NotifyIcon on Windows,
//! NSStatusItem on macOS), so no extra platform dependencies are needed.

use crate::{
    play_next_track, play_prev_track, toggle_play_pause, AppState, ArtLoader, MainWindow,
    RodioAudioEngine, WaveformCacheMap,
};
use slint::{CloseRequestResponse, ComponentHandle};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

thread_local! {
    static TRAY: RefCell<Option<crate::AppTray>> = const { RefCell::new(None) };
}

static TRAY_ENABLED: AtomicBool = AtomicBool::new(true);
static CLOSE_TO_TRAY: AtomicBool = AtomicBool::new(true);
static MINIMIZE_TO_TRAY: AtomicBool = AtomicBool::new(true);
static WAS_MINIMIZED: AtomicBool = AtomicBool::new(false);
static QUITTING: AtomicBool = AtomicBool::new(false);

/// Apply the tray-related settings (called at startup and whenever Settings
/// are saved). Close/minimize-to-tray only make sense while the tray icon is
/// enabled, since the tray is what keeps the app reachable.
pub(crate) fn apply_settings(tray_enabled: bool, close_to_tray: bool, minimize_to_tray: bool) {
    TRAY_ENABLED.store(tray_enabled, Ordering::Relaxed);
    CLOSE_TO_TRAY.store(close_to_tray && tray_enabled, Ordering::Relaxed);
    MINIMIZE_TO_TRAY.store(minimize_to_tray && tray_enabled, Ordering::Relaxed);
    TRAY.with(|slot| {
        if let Some(tray) = slot.borrow().as_ref() {
            let _ = if tray_enabled {
                tray.show()
            } else {
                tray.hide()
            };
        }
    });
}

pub(crate) fn wire_tray(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    audio: &Arc<Mutex<RodioAudioEngine>>,
    lyric_state: &Arc<Mutex<Vec<lyrics_core::LrcLine>>>,
    art_loader: &Arc<ArtLoader>,
    waveform_cache: &WaveformCacheMap,
) {
    let settings = lyrics_core::load_settings().unwrap_or_default();
    apply_settings(
        settings.tray_enabled,
        settings.close_to_tray,
        settings.minimize_to_tray,
    );

    // Close button: hide to tray when enabled (the visible tray icon keeps the
    // event loop alive), otherwise quit the app.
    let weak_close = window.as_weak();
    window.window().on_close_requested(move || {
        if QUITTING.load(Ordering::Relaxed) {
            return CloseRequestResponse::HideWindow;
        }
        if CLOSE_TO_TRAY.load(Ordering::Relaxed) && TRAY_ENABLED.load(Ordering::Relaxed) {
            if let Some(w) = weak_close.upgrade() {
                let _ = w.hide();
                sync_tray(&w);
            }
            CloseRequestResponse::HideWindow
        } else {
            quit_app();
            CloseRequestResponse::HideWindow
        }
    });

    let tray = match crate::AppTray::new() {
        Ok(tray) => tray,
        Err(error) => {
            crate::applog_warn!("Could not create system tray icon: {error}");
            return;
        }
    };

    {
        let weak = window.as_weak();
        tray.on_toggle_window(move || {
            if let Some(w) = weak.upgrade() {
                toggle_main_window(&w);
            }
        });
    }
    {
        let weak = window.as_weak();
        tray.on_toggle_mini_player(move || {
            if let Some(w) = weak.upgrade() {
                let next = !w.get_mini_player_mode();
                w.set_mini_player_mode(next);
                sync_tray(&w);
            }
        });
    }
    {
        let weak = window.as_weak();
        let engine = Arc::clone(audio);
        tray.on_play_pause(move || {
            if let Some(w) = weak.upgrade() {
                toggle_play_pause(&w, &engine);
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let engine = Arc::clone(audio);
        let lyrics = Arc::clone(lyric_state);
        let cache = Arc::clone(art_loader);
        let wf = Arc::clone(waveform_cache);
        tray.on_next_track(move || {
            if let Some(w) = weak.upgrade() {
                play_next_track(&w, &state, &engine, &lyrics, &cache, &wf, false);
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let engine = Arc::clone(audio);
        let lyrics = Arc::clone(lyric_state);
        let cache = Arc::clone(art_loader);
        let wf = Arc::clone(waveform_cache);
        tray.on_prev_track(move || {
            if let Some(w) = weak.upgrade() {
                play_prev_track(&w, &state, &engine, &lyrics, &cache, &wf);
            }
        });
    }
    tray.on_quit(quit_app);

    if TRAY_ENABLED.load(Ordering::Relaxed) {
        let _ = tray.show();
    } else {
        let _ = tray.hide();
    }
    TRAY.with(|slot| {
        *slot.borrow_mut() = Some(tray);
    });
    sync_tray(window);
}

/// Show the main window (turning off the mini-player if it was active), or
/// hide it to the tray when it is already visible.
pub(crate) fn toggle_main_window(window: &MainWindow) {
    if window.window().is_visible() && !window.window().is_minimized() {
        let _ = window.hide();
    } else {
        show_main_window(window);
    }
    sync_tray(window);
}

pub(crate) fn show_main_window(window: &MainWindow) {
    if window.get_mini_player_mode() {
        window.set_mini_player_mode(false);
    }
    window.window().set_minimized(false);
    let _ = window.show();
    sync_tray(window);
}

pub(crate) fn quit_app() {
    QUITTING.store(true, Ordering::Relaxed);
    crate::mini_player::close_mini_player_for_quit();
    TRAY.with(|slot| {
        if let Some(tray) = slot.borrow().as_ref() {
            let _ = tray.hide();
        }
    });
    let _ = slint::quit_event_loop();
}

/// Mirror playback/window state into the tray menu and tooltip. Called from
/// the playback tick; cheap no-op while the tray is absent (headless tests).
pub(crate) fn sync_tray(window: &MainWindow) {
    // Minimize-to-tray: when the window becomes minimized and the setting is
    // on, hide it from the taskbar so it lives in the tray instead.
    let minimized = window.window().is_minimized();
    let was_minimized = WAS_MINIMIZED.swap(minimized, Ordering::Relaxed);
    if minimized
        && !was_minimized
        && MINIMIZE_TO_TRAY.load(Ordering::Relaxed)
        && TRAY_ENABLED.load(Ordering::Relaxed)
    {
        let _ = window.hide();
    }
    TRAY.with(|slot| {
        let binding = slot.borrow();
        let Some(tray) = binding.as_ref() else {
            return;
        };
        let visible = window.window().is_visible() && !window.window().is_minimized();
        if tray.get_window_visible() != visible {
            tray.set_window_visible(visible);
        }
        let mini = window.get_mini_player_mode();
        if tray.get_mini_player_active() != mini {
            tray.set_mini_player_active(mini);
        }
        let playing = window.get_is_playing();
        if tray.get_is_playing() != playing {
            tray.set_is_playing(playing);
        }
        let has_track = window.get_has_track();
        if tray.get_has_track() != has_track {
            tray.set_has_track(has_track);
        }
        let title = window.get_track_title();
        if tray.get_track_title() != title {
            tray.set_track_title(title);
        }
        let subtitle = window.get_track_subtitle();
        if tray.get_track_subtitle() != subtitle {
            tray.set_track_subtitle(subtitle);
        }
    });
}
