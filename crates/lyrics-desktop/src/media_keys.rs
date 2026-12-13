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

/// Publish the player bar's state to the platform media service.
///
/// Called from the playback timer, which is the only place that sees the
/// position, duration and play state update together. Windows and macOS handle
/// their own state through the OS APIs, so this is Linux-only for now.
pub(crate) fn sync_playback_state(window: &MainWindow) {
    #[cfg(target_os = "linux")]
    mpris::sync_from_ui(window);
    #[cfg(not(target_os = "linux"))]
    let _ = window;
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
    use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
    use std::sync::{Mutex, OnceLock};
    use zbus::blocking::connection;
    use zbus::interface;
    use zbus::zvariant::{OwnedValue, Value};

    /// The well-known name desktop environments discover the player under.
    const BUS_NAME: &str = "org.mpris.MediaPlayer2.lyrics_desktop";
    const OBJECT_PATH: &str = "/org/mpris/MediaPlayer2";
    const PLAYER_INTERFACE: &str = "org.mpris.MediaPlayer2.Player";

    /// Playback state shared with the exported properties.
    ///
    /// Desktop media widgets and MPRIS multiplexers decide whether to show a
    /// player at all from `PlaybackStatus`/`Metadata`, and emit
    /// `PropertiesChanged` to react to them. Before this existed the interface
    /// answered `Stopped` with empty metadata forever, so nothing ever listed
    /// the app and media keys had no player to route to.
    #[derive(Default)]
    struct PlayerSnapshot {
        /// 0 = Stopped, 1 = Playing, 2 = Paused.
        status: AtomicU8,
        position_ms: AtomicU64,
        duration_ms: AtomicU64,
        last_emitted_position_ms: AtomicU64,
        title: Mutex<String>,
        artist: Mutex<String>,
        album: Mutex<String>,
        /// `<audio path>\x1f<title>` of the currently published track.
        track_key: Mutex<String>,
        /// Bumped whenever a new track is loaded so MPRIS exposes a fresh
        /// `mpris:trackid` rather than seeking the widget to the old song.
        track_serial: AtomicU64,
    }

    static SNAPSHOT: OnceLock<PlayerSnapshot> = OnceLock::new();

    fn snapshot() -> &'static PlayerSnapshot {
        SNAPSHOT.get_or_init(PlayerSnapshot::default)
    }

    fn status_str(raw: u8) -> &'static str {
        match raw {
            1 => "Playing",
            2 => "Paused",
            _ => "Stopped",
        }
    }

    fn counter_secs(raw: u64) -> i64 {
        // Snapshots are stored as milliseconds; MPRIS reports whole seconds.
        (raw / 1000) as i64
    }

    /// Build the `Metadata` dictionary desktop widgets read song info from.
    /// Every entry is required for the player to be listed as a real track.
    fn metadata_dict() -> HashMap<String, OwnedValue> {
        let snap = snapshot();
        let title = snap.title.lock().map(|v| v.clone()).unwrap_or_default();
        let artist = snap.artist.lock().map(|v| v.clone()).unwrap_or_default();
        let album = snap.album.lock().map(|v| v.clone()).unwrap_or_default();
        let duration_us = snap.duration_ms.load(Ordering::Relaxed) as i64 * 1000;
        let serial = snap.track_serial.load(Ordering::Relaxed);

        let mut metadata: HashMap<String, OwnedValue> = HashMap::new();
        if let Ok(object_path) =
            zbus::zvariant::ObjectPath::try_from(format!("{OBJECT_PATH}/track/{serial}"))
        {
            metadata.insert("mpris:trackid".into(), OwnedValue::from(object_path));
        }
        metadata.insert("mpris:length".into(), OwnedValue::from(duration_us));
        metadata.insert(
            "xesam:title".into(),
            OwnedValue::from(zbus::zvariant::Str::from(title.as_str())),
        );
        if let Ok(artists) = OwnedValue::try_from(Value::from(vec![artist.as_str()])) {
            metadata.insert("xesam:artist".into(), artists);
        }
        metadata.insert(
            "xesam:album".into(),
            OwnedValue::from(zbus::zvariant::Str::from(album.as_str())),
        );
        metadata
    }

    /// Publish the current state to every MPRIS client.
    ///
    /// `PropertiesChanged` is what actually makes the desktop media widget and
    /// key router notice the player; the property getters alone are only read
    /// once at discovery.
    fn emit_changed(connection: &connection::Connection) {
        let snap = snapshot();
        let status = status_str(snap.status.load(Ordering::Relaxed));
        let mut changed: HashMap<&str, Value<'_>> = HashMap::new();
        changed.insert("PlaybackStatus", Value::from(status));
        changed.insert("Metadata", Value::from(metadata_dict()));
        changed.insert(
            "Position",
            Value::from(counter_secs(snap.position_ms.load(Ordering::Relaxed))),
        );
        if let Err(error) = connection.emit_signal(
            None::<&str>,
            OBJECT_PATH,
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
            &(PLAYER_INTERFACE, changed, Vec::<&str>::new()),
        ) {
            crate::applog_error!("media keys: could not announce playback state: {error}");
        }
    }

    /// Mirror the player bar into the MPRIS snapshot and notify clients.
    ///
    /// Runs on the playback timer, so it is cheap and only emits when the
    /// status or track identity actually changes. Position is refreshed on
    /// every status change; widgets poll or interpolate it themselves.
    pub(super) fn sync_from_ui(window: &MainWindow) {
        let Some(connection) = CONNECTION.get() else {
            return;
        };
        let snap = snapshot();

        let has_track = window.get_has_track();
        // Stop clears the playing path while leaving the track metadata on
        // screen, so a stopped player must report Stopped even though a title is
        // still displayed. Anything loaded but not playing stays "Paused" so
        // desktop widgets keep showing (and routing to) the current song instead
        // of dropping the app the moment it is paused.
        let playing_path = window.get_playing_path();
        let status: u8 = if !has_track || playing_path.is_empty() {
            0
        } else if window.get_is_playing() {
            1
        } else {
            2
        };

        let title = window.get_track_title();
        let (artist, album) = split_subtitle(
            window.get_track_subtitle().as_str(),
            &window.get_track_album(),
        );
        let duration_ms = (secs_from_text(window.get_duration_text().as_str()) * 1000.0) as u64;
        let position_ms = (window.get_seek_position() as f64
            * secs_from_text(window.get_duration_text().as_str())
            * 1000.0) as u64;

        // Metadata identity: the file path is what actually changes when the
        // user picks a different song, so it decides `mpris:trackid`.
        let key = format!("{}\u{1f}{}", playing_path, title);
        let track_changed = {
            let mut previous = snap.track_key.lock().expect("track key lock");
            if *previous == key {
                false
            } else {
                *previous = key;
                true
            }
        };

        if let Ok(mut slot) = snap.title.lock() {
            *slot = title.to_string();
        }
        if let Ok(mut slot) = snap.artist.lock() {
            *slot = artist;
        }
        if let Ok(mut slot) = snap.album.lock() {
            *slot = album;
        }
        snap.duration_ms.store(duration_ms, Ordering::Relaxed);
        snap.position_ms.store(position_ms, Ordering::Relaxed);

        let previous_status = snap.status.swap(status, Ordering::Relaxed);
        if track_changed {
            snap.track_serial.fetch_add(1, Ordering::Relaxed);
        }

        if track_changed || previous_status != status {
            emit_changed(connection);
            snap.last_emitted_position_ms
                .store(position_ms, Ordering::Relaxed);
            return;
        }

        // Same track and state: push position once a second so a seek or a
        // track that is playing shows progress in the widget. Idle players
        // emit nothing, which keeps the 33 ms UI timer off the session bus.
        if status != 0 {
            let last = snap.last_emitted_position_ms.load(Ordering::Relaxed);
            if position_ms.abs_diff(last) >= 1000 {
                snap.last_emitted_position_ms
                    .store(position_ms, Ordering::Relaxed);
                emit_changed(connection);
            }
        }
    }

    /// "0:00"-style text back into seconds for MPRIS length/position.
    fn secs_from_text(text: &str) -> f64 {
        let mut parts = text.split(':');
        let (Some(minutes), Some(seconds)) = (parts.next(), parts.next()) else {
            return 0.0;
        };
        let minutes: f64 = minutes.trim().parse().unwrap_or(0.0);
        let seconds: f64 = seconds.trim().parse().unwrap_or(0.0);
        minutes * 60.0 + seconds
    }

    /// The player subtitle is rendered as "Artist • Album"; MPRIS wants them
    /// separate, so split on the first middot and fall back to the album field.
    fn split_subtitle(subtitle: &str, album: &str) -> (String, String) {
        match subtitle.split_once('•') {
            Some((artist, rest)) => (artist.trim().to_string(), rest.trim().to_string()),
            None => (subtitle.trim().to_string(), album.to_string()),
        }
    }

    static CONNECTION: OnceLock<connection::Connection> = OnceLock::new();

    #[cfg(test)]
    mod tests {
        use super::{secs_from_text, split_subtitle, status_str};

        #[test]
        fn parses_player_timestamps() {
            assert_eq!(secs_from_text("0:00"), 0.0);
            assert_eq!(secs_from_text("1:05"), 65.0);
            assert_eq!(secs_from_text("61:01"), 3661.0);
            // The player bar shows "00:00" before a duration is known.
            assert_eq!(secs_from_text("00:00"), 0.0);
            assert_eq!(secs_from_text(""), 0.0);
        }

        #[test]
        fn splits_artist_and_album_for_metadata() {
            assert_eq!(
                split_subtitle("Aimer • Zankyo Sanka", "ignored"),
                ("Aimer".to_string(), "Zankyo Sanka".to_string())
            );
            // Subtitle without a separator falls back to the album field.
            assert_eq!(
                split_subtitle("Aimer", "Zankyo Sanka"),
                ("Aimer".to_string(), "Zankyo Sanka".to_string())
            );
        }

        #[test]
        fn reports_the_mpris_playback_status_names() {
            assert_eq!(status_str(0), "Stopped");
            assert_eq!(status_str(1), "Playing");
            assert_eq!(status_str(2), "Paused");
        }
    }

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

        #[zbus(property)]
        fn playback_status(&self) -> String {
            status_str(snapshot().status.load(Ordering::Relaxed)).into()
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

        #[zbus(property)]
        fn position(&self) -> i64 {
            counter_secs(snapshot().position_ms.load(Ordering::Relaxed))
        }

        #[zbus(property)]
        fn metadata(&self) -> HashMap<String, OwnedValue> {
            metadata_dict()
        }
    }

    pub(super) fn spawn(window: slint::Weak<MainWindow>) {
        std::thread::Builder::new()
            .name("mpris media keys".into())
            .spawn(move || {
                if let Err(error) = serve(&window) {
                    crate::applog_error!("media keys: MPRIS listener unavailable: {error}");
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
        // The playback timer needs this handle to publish property changes, and
        // the connection must stay owned for the process lifetime or the
        // exported name disappears.
        let _ = CONNECTION.set(connection);
        CONNECTION.get().expect("MPRIS connection set").closed();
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
                        crate::applog_error!(
                            "media keys: macOS media controls unavailable: {error:?}"
                        );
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
                    crate::applog_error!(
                        "media keys: could not attach macOS media controls: {error:?}"
                    );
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
