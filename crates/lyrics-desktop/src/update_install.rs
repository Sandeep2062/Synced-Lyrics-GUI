//! Downloading and installing a newer release from GitHub.
//!
//! "Check for Updates" only reports whether a newer tag exists. This module
//! turns that answer into an installed binary: it picks the asset that matches
//! the platform the app is actually running on, downloads it, verifies it, and
//! hands it to the platform's installer — or, for portable/standalone builds,
//! swaps the running executable in place.
//!
//! All of it runs off the UI thread and reports progress through a callback so
//! the Settings row can show what it is doing.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
// Only the Windows paths shell out (PowerShell for the zip, the setup program
// itself); the Linux and macOS paths unpack archives in-process.
#[cfg(windows)]
use std::process::Command;

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::settings_wiring::LATEST_RELEASE_API;

/// Progress reported to the UI thread.
#[derive(Debug, Clone)]
pub(crate) enum UpdateStage {
    /// Downloading the asset: bytes written, total bytes (0 when unknown).
    Downloading(u64, u64),
    /// Running the platform installer.
    Installing,
    /// Finished; the message is what the user should read.
    Done(String),
    /// Failed; the message explains why.
    Failed(String),
}

/// What the running build is able to install.
///
/// Each platform constructs only a subset of these, so the two that are
/// platform-specific are allowed to be unused rather than tripping
/// `-D warnings` on the targets that never build them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InstallKind {
    /// Linux, macOS, Windows: replace the executable next to the running one.
    ReplaceExecutable,
    /// Windows installer build: run the downloaded setup executable.
    #[cfg_attr(not(windows), allow(dead_code))]
    WindowsSetup,
    /// Linux package install (`/usr/bin`), where replacing the running binary
    /// would need root; open the release page instead. Only Linux constructs
    /// this, so it is allowed to be unused on the other targets.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    OpenReleasePage,
}

/// Pick the install strategy for `exe` on the current platform.
///
/// Each platform arm is the tail expression of the function, so there are no
/// redundant `return`s for clippy to reject.
pub(crate) fn install_kind(exe: &Path) -> InstallKind {
    #[cfg(windows)]
    {
        // An installed build lives under Program Files; a portable/standalone
        // copy sits anywhere else. Only the installed one has a setup program
        // to run, and only a writable standalone copy can be swapped.
        let installed = exe
            .to_string_lossy()
            .to_ascii_lowercase()
            .contains("program files");
        if installed {
            InstallKind::WindowsSetup
        } else {
            InstallKind::ReplaceExecutable
        }
    }
    #[cfg(target_os = "linux")]
    {
        // Package installs own /usr/bin; a portable copy is replaceable.
        if exe.parent() == Some(Path::new("/usr/bin")) {
            InstallKind::OpenReleasePage
        } else {
            InstallKind::ReplaceExecutable
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = exe;
        InstallKind::ReplaceExecutable
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = exe;
        InstallKind::OpenReleasePage
    }
}

/// The release asset that matches this platform and install strategy.
pub(crate) fn asset_name_for(kind: &InstallKind) -> Option<&'static str> {
    match kind {
        InstallKind::WindowsSetup => Some("Synced-Lyrics-windows-x86_64-setup.exe"),
        InstallKind::ReplaceExecutable => {
            #[cfg(windows)]
            {
                Some("Synced-Lyrics-windows-x86_64-portable.zip")
            }
            #[cfg(target_os = "linux")]
            {
                Some("Synced-Lyrics-linux-x86_64-portable.tar.gz")
            }
            #[cfg(target_os = "macos")]
            {
                Some("Synced-Lyrics-macos-portable.tar.gz")
            }
            #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
            {
                None
            }
        }
        InstallKind::OpenReleasePage => None,
    }
}

/// A release asset resolved from the GitHub API.
#[derive(Debug, Clone)]
pub(crate) struct Asset {
    pub(crate) name: String,
    pub(crate) url: String,
    pub(crate) size: u64,
    /// Expected SHA-256 (hex, lowercase) from the API asset `digest` field,
    /// when GitHub provides one. Downloads are verified against it before
    /// anything is unpacked or installed.
    pub(crate) digest: Option<String>,
}

