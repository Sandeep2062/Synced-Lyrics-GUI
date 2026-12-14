use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum FileStoreError {
    #[error("could not create lyrics directory: {0}")]
    CreateDirectory(#[source] io::Error),
    #[error("could not write temporary lyrics file: {0}")]
    Write(#[source] io::Error),
    #[error("could not replace lyrics file: {0}")]
    Replace(#[source] io::Error),
    #[error("could not backup lyrics file: {0}")]
    Backup(#[source] io::Error),
}

/// How many timestamped lyrics versions are kept per file.
pub const MAX_LYRICS_VERSIONS: usize = 20;

/// One archived pre-overwrite copy of a lyrics file, with the source that
/// produced the overwrite it preceded (provider name, `manual-edit`, …).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricsVersion {
    /// The archived copy on disk (`<file>.versions/<stamp>.lrc`).
    pub path: PathBuf,
    /// The live lyrics file this version belongs to.
    pub lrc_path: PathBuf,
    pub created_unix: u64,
    pub size_bytes: u64,
    #[serde(default)]
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct LyricsVersionManifestEntry {
    file: String,
    created_unix: u64,
    size_bytes: u64,
    #[serde(default)]
    source: String,
}

/// Directory holding timestamped versions of one lyrics file.
pub fn lyrics_version_dir(path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.versions", path.to_string_lossy()))
}

fn now_unix_nanos() -> (u64, u128) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    (now.as_secs(), now.as_nanos())
}

fn archive_lyrics_version_inner(
    path: &Path,
    source: &str,
) -> Result<Option<PathBuf>, FileStoreError> {
    if !path.is_file() {
        return Ok(None);
    }
    let dir = lyrics_version_dir(path);
    fs::create_dir_all(&dir).map_err(FileStoreError::CreateDirectory)?;
    let (secs, nanos) = now_unix_nanos();
    let mut version_path = dir.join(format!("{secs}-{nanos}.lrc"));
    let mut suffix = 1;
    while version_path.exists() {
        version_path = dir.join(format!("{secs}-{nanos}-{suffix}.lrc"));
        suffix += 1;
    }
    fs::copy(path, &version_path).map_err(FileStoreError::Backup)?;
    let size_bytes = fs::metadata(&version_path).map(|m| m.len()).unwrap_or(0);
    let manifest_path = dir.join("manifest.json");
    let mut entries: Vec<LyricsVersionManifestEntry> = fs::read_to_string(&manifest_path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let file_name = version_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    entries.push(LyricsVersionManifestEntry {
        file: file_name,
        created_unix: secs,
        size_bytes,
        source: source.to_string(),
    });
    entries.sort_by(|a, b| a.file.cmp(&b.file));
    while entries.len() > MAX_LYRICS_VERSIONS {
        let oldest = entries.remove(0);
        let _ = fs::remove_file(dir.join(&oldest.file));
    }
    if let Ok(text) = serde_json::to_string_pretty(&entries) {
        let _ = fs::write(&manifest_path, text);
    }
    Ok(Some(version_path))
}

pub fn backup_lyrics_file(path: impl AsRef<Path>) -> Result<Option<PathBuf>, FileStoreError> {
    let path = path.as_ref();
    if path.is_file() {
        let bak_path = PathBuf::from(format!("{}.bak", path.to_string_lossy()));
        fs::copy(path, &bak_path).map_err(FileStoreError::Backup)?;
        let _ = archive_lyrics_version_inner(path, "backup");
        Ok(Some(bak_path))
    } else {
        Ok(None)
    }
}

/// Archive the current lyrics file as a timestamped version labelled with
/// `source`, without touching the legacy `.bak` copy. Returns the archived
/// path, or `None` when there is no lyrics file yet.
pub fn archive_lyrics_version(
    path: impl AsRef<Path>,
    source: &str,
) -> Result<Option<PathBuf>, FileStoreError> {
    archive_lyrics_version_inner(path.as_ref(), source)
}

/// List a lyrics file's archived versions, newest first.
pub fn list_lyrics_versions(path: impl AsRef<Path>) -> Vec<LyricsVersion> {
    let path = path.as_ref();
    let dir = lyrics_version_dir(path);
    let manifest_path = dir.join("manifest.json");
    if let Ok(text) = fs::read_to_string(&manifest_path) {
        if let Ok(entries) = serde_json::from_str::<Vec<LyricsVersionManifestEntry>>(&text) {
            let mut versions: Vec<LyricsVersion> = entries
                .into_iter()
                .filter_map(|entry| {
                    let version_path = dir.join(&entry.file);
                    version_path.is_file().then(|| LyricsVersion {
                        path: version_path,
                        lrc_path: path.to_path_buf(),
                        created_unix: entry.created_unix,
                        size_bytes: entry.size_bytes,
                        source: entry.source,
                    })
                })
                .collect();
            versions.sort_by(|a, b| b.path.cmp(&a.path));
            return versions;
        }
    }
    let Ok(read_dir) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut versions: Vec<LyricsVersion> = read_dir
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|candidate| {
            candidate.is_file()
                && candidate
                    .extension()
                    .map(|ext| ext.eq_ignore_ascii_case("lrc"))
                    .unwrap_or(false)
        })
        .map(|version_path| LyricsVersion {
            size_bytes: fs::metadata(&version_path).map(|m| m.len()).unwrap_or(0),
            created_unix: fs::metadata(&version_path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
                .map(|age| age.as_secs())
                .unwrap_or(0),
            path: version_path.clone(),
            lrc_path: path.to_path_buf(),
            source: String::new(),
        })
        .collect();
    versions.sort_by(|a, b| b.path.cmp(&a.path));
    versions
}

/// Restore one archived version over the live lyrics file, archiving the
/// current content first (as `before-restore`) so the restore is itself
/// reversible.
pub fn restore_lyrics_version(
    lrc_path: impl AsRef<Path>,
    version_path: impl AsRef<Path>,
) -> Result<(), FileStoreError> {
    let lrc_path = lrc_path.as_ref();
    let text = fs::read_to_string(version_path.as_ref()).map_err(FileStoreError::Backup)?;
    let _ = archive_lyrics_version_inner(lrc_path, "before-restore");
    write_atomic(lrc_path, &text)
}

pub fn write_atomic_with_backup(
    path: impl AsRef<Path>,
    contents: &str,
    backup: bool,
) -> Result<(), FileStoreError> {
    let path = path.as_ref();
    if backup && path.is_file() {
        let _ = backup_lyrics_file(path)?;
    }
    write_atomic(path, contents)
}

/// Like [`write_atomic_with_backup`], but the archived version is labelled
/// with the `source` about to overwrite it (provider, `manual-edit`, …),
/// which is what the Restore Center shows.
pub fn write_atomic_with_version(
    path: impl AsRef<Path>,
    contents: &str,
    source: &str,
    backup: bool,
) -> Result<(), FileStoreError> {
    let path = path.as_ref();
    if backup && path.is_file() {
        let _ = archive_lyrics_version_inner(path, source);
        let bak_path = PathBuf::from(format!("{}.bak", path.to_string_lossy()));
        let _ = fs::copy(path, &bak_path);
    }
    write_atomic(path, contents)
}

pub fn write_atomic(path: impl AsRef<Path>, contents: &str) -> Result<(), FileStoreError> {
    let path = path.as_ref();
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(FileStoreError::CreateDirectory)?;

    let temporary_path = temporary_path(path);
    fs::write(&temporary_path, contents).map_err(FileStoreError::Write)?;
    replace_file(&temporary_path, path)
}

fn replace_file(temporary_path: &Path, destination: &Path) -> Result<(), FileStoreError> {
    if let Err(error) = fs::rename(temporary_path, destination) {
        if error.kind() != io::ErrorKind::AlreadyExists {
            let _ = fs::remove_file(temporary_path);
            return Err(FileStoreError::Replace(error));
        }
        fs::remove_file(destination).map_err(FileStoreError::Replace)?;
        fs::rename(temporary_path, destination).map_err(FileStoreError::Replace)?;
    }
    Ok(())
}

fn temporary_path(path: &Path) -> PathBuf {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("lyrics");
    path.with_file_name(format!(
        ".{file_name}.{timestamp}.{}.tmp",
        std::process::id()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_existing_file_without_leaving_temp_files() {
        let root = std::env::temp_dir().join(format!("synced-lyrics-fs-{}", std::process::id()));
        let destination = root.join("song.lrc");
        write_atomic(&destination, "[00:01]new").unwrap();
        write_atomic(&destination, "[00:02]updated").unwrap();

        assert_eq!(fs::read_to_string(destination).unwrap(), "[00:02]updated");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn write_atomic_with_backup_creates_bak_file_when_enabled() {
        let root =
            std::env::temp_dir().join(format!("synced-lyrics-bak-test-{}", std::process::id()));
        let destination = root.join("track.lrc");
        let bak_destination = root.join("track.lrc.bak");

        // Initial write without previous file - no backup created
        write_atomic_with_backup(&destination, "[00:01]original", true).unwrap();
        assert_eq!(fs::read_to_string(&destination).unwrap(), "[00:01]original");
        assert!(!bak_destination.exists());

        // Overwrite with backup enabled
        write_atomic_with_backup(&destination, "[00:02]modified", true).unwrap();
        assert_eq!(fs::read_to_string(&destination).unwrap(), "[00:02]modified");
        assert!(bak_destination.is_file());
        assert_eq!(
            fs::read_to_string(&bak_destination).unwrap(),
            "[00:01]original"
        );

        // Overwrite with backup disabled does not update or create if we remove it
        fs::remove_file(&bak_destination).unwrap();
        write_atomic_with_backup(&destination, "[00:03]third", false).unwrap();
        assert_eq!(fs::read_to_string(&destination).unwrap(), "[00:03]third");
        assert!(!bak_destination.exists());

        let _ = fs::remove_dir_all(root);
    }
}
