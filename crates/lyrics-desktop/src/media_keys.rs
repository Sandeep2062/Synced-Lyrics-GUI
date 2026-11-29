//! Global media-key support.
//!
//! The app's own keyboard shortcuts only fire while the window has focus. Media
//! keys on a keyboard should work from anywhere, so each platform listens for
//! them system-wide on a small background thread and forwards them to the UI
//! thread through the normal Slint callbacks.
//!
//! - Windows registers the keys with `RegisterHotKey` and pumps the thread's
//!   message queue.
//! - Linux and the BSDs route the keys through MPRIS on the session bus, so the
//!   app exports `org.mpris.MediaPlayer2` using the pure-Rust `zbus` backend
//!   (no C `libdbus` needed). Wayland and X11 desktop environments both send
//!   `PlayPause`, `Play`, `Pause`, `Stop`, `Next` and `Previous` there.
//! - macOS attaches to `MPRemoteCommandCenter` through `souvlaki`, which also
//!   wires up the Now Playing tile in Control Center.

use crate::MainWindow;

/// A media key press, normalised across platforms.
///
/// `Play` and `Pause` come from remote commands that distinguish them (macOS
/// `MPRemoteCommandCenter`, MPRIS); Windows keyboards only send a single
/// Play/Pause key, so those two variants are never raised there.
#[cfg_attr(windows, allow(dead_code))]
#[derive(Clone, Copy)]
enum MediaAction {
    Toggle,
    Play,
    Pause,
    Stop,
    Next,
    Previous,
}

/// Queue a media key on the UI thread, where `dispatch_media_action` runs.
fn send_to_ui(window: &slint::Weak<MainWindow>, action: MediaAction) {
    let weak = window.clone();
    let _ = slint::invoke_from_event_loop(move || dispatch_media_action(&weak, action));
}

/// Apply a media key to the player the user is actually looking at: while the
/// editor is open it owns the audition player, so the media key should drive
/// that audition, not the main player behind the overlay.
fn dispatch_media_action(window: &slint::Weak<MainWindow>, action: MediaAction) {
    let Some(w) = window.upgrade() else { return };
    match action {
        MediaAction::Toggle => {
            if w.get_editor_open() {
                w.invoke_editor_toggle_play();
            } else {
                w.invoke_play_pause();
            }
        }
        MediaAction::Play => {
            if w.get_editor_open() && !w.get_editor_is_playing() {
                w.invoke_editor_toggle_play();
            } else if !w.get_editor_open() && !w.get_is_playing() {
                w.invoke_play_pause();
            }
        }
        MediaAction::Pause => {
            if w.get_editor_open() && w.get_editor_is_playing() {
                w.invoke_editor_toggle_play();
            } else if !w.get_editor_open() && w.get_is_playing() {
                w.invoke_play_pause();
            }
        }
        MediaAction::Stop => {
            if w.get_editor_open() && w.get_editor_is_playing() {
                w.invoke_editor_toggle_play();
            } else {
                w.invoke_stop_playback();
            }
        }
        MediaAction::Next => w.invoke_next_track(),
        MediaAction::Previous => w.invoke_prev_track(),
    }
}

pub(crate) fn spawn_media_key_listener(window: slint::Weak<MainWindow>) {
    #[cfg(windows)]
    windows::spawn(window);
    #[cfg(target_os = "linux")]
    mpris::spawn(window);
    #[cfg(target_os = "macos")]
    macos::spawn(window);
}

