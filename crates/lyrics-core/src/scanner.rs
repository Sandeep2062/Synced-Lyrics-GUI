use crate::model::{LyricsStatus, Track};
use lofty::prelude::{Accessor, AudioFile, TaggedFileExt};
use lofty::probe::Probe;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const AUDIO_EXTENSIONS: &[&str] = &[
    "flac", "mp3", "m4a", "mp4", "m4b", "opus", "ogg", "oga", "wav", "wave", "wma", "aac", "aiff",
    "aif", "ape", "wv", "alac", "webm",
];

#[derive(Debug)]
pub enum ScanError {
    RootMissing(PathBuf),
    Io(io::Error),
}

impl From<io::Error> for ScanError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ScanSummary {
    pub total: usize,
    pub missing: usize,
    pub plain: usize,
    pub synced: usize,
    pub suspicious: usize,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct IncrementalScanResult {
    pub all_tracks: Vec<Track>,
    pub summary: ScanSummary,
    pub changed_tracks: Vec<Track>,
    /// Per-track rich metadata (genre/year/bitrate/size/word-timings) for
    /// every scanned track, to persist via `LibraryDb::upsert_track_metadata`.
    pub metadata: Vec<crate::db::TrackMetadata>,
}

pub fn scan_directory(root: impl AsRef<Path>) -> Result<(Vec<Track>, ScanSummary), ScanError> {
    let result = scan_directory_incremental(root, None)?;
    Ok((result.all_tracks, result.summary))
}

pub fn scan_directory_incremental(
    root: impl AsRef<Path>,
    existing: Option<&std::collections::HashMap<String, Track>>,
) -> Result<IncrementalScanResult, ScanError> {
    scan_directory_incremental_with_progress(root, existing, |_, _| {})
}

pub fn scan_directory_incremental_with_progress<F>(
    root: impl AsRef<Path>,
    existing: Option<&std::collections::HashMap<String, Track>>,
    on_progress: F,
) -> Result<IncrementalScanResult, ScanError>
where
    F: FnMut(usize, usize),
{
    scan_directory_incremental_with_backfill(
        root,
        existing,
        &std::collections::HashSet::new(),
        on_progress,
    )
}

/// Like `scan_directory_incremental_with_progress`, but paths in `backfill`
/// (tracks whose stored tag metadata was never captured — e.g. libraries
/// scanned before metadata capture existed) get their tags probed even on
/// the mtime-match fast path, so Genre/Year/Decade browse and smart
/// playlists populate on the next refresh instead of only for files that
/// happen to change on disk.
pub fn scan_directory_incremental_with_backfill<F>(
    root: impl AsRef<Path>,
    existing: Option<&std::collections::HashMap<String, Track>>,
    backfill: &std::collections::HashSet<String>,
    on_progress: F,
) -> Result<IncrementalScanResult, ScanError>
where
    F: FnMut(usize, usize),
{
    let root = root.as_ref();
    if !root.is_dir() {
        return Err(ScanError::RootMissing(root.to_path_buf()));
    }

    let mut paths = Vec::new();
    collect_audio_paths(root, &mut paths)?;
    paths.sort();

    let hints = folder_hints(root, &paths);
    Ok(scan_audio_paths_inner(
        paths,
        existing,
        backfill,
        on_progress,
        &hints,
    ))
}

/// Artist/album hints inferred from the folder layout below the scan root
/// (`Artist/Album/track`, `Album/track` under an artist root, disc folders).
/// Keyed by audio path; only present when the layout actually says something.
fn folder_hints(
    root: &Path,
    paths: &[PathBuf],
) -> std::collections::HashMap<PathBuf, (Option<String>, Option<String>)> {
    let root_name = root
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let root_is_generic = matches!(
        root_name.to_ascii_lowercase().as_str(),
        "" | "music"
            | "songs"
            | "download"
            | "downloads"
            | "mp3"
            | "flac"
            | "audio"
            | "media"
            | "library"
            | "data"
            | "mnt"
            | "users"
            | "user"
            | "home"
            | "desktop"
    );

    let mut hints = std::collections::HashMap::new();
    for path in paths {
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let Some(parent) = rel.parent() else { continue };
        let comps: Vec<String> = parent
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        let hint = match comps.len() {
            0 => (None, None),
            1 => (
                (!root_is_generic && !root_name.is_empty()).then(|| root_name.clone()),
                Some(comps[0].clone()),
            ),
            _ => (Some(comps[0].clone()), Some(comps[1].clone())),
        };
        if hint.0.is_some() || hint.1.is_some() {
            hints.insert(path.clone(), hint);
        }
    }
    hints
}

pub fn scan_audio_paths_incremental<F>(
    paths: Vec<PathBuf>,
    existing: Option<&std::collections::HashMap<String, Track>>,
    on_progress: F,
) -> IncrementalScanResult
where
    F: FnMut(usize, usize),
{
    scan_audio_paths_incremental_with_backfill(
        paths,
        existing,
        &std::collections::HashSet::new(),
        on_progress,
    )
}

pub fn scan_audio_paths_incremental_with_backfill<F>(
    paths: Vec<PathBuf>,
    existing: Option<&std::collections::HashMap<String, Track>>,
    backfill: &std::collections::HashSet<String>,
    on_progress: F,
) -> IncrementalScanResult
where
    F: FnMut(usize, usize),
{
    let hints = std::collections::HashMap::new();
    scan_audio_paths_inner(paths, existing, backfill, on_progress, &hints)
}

fn scan_audio_paths_inner<F>(
    paths: Vec<PathBuf>,
    existing: Option<&std::collections::HashMap<String, Track>>,
    backfill: &std::collections::HashSet<String>,
    mut on_progress: F,
    hints: &std::collections::HashMap<PathBuf, (Option<String>, Option<String>)>,
) -> IncrementalScanResult
where
    F: FnMut(usize, usize),
{
    let total = paths.len();
    let mut tracks = Vec::with_capacity(total);
    let mut changed_tracks = Vec::new();
    let mut summary = ScanSummary {
        total,
        ..ScanSummary::default()
    };

    // Sidecar lyrics are matched case-insensitively (and `.txt` lyrics are
    // recognised) so libraries copied from Windows/macOS or written by other
    // tools still register: `Song.LRC`, `song.lrc`, `Song.txt`.
    let (lrc_sidecars, txt_sidecars) = build_sidecar_index(&paths);
    let mut metadata_rows: Vec<crate::db::TrackMetadata> = Vec::with_capacity(total);

    for (index, path) in paths.into_iter().enumerate() {
        on_progress(index, total);

        let mtime = std::fs::metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64());

        let file_size_bytes = std::fs::metadata(&path).map(|m| m.len()).ok();
        let sidecar_path = resolve_sidecar(&path, &lrc_sidecars, &txt_sidecars);
        let lrc_path = sidecar_path
            .clone()
            .unwrap_or_else(|| path.with_extension("lrc"));
        let path_str = path.to_string_lossy().into_owned();

        if let Some(prev_track) = existing.and_then(|map| map.get(&path_str)) {
            let audio_mtime_matches = match (mtime, prev_track.mtime) {
                (Some(curr), Some(prev)) => (curr - prev).abs() < 0.01,
                _ => false,
            };

            if audio_mtime_matches {
                // Tag probing is skipped on this fast path — except for
                // embedded-lyrics detection (no sidecar) and for tracks in
                // the backfill set whose tag metadata was never captured.
                let needs_probe = backfill.contains(&path_str) || sidecar_path.is_none();
                let probed = needs_probe.then(|| read_metadata(&path));
                let (mut status, mut suspicious_reason, has_word_timings) = match &sidecar_path {
                    Some(sidecar) => {
                        lyric_status(sidecar, prev_track.duration_seconds, &prev_track.title)
                    }
                    None => match probed.as_ref().and_then(|m| m.embedded_lyrics.clone()) {
                        Some(text) => classify_lyrics_text(
                            &text,
                            prev_track.duration_seconds,
                            &prev_track.title,
                        ),
                        None => (LyricsStatus::Missing, None, false),
                    },
                };

                // A user-approved song stays approved across scans: the audit
                // warning it was cleared for must not come back. Missing or
                // plain lyrics are still reported truthfully, only the audit
                // suspicion is silenced.
                if prev_track.audit_approved && status == LyricsStatus::Suspicious {
                    status = LyricsStatus::Synced;
                    suspicious_reason = None;
                }

                let track_changed = status != prev_track.status
                    || suspicious_reason != prev_track.suspicious_reason
                    || prev_track.lrc_path != lrc_path.to_string_lossy();

                let track = Track {
                    audio_path: path_str,
                    lrc_path: lrc_path.to_string_lossy().into_owned(),
                    artist: prev_track.artist.clone(),
                    title: prev_track.title.clone(),
                    album: prev_track.album.clone(),
                    duration_seconds: prev_track.duration_seconds,
                    status,
                    mtime,
                    last_checked: prev_track.last_checked,
                    suspicious_reason,
                    lyrics_offset_ms: prev_track.lyrics_offset_ms,
                    audit_approved: prev_track.audit_approved,
                };

                match status {
                    LyricsStatus::Missing => summary.missing += 1,
                    LyricsStatus::Plain => summary.plain += 1,
                    LyricsStatus::Synced => summary.synced += 1,
                    LyricsStatus::Suspicious => summary.suspicious += 1,
                }

                if track_changed {
                    changed_tracks.push(track.clone());
                }
                metadata_rows.push(crate::db::TrackMetadata {
                    audio_path: track.audio_path.clone(),
                    // Tag fields stay None on the fast path (the DB upsert
                    // COALESCEs, preserving previously captured values);
                    // backfilled tracks carry the freshly probed tags.
                    genre: probed.as_ref().and_then(|m| m.genre.clone()),
                    year: probed.as_ref().and_then(|m| m.year),
                    bitrate_kbps: probed.as_ref().and_then(|m| m.bitrate_kbps),
                    file_size_bytes,
                    has_word_timings,
                    loudness_lufs: None,
                });
                tracks.push(track);
                continue;
            }
        }

        let stem = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("Unknown title");
        // Filename heuristics shared with Identify: leading track numbers,
        // `Artist - Title`, `Title (Artist)`, underscores, en/em dashes.
        let parsed = crate::identify::parse_filename(&path_str);
        let fallback_title = parsed
            .as_ref()
            .map(|p| p.title.clone())
            .unwrap_or_else(|| stem.to_string());
        let (hint_artist, hint_album) = hints.get(&path).cloned().unwrap_or_default();
        let fallback_artist = parsed
            .and_then(|p| p.artist)
            .or(hint_artist)
            .unwrap_or_else(|| "Unknown Artist".to_string());

        let metadata = read_metadata(&path);
        let title = metadata.title.as_deref().unwrap_or(&fallback_title);
        let (mut status, mut suspicious_reason, has_word_timings) = match &sidecar_path {
            Some(sidecar) => lyric_status(sidecar, metadata.duration_seconds, title),
            None => match &metadata.embedded_lyrics {
                Some(text) => classify_lyrics_text(text, metadata.duration_seconds, title),
                None => (LyricsStatus::Missing, None, false),
            },
        };

        // Retagging audio changes its mtime and lands here, but the lyrics file
        // is the same one the user approved: keep the approval so the warning
        // does not reappear just because the file was re-read.
        let approved_prev = existing
            .and_then(|map| map.get(&path_str))
            .map(|track| track.audit_approved)
            .unwrap_or(false);
        if approved_prev && status == LyricsStatus::Suspicious {
            status = LyricsStatus::Synced;
            suspicious_reason = None;
        }

        match status {
            LyricsStatus::Missing => summary.missing += 1,
            LyricsStatus::Plain => summary.plain += 1,
            LyricsStatus::Synced => summary.synced += 1,
            LyricsStatus::Suspicious => summary.suspicious += 1,
        }

        let track = Track {
            audio_path: path_str,
            lrc_path: lrc_path.to_string_lossy().into_owned(),
            artist: metadata.artist.unwrap_or(fallback_artist),
            title: metadata.title.unwrap_or(fallback_title),
            album: metadata
                .album
                .or(hint_album)
                .unwrap_or_else(|| "Unknown Album".to_string()),
            duration_seconds: metadata.duration_seconds,
            status,
            mtime,
            last_checked: None,
            suspicious_reason,
            lyrics_offset_ms: 0,
            audit_approved: approved_prev,
        };

        metadata_rows.push(crate::db::TrackMetadata {
            audio_path: track.audio_path.clone(),
            genre: metadata.genre.clone(),
            year: metadata.year,
            bitrate_kbps: metadata.bitrate_kbps,
            file_size_bytes,
            has_word_timings,
            loudness_lufs: None,
        });
        changed_tracks.push(track.clone());
        tracks.push(track);
    }

