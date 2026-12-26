use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::PathBuf;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("could not determine the user home directory")]
    MissingHome,
    #[error("could not read settings: {0}")]
    Read(#[source] std::io::Error),
    #[error("could not write settings: {0}")]
    Write(#[source] std::io::Error),
    #[error("could not parse settings: {0}")]
    Parse(#[source] serde_json::Error),
    #[error("could not serialize settings: {0}")]
    Serialize(#[source] serde_json::Error),
    #[error("could not access the OS credential store: {0}")]
    Credential(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub lrclib_enabled: bool,
    pub musixmatch_enabled: bool,
    pub musixmatch_api_key: String,
    pub netease_enabled: bool,
    pub megalobiz_enabled: bool,
    pub genius_enabled: bool,
    pub lrcmux_enabled: bool,
    pub betterlyrics_enabled: bool,
    pub amll_enabled: bool,
    pub unison_enabled: bool,
    pub qqmusic_enabled: bool,
    pub genius_api_token: String,
    /// AcoustID API key for fingerprint identification (free key from
    /// acoustid.org). Stored in the OS credential store like other keys.
    #[serde(default)]
    pub acoustid_api_key: String,
    /// Discogs API token for cover/tag lookup and the Discogs album fallback
    /// (free at discogs.com/settings/developers). Credential-store backed.
    #[serde(default)]
    pub discogs_token: String,
    /// Last.fm API key for the Last.fm album fallback (free at
    /// last.fm/api/account/create). Credential-store backed.
    #[serde(default)]
    pub lastfm_api_key: String,
    /// Spotify developer app client id for the Spotify album fallback
    /// (developer.spotify.com/dashboard). Credential-store backed.
    #[serde(default)]
    pub spotify_client_id: String,
    /// Spotify developer app client secret. Credential-store backed.
    #[serde(default)]
    pub spotify_client_secret: String,
    pub lrclib_base_url: String,
    pub request_interval_secs: f64,
    pub retry_days: u32,
    pub volume: f32,
    #[serde(default)]
    pub muted: bool,
    pub window_width: u32,
    pub window_height: u32,
    pub scan_on_startup: bool,
    pub backup_lyrics_before_overwrite: bool,
    pub is_dark: bool,
    pub embed_lyrics_in_tags: bool,
    pub repeat_mode: u8,
    pub shuffle_enabled: bool,
    /// Playback speed multiplier (0.5..=2.0). Set from the player bar and
    /// restored on startup; `1.0` is real time.
    pub playback_speed: f32,
    /// Crossfade length in seconds for automatic track changes. `0.0` means
    /// gapless only (the next track is still preloaded so there is no
    /// sink/decode-start gap); values above zero overlap the two tracks.
    pub crossfade_secs: f32,
    /// Prefer word-timed (enhanced LRC `<mm:ss.xx>`) candidates over plain
    /// line-timed ones when match quality is comparable. Default on.
    #[serde(default = "default_true")]
    pub prefer_word_sync: bool,
    /// Sleep timer in minutes: `0` = off, `> 0` = stop after N minutes of
    /// playback, `-1` = stop at the end of the current track. Only the
    /// minutes value is persisted; the deadline itself is runtime state.
    #[serde(default)]
    pub sleep_timer_mins: i32,
    /// ReplayGain: apply stored per-track loudness (from `replaygain scan`)
    /// normalized to −14 LUFS during playback. Default off.
    #[serde(default)]
    pub replay_gain_enabled: bool,
    /// Show the translation sidecar line under the original lyric line in
    /// the player, mini-player and now-playing view. Default off.
    #[serde(default)]
    pub show_translation: bool,
    /// Target language code for lyric auto-translation ("es", "de", ...).
    #[serde(default = "default_translation_lang")]
    pub translation_lang: String,
    /// After a library scan (startup/refresh/add-folder), measure loudness
    /// in the background for up to 25 tracks that have none stored yet, so
    /// the LUFS column/ReplayGain fill in gradually. Default off (measuring
    /// decodes whole files).
    #[serde(default)]
    pub measure_loudness_on_scan: bool,
    /// Also write measured ReplayGain values into the audio tags (track +
    /// album gain/peak, relative to −14 LUFS) when scanning loudness or
    /// choosing "Write ReplayGain tags", instead of keeping them only in
    /// the library database. Default off.
    #[serde(default)]
    pub write_replaygain_tags: bool,
    /// Watched-folder automation: download missing lyrics for newly
    /// scanned files. Default off.
    #[serde(default)]
    pub watch_auto_lyrics: bool,
    /// Watched-folder automation: fetch a MusicBrainz cover for newly
    /// scanned files that have none. Default off.
    #[serde(default)]
    pub watch_auto_covers: bool,
    /// Watched-folder automation: measure loudness for newly scanned
    /// files (and write ReplayGain tags when that setting is on).
    /// Default off.
    #[serde(default)]
    pub watch_auto_loudness: bool,
    /// Optional extra folder treated as an inbox: watched and scanned
    /// like a library folder so its files can be processed automatically
    /// and then organized with the tag editor's organizer. Empty = off.
    #[serde(default)]
    pub inbox_dir: String,
    /// Auto-continue radio: when playback reaches the end of the queue /
    /// filtered list, keep playing similar tracks (same artist/genre/
    /// decade, highly rated) instead of stopping. Default off.
    #[serde(default)]
    pub radio_mode: bool,
    /// Show the system tray icon (Linux StatusNotifierItem, Windows
    /// notification area, macOS menu bar). Default on.
    #[serde(default = "default_true")]
    pub tray_enabled: bool,
    /// Closing the main window hides it to the tray instead of quitting.
    /// Only effective while the tray icon is enabled. Default on.
    #[serde(default = "default_true")]
    pub close_to_tray: bool,
    /// Minimizing the main window hides it to the tray instead of leaving it
    /// in the taskbar. Only effective while the tray icon is enabled. Default on.
    #[serde(default = "default_true")]
    pub minimize_to_tray: bool,
}

fn default_translation_lang() -> String {
    "es".to_string()
}

fn default_true() -> bool {
    true
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            lrclib_enabled: true,
            musixmatch_enabled: true,
            musixmatch_api_key: String::new(),
            netease_enabled: true,
            megalobiz_enabled: true,
            genius_enabled: true,
            lrcmux_enabled: true,
            betterlyrics_enabled: true,
            amll_enabled: true,
            unison_enabled: true,
            qqmusic_enabled: true,
            genius_api_token: String::new(),
            acoustid_api_key: String::new(),
            discogs_token: String::new(),
            lastfm_api_key: String::new(),
            spotify_client_id: String::new(),
            spotify_client_secret: String::new(),
            lrclib_base_url: "https://lrclib.net".to_string(),
            request_interval_secs: 0.8,
            retry_days: 14,
            volume: 0.7,
            muted: false,
            window_width: 1280,
            window_height: 820,
            scan_on_startup: false,
            backup_lyrics_before_overwrite: true,
            is_dark: true,
            embed_lyrics_in_tags: false,
            repeat_mode: 0,
            shuffle_enabled: false,
            playback_speed: 1.0,
            crossfade_secs: 0.0,
            prefer_word_sync: true,
            sleep_timer_mins: 0,
            replay_gain_enabled: false,
            show_translation: false,
            translation_lang: "es".to_string(),
            measure_loudness_on_scan: false,
            write_replaygain_tags: false,
            watch_auto_lyrics: false,
            watch_auto_covers: false,
            watch_auto_loudness: false,
            inbox_dir: String::new(),
            radio_mode: false,
            tray_enabled: true,
            close_to_tray: true,
            minimize_to_tray: true,
        }
    }
}

impl AppSettings {
    /// Cache TTLs from the cache-period setting (`retry_days`): `(positive,
    /// negative)` seconds for the shared lyrics cache. `0` is the UI's
    /// "Always" choice: positives then live for a decade, negatives are
    /// still capped at 30 days so newly-added lyrics cannot stay invisible
    /// forever.
    pub fn cache_ttls(&self) -> (u64, u64) {
        match self.retry_days {
            0 => (3_650 * 86_400, 30 * 86_400),
            days => {
                let secs = days as u64 * 86_400;
                (secs, secs)
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct LegacyConfig {
    #[serde(default)]
    api_keys: HashMap<String, String>,
    #[serde(default)]
    request_interval: Option<f64>,
    #[serde(default)]
    retry_days: Option<u32>,
    #[serde(default)]
    volume: Option<f32>,
    #[serde(default)]
    muted: Option<bool>,
    #[serde(default)]
    window_geometry: Option<String>,
}

pub fn app_data_dir() -> Result<PathBuf, ConfigError> {
    // 1. Explicit override environment variable (useful for testing & custom setups)
    if let Some(override_dir) = env::var_os("SYNCED_LYRICS_DATA_DIR") {
        return Ok(PathBuf::from(override_dir));
    }

    // 2. Portable mode: if portable marker or data directory exists next to executable
    if let Ok(exe_path) = env::current_exe() {
        if let Some(exe_dir) = exe_path.parent() {
            let portable_dir = exe_dir.join("data");
            let portable_dat = exe_dir.join("portable.dat");
            let portable_txt = exe_dir.join("portable.txt");

            if env::var_os("SYNCED_LYRICS_PORTABLE").is_some()
                || portable_dir.is_dir()
                || portable_dat.is_file()
                || portable_txt.is_file()
            {
                return Ok(portable_dir);
            }
        }
    }

    // 3. Standard system application data directories
    #[cfg(target_os = "windows")]
    if let Some(app_data) = env::var_os("APPDATA") {
        return Ok(PathBuf::from(app_data).join("SyncedLyrics"));
    }

    #[cfg(target_os = "macos")]
    if let Some(home) = home_dir() {
        return Ok(home
            .join("Library")
            .join("Application Support")
            .join("SyncedLyrics"));
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    if let Some(data_home) = env::var_os("XDG_DATA_HOME") {
        return Ok(PathBuf::from(data_home).join("synced-lyrics"));
    }

    home_dir()
        .map(|home| home.join(".local").join("share").join("synced-lyrics"))
        .ok_or(ConfigError::MissingHome)
}

/// Path of the shared library database (`library.sqlite3`).
pub fn library_db_path() -> Result<PathBuf, ConfigError> {
    Ok(app_data_dir()?.join("library.sqlite3"))
}

/// Path of the desktop app's persistent log file.
pub fn app_log_path() -> Result<PathBuf, ConfigError> {
    Ok(app_data_dir()?.join("app.log"))
}

/// Path of the panic report file written by the panic hook.
pub fn panic_log_path() -> Result<PathBuf, ConfigError> {
    Ok(app_data_dir()?.join("panic.log"))
}

/// Returns the legacy application data directory from previous Python releases.
pub fn legacy_app_data_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    if let Some(app_data) = env::var_os("APPDATA") {
        return Some(PathBuf::from(app_data).join("SyncedLyricsGUI"));
    }

    #[cfg(target_os = "macos")]
    if let Some(home) = home_dir() {
        return Some(home.join(".SyncedLyricsGUI"));
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    if let Some(data_home) = env::var_os("XDG_CONFIG_HOME") {
        return Some(PathBuf::from(data_home).join("SyncedLyricsGUI"));
    }

    home_dir().map(|home| home.join(".SyncedLyricsGUI"))
}

pub fn settings_path() -> Result<PathBuf, ConfigError> {
    Ok(app_data_dir()?.join("settings.json"))
}

pub fn legacy_settings_path() -> Option<PathBuf> {
    legacy_app_data_dir().map(|dir| dir.join("config.json"))
}

pub fn parse_legacy_config_str(contents: &str) -> Result<AppSettings, ConfigError> {
    let legacy: LegacyConfig = serde_json::from_str(contents).map_err(ConfigError::Parse)?;
    let mut settings = AppSettings::default();

    if let Some(key) = legacy.api_keys.get("musixmatch") {
        if !key.trim().is_empty() {
            settings.musixmatch_api_key = key.trim().to_string();
        }
    }
    if let Some(token) = legacy.api_keys.get("genius") {
        if !token.trim().is_empty() {
            settings.genius_api_token = token.trim().to_string();
        }
    }
    if let Some(interval) = legacy.request_interval {
        if interval > 0.0 {
            settings.request_interval_secs = interval;
        }
    }
    if let Some(days) = legacy.retry_days {
        settings.retry_days = days;
    }
    if let Some(vol) = legacy.volume {
        if (0.0..=1.0).contains(&vol) {
            settings.volume = vol;
        }
    }
    if let Some(m) = legacy.muted {
        settings.muted = m;
    }
    if let Some(geom) = legacy.window_geometry {
        if let Some((w, h)) = geom.split_once('x') {
            if let (Ok(width), Ok(height)) = (w.parse::<u32>(), h.parse::<u32>()) {
                if width >= 400 && height >= 300 {
                    settings.window_width = width;
                    settings.window_height = height;
                }
            }
        }
    }

    Ok(settings)
}

pub fn load_settings() -> Result<AppSettings, ConfigError> {
    let path = settings_path()?;
    let mut settings = if path.exists() {
        let contents = fs::read_to_string(path).map_err(ConfigError::Read)?;
        let mut loaded: AppSettings =
            serde_json::from_str(&contents).map_err(ConfigError::Parse)?;
        // If an existing configuration has all secondary providers disabled
        // (the legacy default from older builds without toggle support),
        // automatically enable the zero-config providers.
        if !loaded.musixmatch_enabled
            && !loaded.netease_enabled
            && !loaded.megalobiz_enabled
            && !loaded.genius_enabled
        {
            loaded.musixmatch_enabled = true;
            loaded.netease_enabled = true;
            loaded.megalobiz_enabled = true;
            loaded.genius_enabled = true;
        }
        loaded
    } else if let Some(legacy_path) = legacy_settings_path() {
        if legacy_path.exists() {
            match fs::read_to_string(&legacy_path) {
                Ok(contents) => match parse_legacy_config_str(&contents) {
                    Ok(migrated) => {
                        let _ = save_settings(&migrated);
                        migrated
                    }
                    Err(_) => AppSettings::default(),
                },
                Err(_) => AppSettings::default(),
            }
        } else {
            AppSettings::default()
        }
    } else {
        AppSettings::default()
    };
    settings.musixmatch_api_key =
        pick_credential("musixmatch-api-key", &settings.musixmatch_api_key);
    settings.genius_api_token = pick_credential("genius-api-token", &settings.genius_api_token);
    settings.acoustid_api_key = pick_credential("acoustid-api-key", &settings.acoustid_api_key);
    settings.discogs_token = pick_credential("discogs-token", &settings.discogs_token);
    settings.lastfm_api_key = pick_credential("lastfm-api-key", &settings.lastfm_api_key);
    settings.spotify_client_id = pick_credential("spotify-client-id", &settings.spotify_client_id);
    settings.spotify_client_secret =
        pick_credential("spotify-client-secret", &settings.spotify_client_secret);
    Ok(settings)
}

pub fn save_settings(settings: &AppSettings) -> Result<(), ConfigError> {
    let path = settings_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(ConfigError::Write)?;
    }
    // Prefer the OS credential store, but never silently drop a key: when
    // the store is unavailable (headless box, no secret service, the
    // keyring mock-store misconfiguration this guards against), the value
    // stays in settings.json instead so the feature keeps working.
    let mut persisted = settings.clone();
    if store_credential("musixmatch-api-key", &settings.musixmatch_api_key) {
        persisted.musixmatch_api_key.clear();
    }
    if store_credential("genius-api-token", &settings.genius_api_token) {
        persisted.genius_api_token.clear();
    }
    if store_credential("acoustid-api-key", &settings.acoustid_api_key) {
        persisted.acoustid_api_key.clear();
    }
    if store_credential("discogs-token", &settings.discogs_token) {
        persisted.discogs_token.clear();
    }
    if store_credential("lastfm-api-key", &settings.lastfm_api_key) {
        persisted.lastfm_api_key.clear();
    }
    if store_credential("spotify-client-id", &settings.spotify_client_id) {
        persisted.spotify_client_id.clear();
    }
    if store_credential("spotify-client-secret", &settings.spotify_client_secret) {
        persisted.spotify_client_secret.clear();
    }
    let contents = serde_json::to_string_pretty(&persisted).map_err(ConfigError::Serialize)?;
    fs::write(path, contents).map_err(ConfigError::Write)
}

fn credential_entry(name: &str) -> Result<keyring::Entry, ConfigError> {
    keyring::Entry::new("synced-lyrics-gui", name)
        .map_err(|error| ConfigError::Credential(error.to_string()))
}

/// Store a credential, reporting success. An empty value deletes the
/// entry (success). Failures keep the caller on the settings-file
/// fallback instead of erroring the whole save.
fn store_credential(name: &str, value: &str) -> bool {
    save_credential(name, value).is_ok()
}

/// The credential-store value when present, otherwise the settings-file
/// fallback value (only non-empty when the store failed at save time).
fn pick_credential(name: &str, file_value: &str) -> String {
    match load_credential(name) {
        Ok(value) if !value.trim().is_empty() => value,
        _ => file_value.to_string(),
    }
}

fn load_credential(name: &str) -> Result<String, ConfigError> {
    match credential_entry(name)?.get_password() {
        Ok(value) => Ok(value),
        Err(keyring::Error::NoEntry) => Ok(String::new()),
        Err(error) => Err(ConfigError::Credential(error.to_string())),
    }
}

fn save_credential(name: &str, value: &str) -> Result<(), ConfigError> {
    let entry = credential_entry(name)?;
    if value.trim().is_empty() {
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(ConfigError::Credential(error.to_string())),
        }
    } else {
        entry
            .set_password(value)
            .map_err(|error| ConfigError::Credential(error.to_string()))
    }
}

fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("USERPROFILE").map(PathBuf::from))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_all_providers_enabled() {
        let settings = AppSettings::default();
        assert!(settings.lrclib_enabled);
        assert!(settings.musixmatch_enabled);
        assert!(settings.netease_enabled);
        assert!(settings.megalobiz_enabled);
        assert!(settings.genius_enabled);
        assert!(settings.backup_lyrics_before_overwrite);
    }

    #[test]
    fn defaults_new_appearance_and_playback_fields() {
        let settings = AppSettings::default();
        assert!(settings.is_dark);
        assert!(!settings.embed_lyrics_in_tags);
        assert_eq!(settings.repeat_mode, 0);
        assert!(!settings.shuffle_enabled);
    }

    #[test]
    fn legacy_json_falls_back_to_defaults_for_new_fields() {
        let settings: AppSettings =
            serde_json::from_str(r#"{"lrclib_enabled":false,"volume":0.42}"#).unwrap();
        assert!(!settings.lrclib_enabled);
        assert!((settings.volume - 0.42).abs() < 1e-4);
        assert!(settings.is_dark);
        assert!(!settings.embed_lyrics_in_tags);
        assert_eq!(settings.repeat_mode, 0);
        assert!(!settings.shuffle_enabled);
    }

    #[test]
    fn deserializes_explicit_new_fields() {
        let json = r#"{
            "is_dark": false,
            "embed_lyrics_in_tags": true,
            "repeat_mode": 2,
            "shuffle_enabled": true
        }"#;
        let settings: AppSettings = serde_json::from_str(json).unwrap();
        assert!(!settings.is_dark);
        assert!(settings.embed_lyrics_in_tags);
        assert_eq!(settings.repeat_mode, 2);
        assert!(settings.shuffle_enabled);
        // Untouched fields keep their defaults.
        assert!(settings.lrclib_enabled);
    }

    #[test]
    fn accepts_partial_json_with_defaults() {
        let settings: AppSettings = serde_json::from_str(r#"{"lrclib_enabled":false}"#).unwrap();
        assert!(!settings.lrclib_enabled);
        assert!(settings.musixmatch_enabled);
        assert!(settings.netease_enabled);
        assert!(settings.megalobiz_enabled);
        assert!(settings.genius_enabled);
    }

    #[test]
    fn migrates_legacy_secondary_disabled_config() {
        let json = r#"{
            "lrclib_enabled": true,
            "musixmatch_enabled": false,
            "netease_enabled": false,
            "megalobiz_enabled": false,
            "genius_enabled": false
        }"#;
        let mut loaded: AppSettings = serde_json::from_str(json).unwrap();
        if !loaded.musixmatch_enabled
            && !loaded.netease_enabled
            && !loaded.megalobiz_enabled
            && !loaded.genius_enabled
        {
            loaded.musixmatch_enabled = true;
            loaded.netease_enabled = true;
            loaded.megalobiz_enabled = true;
            loaded.genius_enabled = true;
        }
        assert!(loaded.musixmatch_enabled);
        assert!(loaded.netease_enabled);
        assert!(loaded.megalobiz_enabled);
        assert!(loaded.genius_enabled);
    }

    #[test]
    fn parses_legacy_python_config_fields() {
        let legacy_json = r#"{
            "directories": ["C:\\Music", "D:\\Songs"],
            "api_keys": {
                "musixmatch": "mx_secret_123",
                "genius": "gn_secret_456"
            },
            "workers": 4,
            "request_interval": 1.5,
            "retry_days": 30,
            "window_geometry": "1600x900",
            "volume": 0.85
        }"#;
        let settings = parse_legacy_config_str(legacy_json).expect("failed to parse legacy config");
        assert_eq!(settings.musixmatch_api_key, "mx_secret_123");
        assert_eq!(settings.genius_api_token, "gn_secret_456");
        assert!((settings.request_interval_secs - 1.5).abs() < f64::EPSILON);
        assert_eq!(settings.retry_days, 30);
        assert_eq!(settings.window_width, 1600);
        assert_eq!(settings.window_height, 900);
        assert!((settings.volume - 0.85).abs() < 1e-4);
    }

    #[test]
    fn app_data_dir_respects_custom_override() {
        let custom_dir = std::env::temp_dir().join("synced_lyrics_custom_test_dir");
        std::env::set_var("SYNCED_LYRICS_DATA_DIR", &custom_dir);
        let path = app_data_dir().expect("app_data_dir should succeed");
        std::env::remove_var("SYNCED_LYRICS_DATA_DIR");
        assert_eq!(path, custom_dir);
    }
}