#[cfg(windows)]
mod windows {
    use super::{send_to_ui, MediaAction};
    use crate::MainWindow;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::RegisterHotKey;
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetMessageW, MSG, WM_HOTKEY};

    const VK_MEDIA_NEXT_TRACK: u32 = 0xB0;
    const VK_MEDIA_PREV_TRACK: u32 = 0xB1;
    const VK_MEDIA_STOP: u32 = 0xB2;
    const VK_MEDIA_PLAY_PAUSE: u32 = 0xB3;

    const ID_PLAY_PAUSE: i32 = 1;
    const ID_STOP: i32 = 2;
    const ID_NEXT: i32 = 3;
    const ID_PREV: i32 = 4;

    pub(super) fn spawn(window: slint::Weak<MainWindow>) {
        std::thread::spawn(move || unsafe {
            // A null window registers the hot keys against this thread's message
            // queue, which is pumped below.
            let _ = RegisterHotKey(std::ptr::null_mut(), ID_PLAY_PAUSE, 0, VK_MEDIA_PLAY_PAUSE);
            let _ = RegisterHotKey(std::ptr::null_mut(), ID_STOP, 0, VK_MEDIA_STOP);
            let _ = RegisterHotKey(std::ptr::null_mut(), ID_NEXT, 0, VK_MEDIA_NEXT_TRACK);
            let _ = RegisterHotKey(std::ptr::null_mut(), ID_PREV, 0, VK_MEDIA_PREV_TRACK);

            let mut message: MSG = std::mem::zeroed();
            loop {
                let result = GetMessageW(&mut message, std::ptr::null_mut(), 0, 0);
                if result <= 0 {
                    break;
                }
                if message.message != WM_HOTKEY {
                    continue;
                }
                let action = match message.wParam as i32 {
                    ID_PLAY_PAUSE => MediaAction::Toggle,
                    ID_STOP => MediaAction::Stop,
                    ID_NEXT => MediaAction::Next,
                    ID_PREV => MediaAction::Previous,
                    _ => continue,
                };
                send_to_ui(&window, action);
            }
        });
    }
}

#[cfg(target_os = "linux")]
mod mpris {
    use super::{send_to_ui, MediaAction};
    use crate::MainWindow;
    use std::collections::HashMap;
    use zbus::blocking::connection;
    use zbus::interface;
    use zbus::zvariant::OwnedValue;

    /// The well-known name desktop environments discover the player under.
    const BUS_NAME: &str = "org.mpris.MediaPlayer2.lyrics_desktop";
    const OBJECT_PATH: &str = "/org/mpris/MediaPlayer2";

    struct MediaPlayer2;

    #[interface(name = "org.mpris.MediaPlayer2")]
    impl MediaPlayer2 {
        #[zbus(property(emits_changed_signal = "const"))]
        fn identity(&self) -> String {
            "Synced Lyrics".into()
        }

        #[zbus(property(emits_changed_signal = "const"))]
        fn desktop_entry(&self) -> String {
            "lyrics-desktop".into()
        }

        #[zbus(property(emits_changed_signal = "const"))]
        fn can_quit(&self) -> bool {
            false
        }

        #[zbus(property(emits_changed_signal = "const"))]
        fn can_raise(&self) -> bool {
            false
        }

        #[zbus(property(emits_changed_signal = "const"))]
        fn has_track_list(&self) -> bool {
            false
        }

        #[zbus(property(emits_changed_signal = "const"))]
        fn supported_uri_schemes(&self) -> Vec<String> {
            Vec::new()
        }

        #[zbus(property(emits_changed_signal = "const"))]
        fn supported_mime_types(&self) -> Vec<String> {
            Vec::new()
        }

        // Advertised as unsupported (CanQuit / CanRaise are false), but still
        // exported as no-ops so callers get a valid reply instead of an error.
        fn raise(&self) {}

        fn quit(&self) {}
    }

    struct MediaPlayer2Player {
        window: slint::Weak<MainWindow>,
    }

    #[interface(name = "org.mpris.MediaPlayer2.Player")]
    impl MediaPlayer2Player {
        fn play_pause(&self) {
            send_to_ui(&self.window, MediaAction::Toggle);
        }

        fn play(&self) {
            send_to_ui(&self.window, MediaAction::Play);
        }

        fn pause(&self) {
            send_to_ui(&self.window, MediaAction::Pause);
        }

        fn stop(&self) {
            send_to_ui(&self.window, MediaAction::Stop);
        }

        fn next(&self) {
            send_to_ui(&self.window, MediaAction::Next);
        }

        fn previous(&self) {
            send_to_ui(&self.window, MediaAction::Previous);
        }

        // Minimal valid stubs: the keys the app listens for never need seeking
        // or URIs, but MPRIS clients probe these and expect a reply.
        fn seek(&self, _offset: i64) {}

        fn set_position(&self, _track_id: zbus::zvariant::OwnedObjectPath, _position: i64) {}