    on_progress(total, total);

    IncrementalScanResult {
        all_tracks: tracks,
        summary,
        changed_tracks,
        metadata: metadata_rows,
    }
}

pub fn collect_audio_paths(directory: &Path, paths: &mut Vec<PathBuf>) -> Result<(), ScanError> {
    let mut visited = std::collections::HashSet::new();
    collect_audio_paths_inner(directory, paths, &mut visited)
}

fn collect_audio_paths_inner(
    directory: &Path,
    paths: &mut Vec<PathBuf>,
    visited: &mut std::collections::HashSet<PathBuf>,
) -> Result<(), ScanError> {
    // Directory symlinks are followed (common for libraries that link into a
    // shared-disk `Music` folder), but each real directory is walked once:
    // a link back to an ancestor would otherwise recurse forever.
    let canonical = fs::canonicalize(directory).unwrap_or_else(|_| directory.to_path_buf());
    if !visited.insert(canonical) {
        return Ok(());
    }
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            // Hidden and OS-junk folders never hold library tracks; skipping
            // them also avoids descending into thumbnail/trash caches.
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') || is_junk_dir(&name) {
                continue;
            }
            collect_audio_paths_inner(&path, paths, visited)?;
        } else if is_supported_audio(&path) {
            paths.push(path);
        }
    }
    Ok(())
}