/// Extract the SHA-256 hex digest from a GitHub API asset object
/// (`"sha256:abc…"`), if present and well-formed.
fn asset_digest(asset: &Value) -> Option<String> {
    let raw = asset.get("digest")?.as_str()?;
    let hex = raw.strip_prefix("sha256:").unwrap_or(raw).trim();
    (hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit()))
        .then(|| hex.to_ascii_lowercase())
}

/// Fetch the latest release and pick `asset_name` out of it.
pub(crate) fn find_asset(asset_name: &str) -> Result<(String, Asset), String> {
    let client = http_client()?;
    let response = client
        .get(LATEST_RELEASE_API)
        .send()
        .map_err(|e| format!("Could not reach GitHub: {e}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "GitHub returned {} — try again later",
            response.status()
        ));
    }
    let body: Value = response
        .json()
        .map_err(|e| format!("Unexpected reply from GitHub: {e}"))?;
    let tag = body
        .get("tag_name")
        .and_then(Value::as_str)
        .ok_or_else(|| "No releases published yet".to_string())?
        .to_string();

    let assets = body
        .get("assets")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("Release {tag} has no downloadable assets"))?;
    let asset = assets
        .iter()
        .find(|asset| asset.get("name").and_then(Value::as_str) == Some(asset_name))
        .ok_or_else(|| format!("Release {tag} does not include {asset_name}"))?;

    let url = asset
        .get("browser_download_url")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{asset_name} has no download URL"))?
        .to_string();
    let size = asset.get("size").and_then(Value::as_u64).unwrap_or(0);
    Ok((
        tag,
        Asset {
            name: asset_name.to_string(),
            url,
            size,
            digest: asset_digest(asset),
        },
    ))
}

fn http_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .user_agent(concat!("SyncedLyrics/", env!("CARGO_PKG_VERSION")))
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .map_err(|e| format!("Could not create the download client: {e}"))
}

/// Download `asset` into `dir`, reporting progress as it goes.
pub(crate) fn download(
    asset: &Asset,
    dir: &Path,
    mut report: impl FnMut(UpdateStage),
) -> Result<PathBuf, String> {
    fs::create_dir_all(dir).map_err(|e| format!("Could not create {}: {e}", dir.display()))?;
    let destination = dir.join(&asset.name);

    let mut response = http_client()?
        .get(&asset.url)
        .send()
        .map_err(|e| format!("Download failed: {e}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "Download failed: GitHub returned {}",
            response.status()
        ));
    }

    let total = response.content_length().unwrap_or(asset.size);
    let mut hasher = Sha256::new();
    let mut file =
        fs::File::create(&destination).map_err(|e| format!("Could not write the download: {e}"))?;
    let mut buffer = vec![0u8; 64 * 1024];
    let mut written: u64 = 0;
    let mut last_reported: u64 = 0;
    loop {
        let read = response
            .read(&mut buffer)
            .map_err(|e| format!("Download interrupted: {e}"))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        file.write_all(&buffer[..read])
            .map_err(|e| format!("Could not write the download: {e}"))?;
        written += read as u64;
        // Throttle UI updates to ~1 MiB so a fast link does not flood the event
        // loop with thousands of property writes.
        if written - last_reported >= 1024 * 1024 {
            last_reported = written;
            report(UpdateStage::Downloading(written, total));
        }
    }
    file.flush()
        .map_err(|e| format!("Could not finish writing the download: {e}"))?;
    report(UpdateStage::Downloading(written, total));

    if total > 0 && written != total {
        return Err(format!(
            "Download is incomplete: got {written} of {total} bytes"
        ));
    }
    // Verify integrity before anything touches the filesystem install path:
    // a corrupted or substituted asset must never be unpacked or executed.
    if let Some(expected) = &asset.digest {
        let actual = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        if actual != *expected {
            let _ = fs::remove_file(&destination);
            return Err(format!(
                "Downloaded file failed SHA-256 verification (expected {expected}, got {actual}) — nothing was installed"
            ));
        }
    }
    Ok(destination)
}

/// Outcome of an update attempt, so the caller never has to infer success from
/// the wording of a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InstallOutcome {
    /// The new version is in place (or its installer is running).
    Installed,
    /// Nothing changed; the message says why.
    Failed,
}