        fn open_uri(&self, _uri: String) {}

        #[zbus(property(emits_changed_signal = "const"))]
        fn can_control(&self) -> bool {
            true
        }

        #[zbus(property(emits_changed_signal = "const"))]
        fn can_play(&self) -> bool {
            true
        }

        #[zbus(property(emits_changed_signal = "const"))]
        fn can_pause(&self) -> bool {
            true
        }

        #[zbus(property(emits_changed_signal = "const"))]
        fn can_go_next(&self) -> bool {
            true
        }

        #[zbus(property(emits_changed_signal = "const"))]
        fn can_go_previous(&self) -> bool {
            true
        }

        #[zbus(property(emits_changed_signal = "const"))]
        fn can_seek(&self) -> bool {
            false
        }

        #[zbus(property(emits_changed_signal = "const"))]
        fn playback_status(&self) -> String {
            "Stopped".into()
        }

        #[zbus(property(emits_changed_signal = "const"))]
        fn rate(&self) -> f64 {
            1.0
        }

        #[zbus(property(emits_changed_signal = "const"))]
        fn minimum_rate(&self) -> f64 {
            1.0
        }

        #[zbus(property(emits_changed_signal = "const"))]
        fn maximum_rate(&self) -> f64 {
            1.0
        }

        #[zbus(property(emits_changed_signal = "const"))]
        fn volume(&self) -> f64 {
            1.0
        }

        #[zbus(property(emits_changed_signal = "const"))]
        fn position(&self) -> i64 {
            0
        }

        #[zbus(property(emits_changed_signal = "const"))]
        fn metadata(&self) -> HashMap<String, OwnedValue> {
            HashMap::new()
        }
    }

    pub(super) fn spawn(window: slint::Weak<MainWindow>) {
        std::thread::Builder::new()
            .name("mpris media keys".into())
            .spawn(move || {
                if let Err(error) = serve(&window) {
                    eprintln!("media keys: MPRIS listener unavailable: {error}");
                }
            })
            .ok();
    }

    /// Export the MPRIS interfaces and keep the connection alive for the rest of
    /// the process. A headless session (no session bus) just errors out here and
    /// leaves keyboard shortcuts as the only way to control playback.
    fn serve(window: &slint::Weak<MainWindow>) -> zbus::Result<()> {
        let connection = connection::Builder::session()?
            .name(BUS_NAME)?
            .serve_at(OBJECT_PATH, MediaPlayer2)?
            .serve_at(
                OBJECT_PATH,
                MediaPlayer2Player {
                    window: window.clone(),
                },
            )?
            .build()?;
        connection.closed();
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{send_to_ui, MediaAction};
    use crate::MainWindow;
    use souvlaki::{MediaControlEvent, MediaControls, PlatformConfig};

    pub(super) fn spawn(window: slint::Weak<MainWindow>) {
        std::thread::Builder::new()
            .name("macos media keys".into())
            .spawn(move || {
                let mut controls = match MediaControls::new(PlatformConfig {
                    dbus_name: "lyrics_desktop",
                    display_name: "Synced Lyrics",
                    hwnd: None,
                }) {
                    Ok(controls) => controls,
                    Err(error) => {
                        eprintln!("media keys: macOS media controls unavailable: {error:?}");
                        return;
                    }
                };

                if let Err(error) = controls.attach(move |event: MediaControlEvent| {
                    let action = match event {
                        MediaControlEvent::Toggle => MediaAction::Toggle,
                        MediaControlEvent::Play => MediaAction::Play,
                        MediaControlEvent::Pause => MediaAction::Pause,
                        MediaControlEvent::Stop => MediaAction::Stop,
                        MediaControlEvent::Next => MediaAction::Next,
                        MediaControlEvent::Previous => MediaAction::Previous,
                        _ => return,
                    };
                    send_to_ui(&window, action);
                }) {
                    eprintln!("media keys: could not attach macOS media controls: {error:?}");
                    return;
                }

                // The `MPRemoteCommandCenter` targets are tied to this handle,
                // so park this thread to keep them installed for the lifetime of
                // the app instead of dropping them on return.
                loop {
                    std::thread::park();
                }
            })
            .ok();
    }
}