fn is_junk_dir(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "$recycle.bin"
            | "system volume information"
            | "#recycle"
            | "@eadir"
            | ".thumbnails"
            | "lost+found"
    )
}

fn is_supported_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| AUDIO_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

struct AudioMetadata {
    artist: Option<String>,
    title: Option<String>,
    album: Option<String>,
    genre: Option<String>,
    year: Option<i32>,
    bitrate_kbps: Option<u32>,
    duration_seconds: Option<f64>,
    embedded_lyrics: Option<String>,
}

fn non_empty(value: Option<std::borrow::Cow<'_, str>>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Lyrics stored in the audio file's tags (`ItemKey::Lyrics`), when present.
/// Used when no sidecar file exists so embedded-only libraries still show
/// their lyrics in the player instead of reporting Missing.
pub fn embedded_lyrics(path: &Path) -> Option<String> {
    read_metadata(path).embedded_lyrics
}

fn read_metadata(path: &Path) -> AudioMetadata {
    let Ok(tagged_file) = Probe::open(path).and_then(|probe| probe.read()) else {
        return AudioMetadata {
            artist: None,
            title: None,
            album: None,
            genre: None,
            year: None,
            bitrate_kbps: None,
            duration_seconds: None,
            embedded_lyrics: None,
        };
    };
    let tag = tagged_file
        .primary_tag()
        .or_else(|| tagged_file.first_tag());
    AudioMetadata {
        artist: tag.and_then(|tag| non_empty(tag.artist())),
        title: tag.and_then(|tag| non_empty(tag.title())),
        album: tag.and_then(|tag| non_empty(tag.album())),
        genre: tag.and_then(|tag| non_empty(tag.genre())),
        year: tag
            .and_then(|tag| tag.year())
            .filter(|year| *year > 0)
            .map(|year| year as i32),
        bitrate_kbps: tagged_file
            .properties()
            .audio_bitrate()
            .filter(|bps| *bps > 0)
            .map(|bps| (bps / 1000).max(1)),
        duration_seconds: Some(tagged_file.properties().duration().as_secs_f64())
            .filter(|duration| *duration > 0.0),
        embedded_lyrics: tag.and_then(|tag| {
            tag.items()
                .find(|item| *item.key() == lofty::tag::ItemKey::Lyrics)
                .and_then(|item| match item.value() {
                    lofty::tag::ItemValue::Text(text) => Some(text.clone()),
                    _ => None,
                })
                .filter(|text| !text.trim().is_empty())
        }),
    }
}

/// Index same-folder `.lrc`/`.txt` sidecars by (parent, normalized stem) so
/// resolution does not depend on filename case or `_`/space variations.
type SidecarIndex = std::collections::HashMap<(PathBuf, String), PathBuf>;

fn build_sidecar_index(paths: &[PathBuf]) -> (SidecarIndex, SidecarIndex) {
    let mut lrc = std::collections::HashMap::new();
    let mut txt = std::collections::HashMap::new();
    let mut parents: Vec<PathBuf> = paths
        .iter()
        .filter_map(|p| p.parent().map(Path::to_path_buf))
        .collect();
    parents.sort();
    parents.dedup();
    for parent in parents {
        let Ok(entries) = fs::read_dir(&parent) else {
            continue;
        };
        for entry in entries.flatten() {
            let file_path = entry.path();
            if !file_path.is_file() {
                continue;
            }
            let Some(ext) = file_path.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            let Some(stem) = file_path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let key = (parent.clone(), normalized_stem(stem));
            if ext.eq_ignore_ascii_case("lrc") {
                lrc.entry(key).or_insert_with(|| file_path.clone());
            } else if ext.eq_ignore_ascii_case("txt") {
                txt.entry(key).or_insert_with(|| file_path.clone());
            }
        }
    }
    (lrc, txt)
}

fn normalized_stem(stem: &str) -> String {
    stem.to_ascii_lowercase()
        .replace('_', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn resolve_sidecar(
    audio_path: &Path,
    lrc_sidecars: &SidecarIndex,
    txt_sidecars: &SidecarIndex,
) -> Option<PathBuf> {
    let exact = audio_path.with_extension("lrc");
    if exact.is_file() {
        return Some(exact);
    }
    let parent = audio_path.parent()?;
    let stem = audio_path.file_stem()?.to_str()?;
    let key = (parent.to_path_buf(), normalized_stem(stem));
    if let Some(found) = lrc_sidecars.get(&key) {
        return Some(found.clone());
    }
    // Plain-text lyrics written as `<stem>.txt` by other tools count as the
    // track's lyrics, but only when the content actually looks like lyrics
    // (a credits/readme file next to every song must not qualify).
    let txt = txt_sidecars.get(&key)?;
    let contents = fs::read_to_string(txt).ok()?;
    looks_like_lyrics_text(&contents).then(|| txt.clone())
}

fn looks_like_lyrics_text(contents: &str) -> bool {
    let non_empty_lines = contents.lines().filter(|l| !l.trim().is_empty()).count();
    non_empty_lines >= 4 && contents.trim().len() >= 80
}

fn lyric_status(
    path: &Path,
    duration_seconds: Option<f64>,
    title: &str,
) -> (LyricsStatus, Option<String>, bool) {
    let Ok(contents) = fs::read_to_string(path) else {
        return (LyricsStatus::Missing, None, false);
    };
    classify_lyrics_text(&contents, duration_seconds, title)
}

fn classify_lyrics_text(
    contents: &str,
    duration_seconds: Option<f64>,
    title: &str,
) -> (LyricsStatus, Option<String>, bool) {
    let has_word_timings = crate::lrc::has_word_timings(contents);
    if contents.trim().is_empty() {
        (LyricsStatus::Missing, None, false)
    } else if crate::lrc::is_synced(contents) {
        let report = crate::lrc::audit_lrc(contents, duration_seconds, title, &[]);
        let suspicious_issues: Vec<_> = report
            .issues
            .into_iter()
            .filter(|i| {
                !matches!(
                    i,
                    crate::lrc::LrcIssue::Empty | crate::lrc::LrcIssue::NotSynced
                )
            })
            .collect();
        if !suspicious_issues.is_empty() {
            let reason = suspicious_issues
                .iter()
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            (LyricsStatus::Suspicious, Some(reason), has_word_timings)
        } else {
            (LyricsStatus::Synced, None, has_word_timings)
        }
    } else {
        (LyricsStatus::Plain, None, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn scans_supported_files_and_falls_back_to_filename_metadata() {
        let root = std::env::temp_dir().join(format!(
            "synced-lyrics-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("Artist - Song.mp3"), []).unwrap();
        fs::write(root.join("ignored.txt"), []).unwrap();
        fs::write(
            root.join("Artist - Song.lrc"),
            "[00:01]a\n[00:02]b\n[00:03]c",
        )
        .unwrap();

        let (tracks, summary) = scan_directory(&root).unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].artist, "Artist");
        assert_eq!(tracks[0].title, "Song");
        assert_eq!(summary.synced, 1);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reports_each_lyrics_status_in_summary() {
        let root = std::env::temp_dir().join(format!(
            "synced-lyrics-status-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("Artist - Missing.mp3"), []).unwrap();
        fs::write(root.join("Artist - Plain.mp3"), []).unwrap();
        fs::write(root.join("Artist - Plain.lrc"), "plain lyrics").unwrap();
        fs::write(root.join("Artist - Synced.mp3"), []).unwrap();
        fs::write(
            root.join("Artist - Synced.lrc"),
            "[00:01]a\n[00:02]b\n[00:03]c",
        )
        .unwrap();

        let (_, summary) = scan_directory(&root).unwrap();
        assert_eq!(summary.total, 3);
        assert_eq!(summary.missing, 1);
        assert_eq!(summary.plain, 1);
        assert_eq!(summary.synced, 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn incremental_scan_skips_metadata_when_mtime_matches() {
        let root = std::env::temp_dir().join(format!(
            "synced-lyrics-mtime-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let audio_path = root.join("Artist - Song.mp3");
        fs::write(&audio_path, []).unwrap();
        let lrc_path = root.join("Artist - Song.lrc");
        fs::write(&lrc_path, "[00:01]a\n[00:02]b\n[00:03]c").unwrap();

        let mtime = std::fs::metadata(&audio_path)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();

        let mut existing = std::collections::HashMap::new();
        existing.insert(
            audio_path.to_string_lossy().into_owned(),
            Track {
                audio_path: audio_path.to_string_lossy().into_owned(),
                lrc_path: lrc_path.to_string_lossy().into_owned(),
                artist: "PreExistingArtist".to_string(),
                title: "PreExistingTitle".to_string(),
                album: "PreExistingAlbum".to_string(),
                duration_seconds: Some(4.0),
                status: LyricsStatus::Synced,
                mtime: Some(mtime),
                last_checked: None,
                suspicious_reason: None,
                lyrics_offset_ms: 0,
                audit_approved: false,
            },
        );

        let result = scan_directory_incremental(&root, Some(&existing)).unwrap();
        assert_eq!(result.all_tracks.len(), 1);
        assert_eq!(result.all_tracks[0].artist, "PreExistingArtist");
        assert_eq!(result.all_tracks[0].album, "PreExistingAlbum");
        assert_eq!(result.all_tracks[0].status, LyricsStatus::Synced);
        assert!(
            result.changed_tracks.is_empty(),
            "Unchanged track must not be marked as changed!"
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn approved_track_stays_synced_when_a_rescan_audits_it_suspicious() {
        let root = std::env::temp_dir().join(format!(
            "synced-lyrics-approved-scan-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let audio_path = root.join("Artist - Backwards.mp3");
        fs::write(&audio_path, []).unwrap();
        let lrc_path = root.join("Artist - Backwards.lrc");
        fs::write(
            &lrc_path,
            "[00:20.00]Line 2\n[00:10.00]Line 1\n[00:30.00]Line 3",
        )
        .unwrap();

        let mtime = std::fs::metadata(&audio_path)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();

        let mut existing = std::collections::HashMap::new();
        existing.insert(
            audio_path.to_string_lossy().into_owned(),
            Track {
                audio_path: audio_path.to_string_lossy().into_owned(),
                lrc_path: lrc_path.to_string_lossy().into_owned(),
                artist: "Artist".to_string(),
                title: "Backwards".to_string(),
                album: "Album".to_string(),
                duration_seconds: None,
                status: LyricsStatus::Suspicious,
                mtime: Some(mtime),
                last_checked: None,
                suspicious_reason: Some("Words or lines out of order".to_string()),
                lyrics_offset_ms: 0,
                audit_approved: true,
            },
        );

        let result = scan_directory_incremental(&root, Some(&existing)).unwrap();
        assert_eq!(result.all_tracks.len(), 1);
        assert_eq!(result.all_tracks[0].status, LyricsStatus::Synced);
        assert_eq!(result.all_tracks[0].suspicious_reason, None);
        assert!(result.all_tracks[0].audit_approved);
        assert_eq!(result.summary.synced, 1);
        assert_eq!(result.summary.suspicious, 0);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn approved_track_without_lyrics_still_reports_missing() {
        let root = std::env::temp_dir().join(format!(
            "synced-lyrics-approved-missing-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let audio_path = root.join("Artist - Song.mp3");
        fs::write(&audio_path, []).unwrap();

        let mtime = std::fs::metadata(&audio_path)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();

        let mut existing = std::collections::HashMap::new();
        existing.insert(
            audio_path.to_string_lossy().into_owned(),
            Track {
                audio_path: audio_path.to_string_lossy().into_owned(),
                lrc_path: root
                    .join("Artist - Song.lrc")
                    .to_string_lossy()
                    .into_owned(),
                artist: "Artist".to_string(),
                title: "Song".to_string(),
                album: "Album".to_string(),
                duration_seconds: None,
                status: LyricsStatus::Synced,
                mtime: Some(mtime),
                last_checked: None,
                suspicious_reason: None,
                lyrics_offset_ms: 0,
                audit_approved: true,
            },
        );

        let result = scan_directory_incremental(&root, Some(&existing)).unwrap();
        assert_eq!(result.all_tracks[0].status, LyricsStatus::Missing);
        assert!(result.all_tracks[0].audit_approved);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn scanner_marks_suspicious_lyrics_with_reason() {
        let root = std::env::temp_dir().join(format!(
            "synced-lyrics-suspicious-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("Artist - Backwards.mp3"), []).unwrap();
        fs::write(
            root.join("Artist - Backwards.lrc"),
            "[00:20.00]Line 2\n[00:10.00]Line 1\n[00:30.00]Line 3",
        )
        .unwrap();

        let (tracks, summary) = scan_directory(&root).unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].status, LyricsStatus::Suspicious);
        assert!(tracks[0].suspicious_reason.is_some());
        assert!(tracks[0]
            .suspicious_reason
            .as_ref()
            .unwrap()
            .contains("Words or lines out of order"));
        assert_eq!(summary.suspicious, 1);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn scanner_uses_folder_hints_and_case_insensitive_sidecars() {
        let root = std::env::temp_dir().join(format!(
            "synced-lyrics-folder-hints-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let album_dir = root.join("Some Artist").join("Some Album");
        fs::create_dir_all(&album_dir).unwrap();
        fs::write(album_dir.join("01. Untitled Song.flac"), []).unwrap();
        fs::write(
            album_dir.join("01. UNTITLED SONG.LRC"),
            "[00:01]a\n[00:02]b\n[00:03]c",
        )
        .unwrap();
        // Hidden junk folders are not descended into.
        let hidden = root.join(".thumbnails");
        fs::create_dir_all(&hidden).unwrap();
        fs::write(hidden.join("Artist - Hidden.mp3"), []).unwrap();

        let (tracks, summary) = scan_directory(&root).unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].artist, "Some Artist");
        assert_eq!(tracks[0].album, "Some Album");
        assert_eq!(tracks[0].title, "Untitled Song");
        assert_eq!(summary.synced, 1);
        assert!(tracks[0].lrc_path.to_ascii_lowercase().ends_with(".lrc"));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn scanner_recognises_txt_lyrics_sidecars() {
        let root = std::env::temp_dir().join(format!(
            "synced-lyrics-txt-sidecar-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("Artist - Plain Song.mp3"), []).unwrap();
        fs::write(
            root.join("Artist - Plain Song.txt"),
            "first line of the lyrics here\nsecond line follows on\nthird line keeps going\nfourth line ends the verse",
        )
        .unwrap();

        let (tracks, summary) = scan_directory(&root).unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(summary.plain, 1);
        assert!(tracks[0].lrc_path.ends_with(".txt"));

        fs::remove_dir_all(root).unwrap();
    }
}