/// Download and install the newest release, reporting each stage.
///
/// Every failure comes back as a human sentence rather than a panic: an update
/// that cannot be installed must leave the running app untouched.
pub(crate) fn download_and_install(
    exe: &Path,
    mut report: impl FnMut(UpdateStage),
) -> (InstallOutcome, String) {
    let kind = install_kind(exe);

    let Some(asset_name) = asset_name_for(&kind) else {
        let message = "This build cannot update itself — use the release link above.".to_string();
        report(UpdateStage::Failed(message.clone()));
        return (InstallOutcome::Failed, message);
    };

    let (tag, asset) = match find_asset(asset_name) {
        Ok(found) => found,
        Err(message) => {
            report(UpdateStage::Failed(message.clone()));
            return (InstallOutcome::Failed, message);
        }
    };

    let dir = staging_dir();
    let downloaded = match download(&asset, &dir, &mut report) {
        Ok(path) => path,
        Err(message) => {
            report(UpdateStage::Failed(message.clone()));
            return (InstallOutcome::Failed, message);
        }
    };

    report(UpdateStage::Installing);
    let result = match kind {
        InstallKind::OpenReleasePage => Err(
            "This build cannot replace itself — install the release package instead.".to_string(),
        ),
        InstallKind::WindowsSetup => run_windows_setup(&downloaded),
        InstallKind::ReplaceExecutable => replace_executable(&downloaded, exe),
    };

    match result {
        Ok(()) => {
            let message = match kind {
                InstallKind::WindowsSetup => {
                    format!("{tag} downloaded — the installer is starting.")
                }
                _ => format!("{tag} installed. Restart Synced Lyrics to run the new version."),
            };
            report(UpdateStage::Done(message.clone()));
            (InstallOutcome::Installed, message)
        }
        Err(message) => {
            report(UpdateStage::Failed(message.clone()));
            (InstallOutcome::Failed, message)
        }
    }
}

/// Where downloads are staged: the app data dir, so a portable build keeps it
/// next to itself and a normal build gets the per-user directory.
fn staging_dir() -> PathBuf {
    let root = lyrics_core::app_data_dir().unwrap_or_else(|_| std::env::temp_dir());
    root.join("updates")
}

