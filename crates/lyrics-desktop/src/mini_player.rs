//! Floating mini-player: a separate always-on-top window showing the
//! current track, lyric line (+ translation), seek bar and transport.
//! The main window's `mini-player-mode` property is the source of truth:
//! toggling it (player-bar button or `p` key) shows/hides this window,
//! and the playback tick mirrors state into it via `sync_mini_player`.

use crate::{play_next_track, play_prev_track, seek_to_fraction, toggle_play_pause, MainWindow};
use slint::{ComponentHandle, Model};
use std::cell::RefCell;
use std::sync::{Arc, Mutex};

thread_local! {
    static MINI_PLAYER: RefCell<Option<crate::MiniPlayerWindow>> = const { RefCell::new(None) };
}

/// Create the floating window and wire its controls to the same playback
/// functions the main window uses. Call once from `main` after
/// `wire_playback` (the window is kept in a thread-local for the process
/// lifetime; the event loop is the main thread).
pub(crate) fn wire_mini_player(
    window: &MainWindow,
    app_state: &Arc<Mutex<crate::AppState>>,
    audio: &Arc<Mutex<crate::RodioAudioEngine>>,
    lyric_state: &Arc<Mutex<Vec<lyrics_core::LrcLine>>>,
    art_loader: &Arc<crate::ArtLoader>,
    waveform_cache: &crate::WaveformCacheMap,
) {
    let mini = match crate::MiniPlayerWindow::new() {
        Ok(m) => m,
        Err(e) => {
            crate::applog_warn!("Could not create mini-player window: {e}");
            return;
        }
    };

    {
        let weak = window.as_weak();
        let engine = Arc::clone(audio);
        mini.on_play_pause(move || {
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
        mini.on_seek(move |fraction| {
            if let Some(w) = weak.upgrade() {
                seek_to_fraction(&w, &state, &engine, &lyrics, fraction);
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
        mini.on_next_track(move || {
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
        mini.on_prev_track(move || {
            if let Some(w) = weak.upgrade() {
                play_prev_track(&w, &state, &engine, &lyrics, &cache, &wf);
            }
        });
    }
    {
        let weak = window.as_weak();
        mini.on_close_mini(move || {
            if let Some(w) = weak.upgrade() {
                w.set_mini_player_mode(false);
            }
        });
    }
    {
        // Source of truth lives on the main window: mirror its mode here.
        let mini_weak = mini.as_weak();
        window.on_mini_player_mode_changed(move |enabled| {
            if let Some(m) = mini_weak.upgrade() {
                if enabled {
                    let _ = m.show();
                } else {
                    let _ = m.hide();
                }
            }
        });
    }

    MINI_PLAYER.with(|slot| {
        *slot.borrow_mut() = Some(mini);
    });
    sync_mini_player(window);
}

/// Mirror main-window playback state into the floating window. Called
/// from the 33 ms playback tick; cheap no-op while the window is absent
/// (headless tests never create it) or hidden.
pub(crate) fn sync_mini_player(window: &MainWindow) {
    if !window.get_mini_player_mode() {
        return;
    }
    MINI_PLAYER.with(|slot| {
        let binding = slot.borrow();
        let Some(mini) = binding.as_ref() else {
            return;
        };
        mini.set_track_title(window.get_track_title());
        mini.set_track_subtitle(window.get_track_subtitle());
        mini.set_is_playing(window.get_is_playing());
        mini.set_has_track(window.get_has_track());
        mini.set_progress(window.get_seek_position());
        mini.set_position_text(window.get_position_text());
        mini.set_duration_text(window.get_duration_text());
        mini.set_track_cover(window.get_track_cover());
        mini.set_has_cover(window.get_has_cover());

        let (prev, line, translation, next) = current_line_texts(window);
        if mini.get_current_line().as_str() != line.as_str() {
            mini.set_current_line(line.into());
        }
        if mini.get_current_translation().as_str() != translation.as_str() {
            mini.set_current_translation(translation.into());
        }
        if mini.get_prev_line().as_str() != prev.as_str() {
            mini.set_prev_line(prev.into());
        }
        if mini.get_next_line().as_str() != next.as_str() {
            mini.set_next_line(next.into());
        }
    });
}

/// (prev, current, current translation, next) lyric lines around the
/// active index, for the floating window's karaoke glance.
fn current_line_texts(window: &MainWindow) -> (String, String, String, String) {
    let idx = window.get_active_line_index();
    if idx < 0 {
        return (String::new(), String::new(), String::new(), String::new());
    }
    let lines = window.get_lyrics_lines();
    let text_at = |i: i32| -> String {
        if i < 0 {
            String::new()
        } else {
            lines
                .row_data(i as usize)
                .map(|l| l.text.to_string())
                .unwrap_or_default()
        }
    };
    let translation = if window.get_show_translation() {
        lines
            .row_data(idx as usize)
            .map(|l| l.translation.to_string())
            .unwrap_or_default()
    } else {
        String::new()
    };
    (
        text_at(idx - 1),
        text_at(idx),
        translation,
        text_at(idx + 1),
    )
}
