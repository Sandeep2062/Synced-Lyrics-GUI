//! Linux desktop integration.
//!
//! Wayland compositors ignore `Window.icon` (`_NET_WM_ICON`) and instead look up
//! the dock icon by matching the window's `app_id` / `WM_CLASS` — which winit and
//! Slint derive from the executable name — against a `.desktop` file in
//! `$XDG_DATA_HOME/applications/` and an icon in
//! `$XDG_DATA_HOME/icons/hicolor/512x512/apps/`.
//!
//! A development run (or a portable copy of the binary) has no such files, so
//! the app shows the generic Wayland placeholder. Writing user-local copies once
//! at startup fixes that without requiring a package install.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const APP_ICON: &[u8] = include_bytes!("../assets/icon.png");
const DEFAULT_APP_ID: &str = "lyrics-desktop";

/// Write a user-local `.desktop` entry and hicolor icon that match this
/// executable's name. Best-effort only: any failure is ignored so startup can
/// never be blocked by desktop integration.
pub(crate) fn ensure_desktop_integration() {
    // Headless tests and custom test environments set this; leave them alone.
    if env::var_os("SYNCED_LYRICS_DATA_DIR").is_some() {
        return;
    }

    let Some(data_home) = data_home() else {
        return;
    };

    let exe = match env::current_exe() {
        Ok(exe) => exe,
        Err(_) => return,
    };
    let app_id = exe
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .unwrap_or(DEFAULT_APP_ID)
        .to_string();

    // A system install already ships its own entry (`StartupWMClass` matches the
    // installed binary); do not shadow it with a user-local copy.
    if exe.parent() == Some(Path::new("/usr/bin"))
        && Path::new("/usr/share/applications/synced-lyrics.desktop").exists()
    {
        return;
    }

    let icon_dir = data_home.join("icons/hicolor/512x512/apps");
    if fs::create_dir_all(&icon_dir).is_ok() {
        write_if_changed(&icon_dir.join(format!("{DEFAULT_APP_ID}.png")), APP_ICON);
        if app_id != DEFAULT_APP_ID {
            write_if_changed(&icon_dir.join(format!("{app_id}.png")), APP_ICON);
        }
    }

    let applications = data_home.join("applications");
    if fs::create_dir_all(&applications).is_err() {
        return;
    }
    let entry = desktop_entry(&app_id, &exe);
    write_if_changed(
        &applications.join(format!("{app_id}.desktop")),
        entry.as_bytes(),
    );
}

/// `$XDG_DATA_HOME`, falling back to `$HOME/.local/share` as the XDG spec says.
fn data_home() -> Option<PathBuf> {
    if let Some(value) = env::var_os("XDG_DATA_HOME") {
        let path = PathBuf::from(value);
        if path.is_absolute() {
            return Some(path);
        }
    }
    env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
}

/// Build the entry for `app_id` launching `exe`.
fn desktop_entry(app_id: &str, exe: &Path) -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Synced Lyrics\n\
         GenericName=Lyrics Manager & Player\n\
         Comment=Manage and download synchronized LRC lyrics for local music libraries\n\
         Exec={} %F\n\
         Icon={app_id}\n\
         Terminal=false\n\
         Categories=AudioVideo;Audio;Player;Music;\n\
         StartupWMClass={app_id}\n\
         NoDisplay=false\n\
         Keywords=lyrics;lrc;music;karaoke;sync;tags;metadata;\n\
         MimeType=audio/flac;audio/mpeg;audio/mp4;audio/ogg;audio/opus;audio/x-wav;\n\
         Actions=edittags;\n\
         \n\
         [Desktop Action edittags]\n\
         Name=Edit Tags with Synced Lyrics\n\
         Comment=Open the file in the tag editor\n\
         Exec={} --edit-tags %F\n\
         Icon={app_id}\n",
        exec_path(exe),
        exec_path(exe)
    )
}

/// Quote the executable path when it contains whitespace, escaping the
/// characters the desktop-entry spec reserves inside double quotes.
fn exec_path(exe: &Path) -> String {
    let path = exe.to_string_lossy();
    if !path.chars().any(char::is_whitespace) {
        return path.into_owned();
    }
    let escaped = path
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('`', "\\`")
        .replace('$', "\\$");
    format!("\"{escaped}\"")
}

/// Write `bytes` only when the file is missing or its contents differ. Failures
/// are logged quietly and never propagated.
fn write_if_changed(path: &Path, bytes: &[u8]) {
    if fs::read(path).is_ok_and(|existing| existing.as_slice() == bytes) {
        return;
    }
    if let Err(error) = fs::write(path, bytes) {
        crate::applog_warn!(
            "linux desktop integration: could not write {}: {error}",
            path.display()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_path_is_quoted_only_when_needed() {
        assert_eq!(
            exec_path(Path::new("/usr/bin/lyrics-desktop")),
            "/usr/bin/lyrics-desktop"
        );
        assert_eq!(
            exec_path(Path::new("/home/a b/lyrics-desktop")),
            "\"/home/a b/lyrics-desktop\""
        );
    }

    #[test]
    fn desktop_entry_matches_app_id() {
        let entry = desktop_entry("lyrics-desktop", Path::new("/usr/bin/lyrics-desktop"));
        assert!(entry.contains("Icon=lyrics-desktop\n"));
        assert!(entry.contains("StartupWMClass=lyrics-desktop\n"));
        assert!(entry.contains("Exec=/usr/bin/lyrics-desktop %F\n"));
        assert!(entry.contains("Actions=edittags;\n"));
        assert!(
            entry.contains("Exec=/usr/bin/lyrics-desktop --edit-tags %F\n"),
            "the Edit Tags desktop action must launch with --edit-tags: {entry}"
        );
    }
}