/// Extract `lyrics-desktop`/`synced-lyrics` from the portable archive and swap
/// it over the running executable. The running file cannot be deleted on
/// Windows while it is mapped, so the old one is renamed aside and the new one
/// moved into place.
fn replace_executable(archive: &Path, exe: &Path) -> Result<(), String> {
    let unpack_dir = archive.with_extension("unpacked");
    let _ = fs::remove_dir_all(&unpack_dir);
    fs::create_dir_all(&unpack_dir).map_err(|e| format!("Could not unpack the download: {e}"))?;

    // Each platform only ever receives one archive format, so unpack by target
    // rather than sniffing the extension: that keeps the unused inflater out of
    // the build and avoids a call to a function compiled out on this platform.
    #[cfg(windows)]
    extract_zip(archive, &unpack_dir)?;
    #[cfg(not(windows))]
    extract_tar_gz(archive, &unpack_dir)?;

    // macOS ships a signed `.app` bundle, not a bare binary. Copying one file
    // into the running bundle would break the signature, so move the whole
    // bundle into place instead (the running process keeps using the old inode
    // until it restarts). This block is the tail of the function on macOS, so it
    // yields the result instead of returning early.
    #[cfg(target_os = "macos")]
    {
        match find_app_bundle(&unpack_dir) {
            Some(bundle) => install_app_bundle(&bundle, exe),
            None => {
                Err("The downloaded package did not contain the application bundle".to_string())
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        let new_binary = find_binary(&unpack_dir).ok_or_else(|| {
            "The downloaded package did not contain the application binary".to_string()
        })?;

        let backup = exe.with_extension("old");
        let _ = fs::remove_file(&backup);
        // Rename the running binary aside first: Windows refuses to overwrite a
        // mapped executable, but it does allow renaming it.
        fs::rename(exe, &backup)
            .map_err(|e| format!("Could not move the current executable aside: {e}"))?;
        if let Err(error) = fs::copy(&new_binary, exe) {
            // Put the original back so a failed copy cannot leave no app at all.
            let _ = fs::rename(&backup, exe);
            return Err(format!("Could not install the new executable: {error}"));
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(metadata) = fs::metadata(exe) {
                let mut permissions = metadata.permissions();
                permissions.set_mode(0o755);
                let _ = fs::set_permissions(exe, permissions);
            }
        }

        replace_sibling_cli(&unpack_dir, exe);
        cleanup_old_versions(exe);

        Ok(())
    }
}

/// Remove the previous build's leftovers after a successful install: the
/// `.old` copy the swap left behind, plus any stale `*.old` / `*.bak-*`
/// copies of the app or CLI sitting next to the executable. Best-effort —
/// a file still mapped by the running process (Windows) is left for the
/// next launch, and a failure here never undoes the install.
fn cleanup_old_versions(exe: &Path) {
    let Some(dir) = exe.parent() else { return };
    let _ = fs::remove_file(exe.with_extension("old"));
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let is_old = name.ends_with(".old")
            || name.contains(".bak-")
            || name.ends_with(".bak");
        let is_ours = name.starts_with("synced-lyrics")
            || name.starts_with("lyrics-desktop");
        if is_old && is_ours {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Replace the running `.app` bundle with the freshly downloaded one.
#[cfg(target_os = "macos")]
fn install_app_bundle(new_bundle: &Path, exe: &Path) -> Result<(), String> {
    // .../Synced Lyrics.app/Contents/MacOS/lyrics-desktop -> .../Synced Lyrics.app
    let current_bundle = exe
        .ancestors()
        .find(|path| path.extension().and_then(|e| e.to_str()) == Some("app"))
        .ok_or_else(|| "Could not locate the running application bundle to update".to_string())?;

    let backup = current_bundle.with_extension("app.old");
    let _ = fs::remove_dir_all(&backup);
    fs::rename(current_bundle, &backup)
        .map_err(|e| format!("Could not move the current app aside: {e}"))?;
    if let Err(error) = copy_dir_all(new_bundle, current_bundle) {
        let _ = fs::remove_dir_all(current_bundle);
        let _ = fs::rename(&backup, current_bundle);
        return Err(format!("Could not install the new app bundle: {error}"));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn copy_dir_all(source: &Path, destination: &Path) -> std::io::Result<()> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_all(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// The `.app` bundle inside an unpacked macOS archive.
#[cfg(target_os = "macos")]
fn find_app_bundle(root: &Path) -> Option<PathBuf> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).ok()?.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("app") {
                return Some(path);
            }
            if path.is_dir() {
                stack.push(path);
            }
        }
    }
    None
}

/// Run the Windows setup program that was just downloaded.
#[cfg(windows)]
fn run_windows_setup(setup: &Path) -> Result<(), String> {
    Command::new(setup)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Could not start the installer: {e}"))
}

#[cfg(not(windows))]
fn run_windows_setup(_setup: &Path) -> Result<(), String> {
    Err("Windows installers can only run on Windows".to_string())
}

/// Find the app binary inside an unpacked archive.
///
/// Only the non-macOS platforms install a bare binary; macOS swaps the whole
/// `.app` bundle instead. The attribute keeps this from becoming dead code (and
/// so a `-D warnings` failure) on macOS.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn find_binary(root: &Path) -> Option<PathBuf> {
    find_file_named(
        root,
        &["lyrics-desktop", "lyrics-desktop.exe", "synced-lyrics"],
    )
}

/// Find the first file under `root` whose name is one of `names`.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn find_file_named(root: &Path, names: &[&str]) -> Option<PathBuf> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if names.contains(&name) {
                return Some(path);
            }
        }
    }
    None
}

/// Best-effort: when the update archive ships `synced-lyrics-cli` next to the
/// GUI binary and an older CLI sits beside the running executable, swap it in
/// too so the CLI never lags a release behind. Failures leave the old CLI in
/// place (the GUI update itself has already succeeded by this point).
#[cfg(not(target_os = "macos"))]
fn replace_sibling_cli(unpack_dir: &Path, exe: &Path) {
    let Some(dir) = exe.parent() else { return };
    for name in ["synced-lyrics-cli.exe", "synced-lyrics-cli"] {
        let destination = dir.join(name);
        if !destination.exists() {
            continue;
        }
        let Some(source) = find_file_named(unpack_dir, &[name]) else {
            continue;
        };
        let backup = destination.with_extension("old");
        let _ = fs::remove_file(&backup);
        if fs::rename(&destination, &backup).is_err() {
            continue;
        }
        if fs::copy(&source, &destination).is_err() {
            let _ = fs::rename(&backup, &destination);
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(metadata) = fs::metadata(&destination) {
                let mut permissions = metadata.permissions();
                permissions.set_mode(0o755);
                let _ = fs::set_permissions(&destination, permissions);
            }
        }
        return;
    }
}

/// Unpack the Windows portable `.zip` with PowerShell's `Expand-Archive`, which
/// ships with every supported Windows version (no extra crate needed).
#[cfg(windows)]
fn extract_zip(archive: &Path, destination: &Path) -> Result<(), String> {
    let status = Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Expand-Archive -LiteralPath $args[0] -DestinationPath $args[1] -Force",
            &archive.to_string_lossy(),
            &destination.to_string_lossy(),
        ])
        .status()
        .map_err(|e| format!("Could not start PowerShell to unpack the download: {e}"))?;
    if !status.success() {
        return Err("Could not unpack the downloaded zip".to_string());
    }
    Ok(())
}

/// Unpack a `.tar.gz`. Windows installs from a `.zip`, so this is compiled out
/// there — which also keeps `tar`/`flate2` out of the Windows dependency graph.
#[cfg(not(windows))]
fn extract_tar_gz(archive: &Path, destination: &Path) -> Result<(), String> {
    let file = fs::File::open(archive).map_err(|e| format!("Could not open the download: {e}"))?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut tar = tar::Archive::new(decoder);
    tar.unpack(destination)
        .map_err(|e| format!("Could not unpack the downloaded archive: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn asset_digest_parses_sha256_prefixed_hex() {
        let hex = "a".repeat(64);
        let asset = json!({"digest": format!("sha256:{hex}")});
        assert_eq!(asset_digest(&asset).as_deref(), Some(hex.as_str()));
        let upper = json!({"digest": format!("sha256:{}", "AB".repeat(32))});
        assert_eq!(
            asset_digest(&upper).as_deref(),
            Some("ab".repeat(32).as_str())
        );
        assert_eq!(asset_digest(&json!({"digest": "sha256:short"})), None);
        assert_eq!(asset_digest(&json!({})), None);
    }

    #[test]
    fn cleanup_old_versions_removes_stale_copies_only() {
        let dir = std::env::temp_dir().join(format!(
            "synced-lyrics-cleanup-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("synced-lyrics");
        fs::write(&exe, b"current").unwrap();
        fs::write(dir.join("synced-lyrics.old"), b"old").unwrap();
        fs::write(dir.join("synced-lyrics-cli.old"), b"old cli").unwrap();
        fs::write(dir.join("synced-lyrics.bak-20260101"), b"bak").unwrap();
        fs::write(dir.join("unrelated.txt"), b"keep").unwrap();

        cleanup_old_versions(&exe);

        assert!(exe.exists(), "the running binary must stay");
        assert!(!dir.join("synced-lyrics.old").exists());
        assert!(!dir.join("synced-lyrics-cli.old").exists());
        assert!(!dir.join("synced-lyrics.bak-20260101").exists());
        assert!(dir.join("unrelated.txt").exists(), "unrelated files stay");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn release_assets_match_the_platform() {
        // The names below are the ones the release workflow publishes; a rename
        // there must fail here rather than at update time.
        assert_eq!(
            asset_name_for(&InstallKind::WindowsSetup),
            Some("Synced-Lyrics-windows-x86_64-setup.exe")
        );
        #[cfg(windows)]
        assert_eq!(
            asset_name_for(&InstallKind::ReplaceExecutable),
            Some("Synced-Lyrics-windows-x86_64-portable.zip")
        );
        #[cfg(target_os = "linux")]
        assert_eq!(
            asset_name_for(&InstallKind::ReplaceExecutable),
            Some("Synced-Lyrics-linux-x86_64-portable.tar.gz")
        );
        #[cfg(target_os = "macos")]
        assert_eq!(
            asset_name_for(&InstallKind::ReplaceExecutable),
            Some("Synced-Lyrics-macos-portable.tar.gz")
        );
        assert_eq!(asset_name_for(&InstallKind::OpenReleasePage), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn package_installs_open_the_release_page_instead_of_overwriting_usr_bin() {
        assert_eq!(
            install_kind(Path::new("/usr/bin/synced-lyrics")),
            InstallKind::OpenReleasePage
        );
        assert_eq!(
            install_kind(Path::new("/home/someone/Desktop/lyrics-desktop")),
            InstallKind::ReplaceExecutable
        );
    }

    #[test]
    fn binary_is_found_inside_the_unpacked_tree() {
        let dir = std::env::temp_dir().join("synced-lyrics-update-test");
        let _ = fs::remove_dir_all(&dir);
        let nested = dir.join("synced-lyrics-1.4.0-linux-x86_64");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("synced-lyrics"), b"binary").unwrap();
        assert_eq!(find_binary(&dir), Some(nested.join("synced-lyrics")));
        let _ = fs::remove_dir_all(&dir);
    }

    /// The whole update path against the real release: resolve, download,
    /// unpack, and replace a target executable. `download_and_install` takes the
    /// executable as a parameter, so it can be pointed at a throwaway file and
    /// the real install path runs end to end without touching this build.
    #[test]
    #[ignore = "downloads the real release over the network"]
    fn live_install_replaces_the_target_executable() {
        let dir = std::env::temp_dir().join("synced-lyrics-live-install");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // Keep the staging download out of the real app data directory.
        std::env::set_var("SYNCED_LYRICS_DATA_DIR", &dir);

        // Stand-in for the running app: a small file that must be gone
        // afterwards.
        let target = dir.join("lyrics-desktop");
        let placeholder = b"placeholder old build";
        fs::write(&target, placeholder).unwrap();
        assert_eq!(
            fs::metadata(&target).unwrap().len(),
            placeholder.len() as u64
        );

        let mut stages = Vec::new();
        let (outcome, message) = download_and_install(&target, |stage| stages.push(stage));

        assert_eq!(
            outcome,
            InstallOutcome::Installed,
            "install failed: {message}"
        );
        assert!(
            stages
                .iter()
                .any(|stage| matches!(stage, UpdateStage::Downloading(_, total) if *total > 0)),
            "progress must report a total size: {stages:?}"
        );
        assert!(
            stages.iter().any(|s| matches!(s, UpdateStage::Installing)),
            "must report the install stage"
        );

        let head = fs::read(&target).expect("target must exist after install");
        assert!(
            head.len() > 1_000_000,
            "target should now be the real binary, not the placeholder: {} bytes",
            head.len()
        );
        assert!(
            !head.starts_with(placeholder),
            "target still holds the placeholder contents"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// End-to-end against the real release: resolve the asset from the GitHub
    /// API, download it, unpack it, and confirm the archive really contains a
    /// runnable binary. Ignored by default so CI stays offline and
    /// deterministic; run with `--ignored` to exercise the live path.
    #[test]
    #[ignore = "downloads the real release over the network"]
    fn live_release_downloads_and_unpacks() {
        let kind = install_kind(Path::new("/home/someone/Desktop/lyrics-desktop"));
        let asset_name = asset_name_for(&kind).expect("this platform has a portable asset");
        let (tag, asset) = find_asset(asset_name).expect("resolve the latest release");
        assert!(
            tag.starts_with('v'),
            "release tag should be v-prefixed: {tag}"
        );

        let dir = std::env::temp_dir().join("synced-lyrics-live-update");
        let _ = fs::remove_dir_all(&dir);
        let mut last = (0u64, 0u64);
        let archive = download(&asset, &dir, |stage| {
            if let UpdateStage::Downloading(done, total) = stage {
                last = (done, total);
            }
        })
        .expect("download the release asset");

        assert_eq!(last.1, asset.size, "downloaded size must match the API");
        assert_eq!(
            fs::metadata(&archive).map(|m| m.len()).unwrap_or(0),
            asset.size,
            "file on disk must match the advertised size"
        );

        let unpacked = dir.join("unpacked");
        fs::create_dir_all(&unpacked).unwrap();
        // Unpack with the same platform-selected path the installer uses.
        #[cfg(windows)]
        extract_zip(&archive, &unpacked).unwrap();
        #[cfg(not(windows))]
        extract_tar_gz(&archive, &unpacked).unwrap();

        #[cfg(target_os = "macos")]
        {
            let bundle = find_app_bundle(&unpacked).expect("archive must contain the .app bundle");
            assert!(bundle.is_dir(), "the .app bundle must be a directory");
        }
        #[cfg(not(target_os = "macos"))]
        {
            let binary = find_binary(&unpacked).expect("archive must contain the app binary");
            let size = fs::metadata(&binary).map(|m| m.len()).unwrap_or(0);
            assert!(size > 1_000_000, "binary looks too small: {size} bytes");
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
