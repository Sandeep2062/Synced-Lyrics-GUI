//! Mp3tag-style audio-tag editor.
//!
//! Single-file mode: every field on screen is exactly what saving writes,
//! an emptied field clears its tag. Batch mode (multi-selected tracks):
//! only fields the user actually edited are applied — untouched fields
//! keep each file's value, an edited blank clears that tag everywhere.
//! Saving goes through `lyrics_core` (Lofty), then the library rows, the
//! database and the cached row covers are refreshed so the list never
//! shows stale values. The cover can be replaced, removed, or fetched
//! from MusicBrainz; single files can also be renamed from a template.

use crate::art_loader::{decode_cover_rgb, track_cover_now, ArtLoader};
use crate::library_model::{
    format_time, invalidate_track_cover, load_library_into_ui, open_database, same_audio_path,
    AppState,
};
use crate::playback::RodioAudioEngine;
use crate::MainWindow;
use lyrics_core::{
    apply_organize_plan, content_duplicate_groups, create_tag_snapshot, delete_rename_undo,
    delete_tag_snapshot, embed_sidecar_lyrics, embedded_lyrics_info, embedded_lyrics_preview,
    extract_embedded_lyrics_to_sidecar, fetch_cover_art, fetch_cover_candidates,
    fetch_discogs_cover_art, fetch_musicbrainz_release, filename_tag_patch,
    fingerprint_with_fpcalc, folder_cover_candidate, format_bpm, format_number_pair, format_size,
    latest_rename_undo, latest_tag_snapshot, load_rename_undo, load_tag_snapshot, lookup_acoustid,
    lookup_musicbrainz_match, measure_album_loudness, measure_loudness_detailed,
    optimize_embedded_cover, parse_filename, parse_number_pair, parse_year, plan_batch_rename,
    plan_musicbrainz_release, plan_organize, prune_tag_snapshots, read_cover_image,
    read_replay_gain, read_tags, rename_audio_file, render_filename_template, restore_tag_snapshot,
    save_rename_undo, search_musicbrainz_releases, write_replay_gain, write_tags, write_tags_patch,
    AcoustIdMatch, AudioTags, BatchRenameItem, CoverAction, CoverCandidate, FingerprintRecord,
    LyricsStatus, MusicBrainzMatch, MusicBrainzReleaseLocalTrack, OrganizeItem, OrganizePlanItem,
    ReplayGainValues, TagPatch, Track, TrackMetadata,
};
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Default)]
pub(crate) struct TagEditorSession {
    /// One track in single mode, many in batch mode.
    pub(crate) targets: Vec<Track>,
    pub(crate) batch: bool,
    /// Album/artist list a single-song edit was opened from, so Prev/Next
    /// can walk the album without reopening the editor per song. Empty
    /// when the editor was opened directly on one track.
    pub(crate) batch_context: Vec<Track>,
    /// Index of the currently open song inside `batch_context`.
    pub(crate) batch_index: usize,
    /// Songs the picker shows as saved (saved during this walk).
    pub(crate) batch_saved: HashSet<String>,
    pub(crate) cover_action: CoverAction,
    /// Field names the user edited (batch mode: only these are applied).
    pub(crate) edited_fields: HashSet<String>,
    /// Planned batch renames waiting for preview confirmation.
    pub(crate) pending_batch_rename: Vec<BatchRenameItem>,
    /// AcoustID matches waiting for preview confirmation: `(audio_path, match)`.
    pub(crate) pending_acoustid: Vec<(String, AcoustIdMatch)>,
    /// MusicBrainz auto-tag matches waiting for preview confirmation.
    pub(crate) pending_autotag: Vec<(String, MusicBrainzMatch)>,
    /// Measured ReplayGain values waiting for preview confirmation:
    /// `(audio_path, track loudness LUFS, values to write)`.
    pub(crate) pending_replaygain: Vec<(String, f64, ReplayGainValues)>,
    /// Release-level MusicBrainz patches waiting for preview confirmation.
    pub(crate) pending_release: Vec<(String, TagPatch)>,
    /// Cover candidates waiting for a pick in the cover manager.
    pub(crate) pending_covers: Vec<CoverCandidate>,
    /// Organize-library move plan waiting for preview confirmation.
    pub(crate) pending_organize: Vec<OrganizePlanItem>,
}

fn file_name_of(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string())
}

fn file_mtime(path: &str) -> Option<f64> {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|age| age.as_secs_f64())
}

/// What the library row should display after a save. Mirrors the scanner:
/// a tag the user cleared falls back to the filename heuristics, so the row
/// matches what the next rescan would show instead of going blank.
fn display_values(audio_path: &str, tags: &AudioTags) -> (String, String, String) {
    let parsed = parse_filename(audio_path);
    let stem = Path::new(audio_path)
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let title = if !tags.title.trim().is_empty() {
        tags.title.trim().to_string()
    } else if let Some(parsed) = &parsed {
        parsed.title.clone()
    } else {
        stem
    };
    let artist = if !tags.artist.trim().is_empty() {
        tags.artist.trim().to_string()
    } else if let Some(artist) = parsed.and_then(|p| p.artist) {
        artist
    } else {
        "Unknown Artist".to_string()
    };
    let album = if !tags.album.trim().is_empty() {
        tags.album.trim().to_string()
    } else {
        "Unknown Album".to_string()
    };
    (artist, title, album)
}

fn file_info_text(track: &Track) -> String {
    let mut parts = Vec::new();
    if let Some(extension) = Path::new(&track.audio_path).extension() {
        parts.push(extension.to_string_lossy().to_ascii_uppercase());
    }
    if let Ok(metadata) = std::fs::metadata(&track.audio_path) {
        parts.push(format_size(metadata.len()));
    }
    if let Some(duration) = track.duration_seconds {
        parts.push(format_time(duration));
    }
    parts.join(" · ")
}

/// A stand-in track for a file that is not in the library yet (the
/// `--edit-tags` launch path): tags first, filename heuristics second —
/// the same fallbacks the scanner uses.
fn synthetic_track(audio_path: &str) -> Track {
    let tags = read_tags(audio_path).unwrap_or_default();
    let (artist, title, album) = display_values(audio_path, &tags);
    Track {
        audio_path: audio_path.to_string(),
        lrc_path: Path::new(audio_path)
            .with_extension("lrc")
            .to_string_lossy()
            .into_owned(),
        artist,
        title,
        album,
        duration_seconds: None,
        status: LyricsStatus::Missing,
        mtime: None,
        last_checked: None,
        suspicious_reason: None,
        lyrics_offset_ms: 0,
        audit_approved: false,
    }
}

/// Tags to show when the file's own tags cannot be read: the scanner's
/// artist/title/album, so the editor still opens with honest values.
fn fallback_tags(track: &Track) -> AudioTags {
    AudioTags {
        artist: track.artist.clone(),
        title: track.title.clone(),
        album: track.album.clone(),
        ..Default::default()
    }
}

/// Persist one saved track: display values + mtime on the row, genre/year
/// on the metadata row (read-modify-write so word-timings/loudness keep
/// their scanned values), and a history entry. Returns the stored track.
fn persist_saved_tags(target: &Track, tags: &AudioTags) -> Result<Track, String> {
    let (artist, title, album) = display_values(&target.audio_path, tags);
    let mut updated = target.clone();
    updated.artist = artist;
    updated.title = title;
    updated.album = album;
    updated.mtime = file_mtime(&target.audio_path);

    let db = open_database()?;
    db.upsert_tracks(std::slice::from_ref(&updated))
        .map_err(|e| e.to_string())?;
    let mut metadata = db
        .track_metadata_map()
        .map_err(|e| e.to_string())?
        .remove(&updated.audio_path)
        .unwrap_or_default();
    metadata.audio_path = updated.audio_path.clone();
    metadata.genre = (!tags.genre.trim().is_empty()).then(|| tags.genre.trim().to_string());
    metadata.year = tags.year.map(|year| year as i32);
    metadata.file_size_bytes = std::fs::metadata(&updated.audio_path).map(|m| m.len()).ok();
    db.upsert_track_metadata(&[TrackMetadata {
        has_word_timings: metadata.has_word_timings,
        loudness_lufs: metadata.loudness_lufs,
        ..metadata
    }])
    .map_err(|e| e.to_string())?;
    let _ = db.add_history(&updated.audio_path, "edit-tags", None, "Updated audio tags");
    Ok(updated)
}

fn parse_bpm_field(input: &str) -> Result<Option<f64>, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let value: f64 = trimmed
        .parse()
        .map_err(|_| format!("BPM must be a number like 128 or 128.5, got '{input}'"))?;
    if !value.is_finite() || value <= 0.0 {
        return Err(format!("BPM must be positive, got '{input}'"));
    }
    Ok(Some(value))
}

fn replaygain_info_text(values: &ReplayGainValues) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(gain) = values.track_gain_db {
        parts.push(format!("track {gain:+.2} dB"));
    }
    if let Some(peak) = values.track_peak {
        parts.push(format!("peak {peak:.3}"));
    }
    if let Some(gain) = values.album_gain_db {
        parts.push(format!("album {gain:+.2} dB"));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("ReplayGain tags: {}", parts.join(" · "))
    }
}

/// The full tag set currently on screen (single-file save + rename).
fn tags_from_window(w: &MainWindow) -> Result<AudioTags, String> {
    let year = parse_year(w.get_tag_editor_year().as_str())?;
    let (track_number, track_total) = parse_number_pair(w.get_tag_editor_track().as_str())?;
    let (disc_number, disc_total) = parse_number_pair(w.get_tag_editor_disc().as_str())?;
    Ok(AudioTags {
        title: w.get_tag_editor_title().to_string(),
        artist: w.get_tag_editor_artist().to_string(),
        album: w.get_tag_editor_album().to_string(),
        album_artist: w.get_tag_editor_album_artist().to_string(),
        composer: w.get_tag_editor_composer().to_string(),
        genre: w.get_tag_editor_genre().to_string(),
        year,
        track_number,
        track_total,
        disc_number,
        disc_total,
        comment: w.get_tag_editor_comment().to_string(),
        compilation: w.get_tag_editor_compilation(),
        bpm: parse_bpm_field(w.get_tag_editor_bpm().as_str())?,
        musical_key: w.get_tag_editor_musical_key().to_string(),
        isrc: w.get_tag_editor_isrc().to_string(),
        label: w.get_tag_editor_label().to_string(),
        musicbrainz_track_id: w.get_tag_editor_musicbrainz_track_id().to_string(),
        musicbrainz_release_id: w.get_tag_editor_musicbrainz_release_id().to_string(),
        musicbrainz_artist_id: w.get_tag_editor_musicbrainz_artist_id().to_string(),
        musicbrainz_album_artist_id: w.get_tag_editor_musicbrainz_album_artist_id().to_string(),
        acoustid_id: w.get_tag_editor_acoustid_id().to_string(),
        cover: None,
    })
}

/// The batch patch from the edited fields only. Numeric fields are parsed
/// only when edited, so a typo there never blocks untouched fields.
fn patch_from_window(w: &MainWindow, edited: &HashSet<String>) -> Result<TagPatch, String> {
    let mut patch = TagPatch::default();
    if edited.contains("title") {
        patch.title = Some(w.get_tag_editor_title().to_string());
    }
    if edited.contains("artist") {
        patch.artist = Some(w.get_tag_editor_artist().to_string());
    }
    if edited.contains("album") {
        patch.album = Some(w.get_tag_editor_album().to_string());
    }
    if edited.contains("album-artist") {
        patch.album_artist = Some(w.get_tag_editor_album_artist().to_string());
    }
    if edited.contains("composer") {
        patch.composer = Some(w.get_tag_editor_composer().to_string());
    }
    if edited.contains("genre") {
        patch.genre = Some(w.get_tag_editor_genre().to_string());
    }
    if edited.contains("comment") {
        patch.comment = Some(w.get_tag_editor_comment().to_string());
    }
    if edited.contains("year") {
        patch.year = Some(parse_year(w.get_tag_editor_year().as_str())?);
    }
    if edited.contains("track") {
        let (number, total) = parse_number_pair(w.get_tag_editor_track().as_str())?;
        patch.track_number = Some(number);
        patch.track_total = Some(total);
    }
    if edited.contains("disc") {
        let (number, total) = parse_number_pair(w.get_tag_editor_disc().as_str())?;
        patch.disc_number = Some(number);
        patch.disc_total = Some(total);
    }
    if edited.contains("compilation") {
        patch.compilation = Some(w.get_tag_editor_compilation());
    }
    if edited.contains("bpm") {
        patch.bpm = Some(parse_bpm_field(w.get_tag_editor_bpm().as_str())?);
    }
    if edited.contains("musical-key") {
        patch.musical_key = Some(w.get_tag_editor_musical_key().to_string());
    }
    if edited.contains("isrc") {
        patch.isrc = Some(w.get_tag_editor_isrc().to_string());
    }
    if edited.contains("label") {
        patch.label = Some(w.get_tag_editor_label().to_string());
    }
    if edited.contains("musicbrainz-track-id") {
        patch.musicbrainz_track_id = Some(w.get_tag_editor_musicbrainz_track_id().to_string());
    }
    if edited.contains("musicbrainz-release-id") {
        patch.musicbrainz_release_id = Some(w.get_tag_editor_musicbrainz_release_id().to_string());
    }
    if edited.contains("musicbrainz-artist-id") {
        patch.musicbrainz_artist_id = Some(w.get_tag_editor_musicbrainz_artist_id().to_string());
    }
    if edited.contains("musicbrainz-album-artist-id") {
        patch.musicbrainz_album_artist_id =
            Some(w.get_tag_editor_musicbrainz_album_artist_id().to_string());
    }
    if edited.contains("acoustid-id") {
        patch.acoustid_id = Some(w.get_tag_editor_acoustid_id().to_string());
    }
    Ok(patch)
}

fn rename_undo_root() -> Option<PathBuf> {
    lyrics_core::app_data_dir()
        .ok()
        .map(|dir| dir.join("rename-undo"))
}

/// Targets for a context-menu batch action: the multi-selection when the
/// row belongs to it, otherwise just that row's track.
fn selection_or_row(state: &Arc<Mutex<AppState>>, row_idx: i32) -> Vec<Track> {
    let Ok(guard) = state.lock() else {
        return Vec::new();
    };
    let Some(row_track) = guard
        .filtered_tracks
        .get(row_idx as usize)
        .and_then(|&idx| guard.all_tracks.get(idx))
        .cloned()
    else {
        return Vec::new();
    };
    if guard.selected_paths.len() > 1 && guard.selected_paths.contains(&row_track.audio_path) {
        guard
            .all_tracks
            .iter()
            .filter(|t| guard.selected_paths.contains(&t.audio_path))
            .cloned()
            .collect()
    } else {
        vec![row_track]
    }
}

fn tag_undo_root() -> Option<PathBuf> {
    lyrics_core::app_data_dir()
        .ok()
        .map(|dir| dir.join("tag-undo"))
}

/// Best-effort snapshot of the given files' tags+covers before a mutating
/// operation, so "Undo Tags" can restore them. Keeps the newest 10.
fn snapshot_paths(paths: &[String], label: &str) {
    let Some(root) = tag_undo_root() else { return };
    if create_tag_snapshot(&root, label, paths).is_ok() {
        prune_tag_snapshots(&root, 10);
    }
}

fn snapshot_targets(targets: &[Track], label: &str) {
    let paths: Vec<String> = targets.iter().map(|t| t.audio_path.clone()).collect();
    snapshot_paths(&paths, label);
}

/// The embedded-lyrics line shown under the cover column.
fn embedded_info_text(audio_path: &str) -> String {
    embedded_lyrics_info(audio_path)
        .map(|info| info.display_text())
        .unwrap_or_default()
}

fn set_status(w: &MainWindow, message: impl Into<SharedString>, is_error: bool) {
    w.set_tag_editor_status_is_error(is_error);
    w.set_tag_editor_status_message(message.into());
}

pub(crate) fn open_tag_editor_for_track(
    window: &MainWindow,
    track: Track,
    art_loader: &Arc<ArtLoader>,
    session: &Arc<Mutex<TagEditorSession>>,
) {
    let (tags, read_error) = match read_tags(&track.audio_path) {
        Ok(tags) => (tags, None),
        Err(error) => (fallback_tags(&track), Some(error.to_string())),
    };

    if let Ok(mut s) = session.lock() {
        s.targets = vec![track.clone()];
        s.batch = false;
        s.cover_action = CoverAction::Keep;
        s.edited_fields.clear();
        // A fresh single-track open leaves any previous album walk
        // behind; open_batch_track_at re-installs it right after, and
        // the walk's saved-marks carry over with it.
        s.batch_context.clear();
        s.batch_index = 0;
    }

    window.set_tag_editor_batch_mode(false);
    window.set_tag_editor_in_batch_context(false);
    window.set_tag_editor_batch_track_names(slint::ModelRc::new(slint::VecModel::from(Vec::<
        crate::BatchTrackRow,
    >::new(
    ))));
    window.set_tag_editor_batch_filter("".into());
    window.set_tag_editor_batch_picker_open(false);
    window.set_tag_editor_rename_template("{artist} - {title}".into());
    window.set_tag_editor_title(tags.title.trim().into());
    window.set_tag_editor_artist(tags.artist.trim().into());
    window.set_tag_editor_album(tags.album.trim().into());
    window.set_tag_editor_album_artist(tags.album_artist.trim().into());
    window.set_tag_editor_composer(tags.composer.trim().into());
    window.set_tag_editor_genre(tags.genre.trim().into());
    window.set_tag_editor_year(tags.year.map(|y| y.to_string()).unwrap_or_default().into());
    window.set_tag_editor_track(format_number_pair(tags.track_number, tags.track_total).into());
    window.set_tag_editor_disc(format_number_pair(tags.disc_number, tags.disc_total).into());
    window.set_tag_editor_comment(tags.comment.trim().into());
    window.set_tag_editor_compilation(tags.compilation);
    window.set_tag_editor_bpm(tags.bpm.map(format_bpm).unwrap_or_default().into());
    window.set_tag_editor_musical_key(tags.musical_key.trim().into());
    window.set_tag_editor_isrc(tags.isrc.trim().into());
    window.set_tag_editor_label(tags.label.trim().into());
    window.set_tag_editor_replaygain_info(
        read_replay_gain(&track.audio_path)
            .map(|values| replaygain_info_text(&values))
            .unwrap_or_default()
            .into(),
    );
    window.set_tag_editor_musicbrainz_track_id(tags.musicbrainz_track_id.trim().into());
    window.set_tag_editor_musicbrainz_release_id(tags.musicbrainz_release_id.trim().into());
    window.set_tag_editor_musicbrainz_artist_id(tags.musicbrainz_artist_id.trim().into());
    window
        .set_tag_editor_musicbrainz_album_artist_id(tags.musicbrainz_album_artist_id.trim().into());
    window.set_tag_editor_acoustid_id(tags.acoustid_id.trim().into());
    window.set_tag_editor_embedded_lyrics_info(embedded_info_text(&track.audio_path).into());
    window.set_tag_editor_embedded_lyrics_preview(
        embedded_lyrics_preview(&track.audio_path)
            .unwrap_or_default()
            .into(),
    );

    let cover_image = track_cover_now(&track, art_loader);
    let has_cover = cover_image.is_some() || tags.cover.is_some();
    window.set_tag_editor_has_cover(has_cover);
    if let Some(image) = cover_image {
        window.set_tag_editor_cover(image);
    }
    window.set_tag_editor_cover_info(
        tags.cover
            .as_ref()
            .map(|cover| cover.display_text())
            .unwrap_or_else(|| "No cover art".to_string())
            .into(),
    );
    window.set_tag_editor_file_name(file_name_of(&track.audio_path).into());
    window.set_tag_editor_file_path(track.audio_path.clone().into());
    window.set_tag_editor_file_info(file_info_text(&track).into());
    window.set_tag_editor_is_dirty(false);
    match read_error {
        Some(error) => set_status(window, format!("Could not read tags: {error}"), true),
        None => set_status(window, SharedString::new(), false),
    }
    window.set_tag_editor_open(true);
}

/// Batch open: a field shows its common value when every file agrees and
/// stays blank ("(keep)" placeholder) otherwise. Only edited fields are
/// applied on save (see `patch_from_window`).
pub(crate) fn open_tag_editor_batch(
    window: &MainWindow,
    tracks: Vec<Track>,
    art_loader: &Arc<ArtLoader>,
    session: &Arc<Mutex<TagEditorSession>>,
) {
    if tracks.is_empty() {
        return;
    }
    let all_tags: Vec<AudioTags> = tracks
        .iter()
        .map(|track| read_tags(&track.audio_path).unwrap_or_else(|_| fallback_tags(track)))
        .collect();
    let common = |pick: &dyn Fn(&AudioTags) -> String| -> String {
        let first = pick(&all_tags[0]);
        if all_tags.iter().all(|tags| pick(tags) == first) {
            first
        } else {
            String::new()
        }
    };

    if let Ok(mut s) = session.lock() {
        s.targets = tracks.clone();
        s.batch = true;
        s.cover_action = CoverAction::Keep;
        s.edited_fields.clear();
        s.batch_context = tracks.clone();
        s.batch_index = 0;
        s.batch_saved.clear();
    }

    window.set_tag_editor_batch_mode(true);
    window.set_tag_editor_in_batch_context(false);
    window.set_tag_editor_batch_index(0);
    window.set_tag_editor_batch_total(tracks.len() as i32);
    window.set_tag_editor_batch_filter("".into());
    refresh_batch_rows(window, session, "");
    window.set_tag_editor_title(common(&|t| t.title.trim().to_string()).into());
    window.set_tag_editor_artist(common(&|t| t.artist.trim().to_string()).into());
    window.set_tag_editor_album(common(&|t| t.album.trim().to_string()).into());
    window.set_tag_editor_album_artist(common(&|t| t.album_artist.trim().to_string()).into());
    window.set_tag_editor_composer(common(&|t| t.composer.trim().to_string()).into());
    window.set_tag_editor_genre(common(&|t| t.genre.trim().to_string()).into());
    window.set_tag_editor_comment(common(&|t| t.comment.trim().to_string()).into());
    window
        .set_tag_editor_year(common(&|t| t.year.map(|y| y.to_string()).unwrap_or_default()).into());
    window.set_tag_editor_track(
        common(&|t| format_number_pair(t.track_number, t.track_total)).into(),
    );
    window.set_tag_editor_disc(common(&|t| format_number_pair(t.disc_number, t.disc_total)).into());
    window.set_tag_editor_compilation(all_tags.iter().all(|t| t.compilation));
    window.set_tag_editor_bpm(common(&|t| t.bpm.map(format_bpm).unwrap_or_default()).into());
    window.set_tag_editor_musical_key(common(&|t| t.musical_key.trim().to_string()).into());
    window.set_tag_editor_isrc(common(&|t| t.isrc.trim().to_string()).into());
    window.set_tag_editor_label(common(&|t| t.label.trim().to_string()).into());
    let with_replaygain = tracks
        .iter()
        .filter(|t| {
            read_replay_gain(&t.audio_path)
                .map(|values| values.track_gain_db.is_some() || values.album_gain_db.is_some())
                .unwrap_or(false)
        })
        .count();
    window.set_tag_editor_replaygain_info(
        if with_replaygain > 0 {
            format!(
                "ReplayGain tags on {with_replaygain} of {} files",
                tracks.len()
            )
        } else {
            String::new()
        }
        .into(),
    );
    window.set_tag_editor_musicbrainz_track_id(
        common(&|t| t.musicbrainz_track_id.trim().to_string()).into(),
    );
    window.set_tag_editor_musicbrainz_release_id(
        common(&|t| t.musicbrainz_release_id.trim().to_string()).into(),
    );
    window.set_tag_editor_musicbrainz_artist_id(
        common(&|t| t.musicbrainz_artist_id.trim().to_string()).into(),
    );
    window.set_tag_editor_musicbrainz_album_artist_id(
        common(&|t| t.musicbrainz_album_artist_id.trim().to_string()).into(),
    );
    window.set_tag_editor_acoustid_id(common(&|t| t.acoustid_id.trim().to_string()).into());
    let with_embedded = tracks
        .iter()
        .filter(|t| embedded_lyrics_info(&t.audio_path).is_some())
        .count();
    window.set_tag_editor_embedded_lyrics_info(
        if with_embedded > 0 {
            format!(
                "Embedded lyrics on {with_embedded} of {} files",
                tracks.len()
            )
        } else {
            String::new()
        }
        .into(),
    );
    window.set_tag_editor_embedded_lyrics_preview("".into());

    let with_cover = all_tags.iter().filter(|t| t.cover.is_some()).count();
    let first_cover = track_cover_now(&tracks[0], art_loader);
    window.set_tag_editor_has_cover(first_cover.is_some() || with_cover > 0);
    if let Some(image) = first_cover {
        window.set_tag_editor_cover(image);
    }
    let cover_info = if with_cover == all_tags.len() {
        all_tags[0]
            .cover
            .as_ref()
            .map(|cover| cover.display_text())
            .unwrap_or_else(|| "Cover art on all files".to_string())
    } else if with_cover > 0 {
        format!("Cover art on {with_cover} of {} files", all_tags.len())
    } else {
        "No cover art".to_string()
    };
    window.set_tag_editor_cover_info(cover_info.into());

    let total_bytes: u64 = tracks
        .iter()
        .filter_map(|t| std::fs::metadata(&t.audio_path).ok())
        .map(|m| m.len())
        .sum();
    window.set_tag_editor_file_name(format!("{} tracks selected", tracks.len()).into());
    window.set_tag_editor_file_path(tracks[0].audio_path.clone().into());
    window.set_tag_editor_file_info(
        format!("{} files · {}", tracks.len(), format_size(total_bytes)).into(),
    );
    window.set_tag_editor_is_dirty(false);
    set_status(
        window,
        "Batch edit: blank fields keep each file's values; edited blanks clear.",
        false,
    );
    window.set_tag_editor_open(true);
}

fn track_at_path(state: &AppState, path: &str) -> Option<Track> {
    state
        .all_tracks
        .iter()
        .find(|track| same_audio_path(&track.audio_path, path))
        .cloned()
}

/// Replace/insert the persisted tracks in AppState after a save.
fn store_updated_tracks(state: &Arc<Mutex<AppState>>, updated: &[Track]) {
    if let Ok(mut guard) = state.lock() {
        for track in updated {
            if let Some(stored) = guard
                .all_tracks
                .iter_mut()
                .find(|t| t.audio_path == track.audio_path)
            {
                *stored = track.clone();
            } else {
                guard.all_tracks.push(track.clone());
            }
        }
    }
}

fn save_single(
    w: &MainWindow,
    state: &Arc<Mutex<AppState>>,
    loader: &Arc<ArtLoader>,
    session: &Arc<Mutex<TagEditorSession>>,
    target: &Track,
    cover_action: &CoverAction,
) {
    let tags = match tags_from_window(w) {
        Ok(tags) => tags,
        Err(error) => {
            set_status(w, error, true);
            return;
        }
    };
    snapshot_targets(std::slice::from_ref(target), "tag-save");
    if let Err(error) = write_tags(&target.audio_path, &tags, cover_action) {
        set_status(w, format!("Save error: {error}"), true);
        return;
    }
    let updated = match persist_saved_tags(target, &tags) {
        Ok(updated) => updated,
        Err(error) => {
            set_status(
                w,
                format!("Tags saved to the file, but the library update failed: {error}"),
                true,
            );
            return;
        }
    };

    store_updated_tracks(state, std::slice::from_ref(&updated));
    if let Ok(mut s) = session.lock() {
        s.targets = vec![updated.clone()];
        s.cover_action = CoverAction::Keep;
        s.edited_fields.clear();
        if !s.batch_context.is_empty() {
            s.batch_saved.insert(updated.audio_path.clone());
        }
    }
    if cover_action != &CoverAction::Keep {
        invalidate_track_cover(&updated.audio_path);
    }
    lyrics_core::clear_folder_art_cache();
    load_library_into_ui(w, state, loader);
    if w.get_playing_path().as_str() == updated.audio_path.as_str() {
        w.set_track_title(updated.title.clone().into());
        w.set_track_subtitle(format!("{} — {}", updated.artist, updated.album).into());
        w.set_track_album(updated.album.clone().into());
    }
    if let Ok(saved) = read_tags(&updated.audio_path) {
        w.set_tag_editor_cover_info(
            saved
                .cover
                .as_ref()
                .map(|cover| cover.display_text())
                .unwrap_or_else(|| "No cover art".to_string())
                .into(),
        );
        let image = track_cover_now(&updated, loader);
        w.set_tag_editor_has_cover(image.is_some() || saved.cover.is_some());
        if let Some(image) = image {
            w.set_tag_editor_cover(image);
        }
        w.set_tag_editor_file_info(file_info_text(&updated).into());
        w.set_tag_editor_embedded_lyrics_info(embedded_info_text(&updated.audio_path).into());
        w.set_tag_editor_embedded_lyrics_preview(
            embedded_lyrics_preview(&updated.audio_path)
                .unwrap_or_default()
                .into(),
        );
    }
    w.set_tag_editor_is_dirty(false);
    let filter = w.get_tag_editor_batch_filter().to_string();
    refresh_batch_rows(w, session, &filter);
    set_status(w, "Saved successfully! ✓", false);
}

fn save_batch(
    w: &MainWindow,
    state: &Arc<Mutex<AppState>>,
    loader: &Arc<ArtLoader>,
    session: &Arc<Mutex<TagEditorSession>>,
    targets: &[Track],
    cover_action: &CoverAction,
    edited: &HashSet<String>,
) {
    let patch = match patch_from_window(w, edited) {
        Ok(patch) => patch,
        Err(error) => {
            set_status(w, error, true);
            return;
        }
    };
    if patch.is_empty() && *cover_action == CoverAction::Keep {
        set_status(
            w,
            "Nothing to save yet — edit a field first (blank fields keep each file's value).",
            false,
        );
        return;
    }

    snapshot_targets(targets, "batch-save");
    let mut updated_tracks: Vec<Track> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    for target in targets {
        let write_result = (|| -> Result<Track, String> {
            let resulting = write_tags_patch(&target.audio_path, &patch, cover_action)
                .map_err(|e| e.to_string())?;
            persist_saved_tags(target, &resulting)
        })();
        match write_result {
            Ok(updated) => updated_tracks.push(updated),
            Err(error) => {
                failures.push(format!("{}: {error}", file_name_of(&target.audio_path)));
            }
        }
    }

    if !updated_tracks.is_empty() {
        store_updated_tracks(state, &updated_tracks);
        if let Ok(mut s) = session.lock() {
            // Keep the full target list (saved ones refreshed) so a retry
            // after a partial failure still covers every file.
            let by_path: std::collections::HashMap<String, Track> = updated_tracks
                .iter()
                .map(|t| (t.audio_path.clone(), t.clone()))
                .collect();
            s.targets = targets
                .iter()
                .map(|t| {
                    by_path
                        .get(&t.audio_path)
                        .cloned()
                        .unwrap_or_else(|| t.clone())
                })
                .collect();
            s.cover_action = CoverAction::Keep;
            if failures.is_empty() {
                s.edited_fields.clear();
            }
            for track in &updated_tracks {
                s.batch_saved.insert(track.audio_path.clone());
            }
        }
        refresh_batch_rows(w, session, w.get_tag_editor_batch_filter().as_ref());
        if *cover_action != CoverAction::Keep {
            for track in &updated_tracks {
                invalidate_track_cover(&track.audio_path);
            }
        }
        lyrics_core::clear_folder_art_cache();
        load_library_into_ui(w, state, loader);
        if let Some(playing) = updated_tracks
            .iter()
            .find(|t| w.get_playing_path().as_str() == t.audio_path.as_str())
        {
            w.set_track_title(playing.title.clone().into());
            w.set_track_subtitle(format!("{} — {}", playing.artist, playing.album).into());
            w.set_track_album(playing.album.clone().into());
        }
        if *cover_action != CoverAction::Keep {
            if let Ok(saved) = read_tags(&updated_tracks[0].audio_path) {
                w.set_tag_editor_cover_info(
                    saved
                        .cover
                        .as_ref()
                        .map(|cover| cover.display_text())
                        .unwrap_or_else(|| "No cover art".to_string())
                        .into(),
                );
                let image = track_cover_now(&updated_tracks[0], loader);
                w.set_tag_editor_has_cover(image.is_some() || saved.cover.is_some());
                if let Some(image) = image {
                    w.set_tag_editor_cover(image);
                }
            }
        }
    }

    let total = targets.len();
    let saved = updated_tracks.len();
    if failures.is_empty() {
        w.set_tag_editor_is_dirty(false);
        set_status(
            w,
            format!(
                "Saved {saved} track{}! ✓",
                if saved == 1 { "" } else { "s" }
            ),
            false,
        );
    } else {
        let shown = failures
            .iter()
            .take(2)
            .cloned()
            .collect::<Vec<_>>()
            .join("; ");
        set_status(
            w,
            format!(
                "Saved {saved} of {total} tracks. Failed: {shown}{}",
                if failures.len() > 2 { "…" } else { "" }
            ),
            true,
        );
    }
}

/// Open the editor for one track, or batch-edit a whole set (album/artist
/// entry points). A single track opens the single-file editor.
fn open_tracks(
    window: &MainWindow,
    tracks: Vec<Track>,
    loader: &Arc<ArtLoader>,
    session: &Arc<Mutex<TagEditorSession>>,
) {
    if tracks.len() == 1 {
        open_tag_editor_for_track(window, tracks.into_iter().next().unwrap(), loader, session);
    } else {
        open_tag_editor_batch(window, tracks, loader, session);
    }
}

/// Fetch missing front covers from MusicBrainz, one album at a time
/// (respecting MusicBrainz's ~1 request/second rule), and embed each found
/// cover into every track of its album. Runs on a worker thread; the
/// library reloads when it finishes.
fn spawn_fetch_covers(
    window: &MainWindow,
    state: &Arc<Mutex<AppState>>,
    loader: &Arc<ArtLoader>,
    only_album: Option<String>,
) {
    // Group the library by album (artist from the first track, as the
    // album grid groups it).
    let mut groups: Vec<(String, String, Vec<Track>)> = Vec::new();
    if let Ok(guard) = state.lock() {
        let mut by_album: std::collections::BTreeMap<String, (String, Vec<Track>)> =
            Default::default();
        for track in &guard.all_tracks {
            if let Some(wanted) = &only_album {
                if !track.album.eq_ignore_ascii_case(wanted) {
                    continue;
                }
            }
            let entry = by_album
                .entry(track.album.clone())
                .or_insert_with(|| (track.artist.clone(), Vec::new()));
            entry.1.push(track.clone());
        }
        groups = by_album
            .into_iter()
            .map(|(album, (artist, tracks))| (album, artist, tracks))
            .collect();
    }
    if groups.is_empty() {
        window.set_lyrics_action_is_busy(false);
        window.set_lyrics_action_is_error(false);
        window.set_lyrics_action_sticky(false);
        window.set_lyrics_action_status("No albums to fetch covers for.".into());
        return;
    }
    window.set_lyrics_action_is_busy(true);
    window.set_lyrics_action_is_error(false);
    window.set_lyrics_action_sticky(true);
    window.set_lyrics_action_status(
        format!(
            "Fetching missing covers for {} album(s) from MusicBrainz…",
            groups.len()
        )
        .into(),
    );

    let weak = window.as_weak();
    let state = Arc::clone(state);
    let loader = Arc::clone(loader);
    std::thread::spawn(move || {
        let mut albums_filled = 0usize;
        let mut files_written = 0usize;
        let mut not_found = 0usize;
        let total = groups.len();
        for (index, (album, artist, tracks)) in groups.iter().enumerate() {
            if index > 0 {
                std::thread::sleep(Duration::from_millis(1100));
            }
            // An album only needs a fetch when no track carries a cover.
            let needs_cover = tracks.iter().all(|track| {
                read_tags(&track.audio_path)
                    .map(|tags| tags.cover.is_none())
                    .unwrap_or(true)
            });
            if !needs_cover {
                continue;
            }
            match fetch_cover_art(artist, album) {
                Ok(Some(data)) => {
                    let mut wrote = false;
                    for track in tracks {
                        if write_tags_patch(
                            &track.audio_path,
                            &TagPatch::default(),
                            &CoverAction::Replace { data: data.clone() },
                        )
                        .is_ok()
                        {
                            files_written += 1;
                            wrote = true;
                        }
                    }
                    if wrote {
                        albums_filled += 1;
                    }
                }
                Ok(None) => not_found += 1,
                Err(_) => not_found += 1,
            }
        }
        let _ = slint::invoke_from_event_loop(move || {
            let Some(w) = weak.upgrade() else { return };
            lyrics_core::clear_folder_art_cache();
            load_library_into_ui(&w, &state, &loader);
            w.set_lyrics_action_is_busy(false);
            w.set_lyrics_action_is_error(false);
            w.set_lyrics_action_status(
                format!(
                    "Cover fetch done: {albums_filled}/{total} album(s) filled ({files_written} file(s)), {not_found} not found on MusicBrainz."
                )
                .into(),
            );
        });
    });
}

fn show_generic_preview(
    w: &MainWindow,
    title: &str,
    subtitle: &str,
    lines: Vec<String>,
    confirm_label: &str,
    kind: &str,
) {
    w.set_preview_title(title.into());
    w.set_preview_subtitle(subtitle.into());
    w.set_preview_lines(slint::ModelRc::new(slint::VecModel::from(
        lines
            .into_iter()
            .map(slint::SharedString::from)
            .collect::<Vec<_>>(),
    )));
    w.set_preview_confirm_label(confirm_label.into());
    w.set_preview_kind(kind.into());
    w.set_preview_open(true);
}

/// Measure loudness for `paths` and compute the ReplayGain values to
/// write (track + album gain relative to −14 LUFS, sample peaks).
/// Returns `(path, loudness_lufs, values)` rows plus per-file failures.
fn measure_replaygain_values(
    paths: &[String],
) -> (Vec<(String, f64, ReplayGainValues)>, Vec<String>) {
    let mut measurements: std::collections::HashMap<String, lyrics_core::LoudnessMeasurement> =
        Default::default();
    let mut failures: Vec<String> = Vec::new();
    for path in paths {
        match measure_loudness_detailed(Path::new(path)) {
            Ok(measurement) => {
                measurements.insert(path.clone(), measurement);
            }
            Err(error) => failures.push(format!("{}: {error}", file_name_of(path))),
        }
    }
    let mut groups: std::collections::HashMap<String, Vec<String>> = Default::default();
    for path in paths {
        if !measurements.contains_key(path.as_str()) {
            continue;
        }
        let tags = read_tags(path).unwrap_or_default();
        let artist = if tags.album_artist.trim().is_empty() {
            tags.artist.trim()
        } else {
            tags.album_artist.trim()
        };
        let key = format!(
            "{}\n{}\n{}",
            artist.to_ascii_lowercase(),
            tags.album.trim().to_ascii_lowercase(),
            tags.musicbrainz_release_id.trim()
        );
        groups.entry(key).or_default().push(path.clone());
    }
    let mut album_values: std::collections::HashMap<String, (f64, f64)> = Default::default();
    for members in groups.values() {
        let member_paths: Vec<PathBuf> = members.iter().map(PathBuf::from).collect();
        if let Ok(album) = measure_album_loudness(&member_paths) {
            let gain = -14.0 - album.integrated_lufs;
            for member in members {
                album_values.insert(member.clone(), (gain, album.peak_linear));
            }
        }
    }
    let mut rows: Vec<(String, f64, ReplayGainValues)> = Vec::new();
    for path in paths {
        let Some(measurement) = measurements.get(path.as_str()) else {
            continue;
        };
        let (album_gain, album_peak) = album_values
            .get(path.as_str())
            .copied()
            .unwrap_or((-14.0 - measurement.integrated_lufs, measurement.peak_linear));
        rows.push((
            path.clone(),
            measurement.integrated_lufs,
            ReplayGainValues {
                track_gain_db: Some(-14.0 - measurement.integrated_lufs),
                track_peak: Some(measurement.peak_linear),
                album_gain_db: Some(album_gain),
                album_peak: Some(album_peak),
            },
        ));
    }
    (rows, failures)
}

/// Common folder prefix of the library tracks — the root the organizer
/// moves files around under.
pub(crate) fn organize_root_for(tracks: &[Track]) -> PathBuf {
    let Some(first) = tracks.first() else {
        return PathBuf::from(".");
    };
    let components_of = |path: &str| -> Vec<String> {
        Path::new(path)
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect()
    };
    let mut prefix = components_of(&first.audio_path);
    for track in &tracks[1..] {
        let components = components_of(&track.audio_path);
        let mut keep = 0;
        while keep < prefix.len()
            && keep < components.len()
            && prefix[keep].eq_ignore_ascii_case(&components[keep])
        {
            keep += 1;
        }
        prefix.truncate(keep);
        if prefix.is_empty() {
            break;
        }
    }
    if prefix.is_empty() {
        return Path::new(&first.audio_path)
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
    }
    // The file name itself is a component; drop it so the root is a folder.
    if prefix.len() > components_of(&first.audio_path).len().saturating_sub(1) {
        prefix.pop();
    }
    let joined = prefix.join(std::path::MAIN_SEPARATOR.to_string().as_str());
    let mut root = PathBuf::from(joined);
    if root.as_os_str().is_empty() {
        root = PathBuf::from(std::path::MAIN_SEPARATOR.to_string());
    }
    root
}

/// Measure loudness for `paths` in the background, then show the
/// Write-ReplayGain preview (confirm writes the measured values).
fn spawn_replaygain_preview(
    window: &MainWindow,
    session: &Arc<Mutex<TagEditorSession>>,
    paths: Vec<String>,
) {
    if paths.is_empty() {
        return;
    }
    set_status(window, "Measuring loudness for ReplayGain…", false);
    let weak = window.as_weak();
    let session = Arc::clone(session);
    std::thread::spawn(move || {
        let (rows, failures) = measure_replaygain_values(&paths);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(w) = weak.upgrade() else { return };
            if rows.is_empty() {
                let message = failures
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "No files could be measured.".to_string());
                set_status(&w, message, true);
                return;
            }
            let mut lines: Vec<String> = rows
                .iter()
                .map(|(path, lufs, values)| {
                    format!(
                        "{}: {:.1} LUFS → track {:+.2} dB (peak {:.3}), album {:+.2} dB",
                        file_name_of(path),
                        lufs,
                        values.track_gain_db.unwrap_or(0.0),
                        values.track_peak.unwrap_or(0.0),
                        values.album_gain_db.unwrap_or(0.0)
                    )
                })
                .collect();
            lines.extend(failures);
            if let Ok(mut guard) = session.lock() {
                guard.pending_replaygain = rows;
            }
            set_status(&w, SharedString::new(), false);
            show_generic_preview(
                &w,
                "Write ReplayGain tags",
                "Measured loudness (relative to −14 LUFS) will be written into the audio tags. A tag snapshot is taken first.",
                lines,
                "Write tags",
                "replaygain-write",
            );
        });
    });
}

/// Display label for one picker row: title (file stem when untitled),
/// plus artist when the track has one.
fn batch_track_label(track: &Track) -> String {
    let title = if track.title.trim().is_empty() {
        std::path::Path::new(&track.audio_path)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    } else {
        track.title.clone()
    };
    if track.artist.trim().is_empty() {
        title
    } else {
        format!("{title} — {}", track.artist)
    }
}

/// Rebuild the picker rows from the session's saved-set, current index
/// (single-song walk), dirty flag, and the typed filter. Rows keep their
/// original album index so clicking one — even filtered — opens the right
/// song. Called on opens, every filter keystroke, saves, and navigation.
fn refresh_batch_rows(window: &MainWindow, session: &Arc<Mutex<TagEditorSession>>, filter: &str) {
    let query = filter.trim().to_lowercase();
    let rows: Vec<crate::BatchTrackRow> = match session.lock() {
        Ok(s) => {
            let context: &[Track] = if !s.batch_context.is_empty() {
                &s.batch_context
            } else {
                &s.targets
            };
            let dirty = window.get_tag_editor_is_dirty();
            // Current/unsaved markers only mean something while walking
            // a single song; in batch mode the whole list shares one
            // patch, so only the saved marks carry over after a save.
            let walking = !s.batch && !s.batch_context.is_empty();
            context
                .iter()
                .enumerate()
                .filter(|(_, t)| {
                    query.is_empty()
                        || t.title.to_lowercase().contains(&query)
                        || t.artist.to_lowercase().contains(&query)
                })
                .map(|(index, track)| crate::BatchTrackRow {
                    index: index as i32,
                    label: batch_track_label(track).into(),
                    current: walking && index == s.batch_index,
                    dirty: walking && dirty && index == s.batch_index,
                    saved: s.batch_saved.contains(&track.audio_path),
                })
                .collect()
        }
        Err(_) => Vec::new(),
    };
    window.set_tag_editor_batch_track_names(slint::ModelRc::new(slint::VecModel::from(rows)));
}

/// Open one song of an album/batch list in the single-track editor and
/// install the list as the Prev/Next navigation context.
fn open_batch_track_at(
    window: &MainWindow,
    track: Track,
    context: Vec<Track>,
    idx: usize,
    art_loader: &Arc<ArtLoader>,
    session: &Arc<Mutex<TagEditorSession>>,
) {
    let total = context.len() as i32;
    let filter = window.get_tag_editor_batch_filter().to_string();
    open_tag_editor_for_track(window, track, art_loader, session);
    if let Ok(mut s) = session.lock() {
        s.batch_context = context;
        s.batch_index = idx;
    }
    window.set_tag_editor_in_batch_context(true);
    window.set_tag_editor_batch_index(idx as i32);
    window.set_tag_editor_batch_total(total);
    window.set_tag_editor_batch_picker_open(false);
    // The single-track open above reset the filter property to ""; the
    // walk's typed filter must survive the round-trip to the picker.
    window.set_tag_editor_batch_filter(filter.clone().into());
    refresh_batch_rows(window, session, &filter);
}

/// Prev/Next inside an album opened from the batch list. Refuses while
/// the current song has unsaved edits (Save writes this song first).
fn batch_navigate(
    window: &MainWindow,
    art_loader: &Arc<ArtLoader>,
    session: &Arc<Mutex<TagEditorSession>>,
    delta: i32,
) {
    if window.get_tag_editor_is_dirty() {
        set_status(
            window,
            "Save this song first (Save below), then Prev/Next moves through the album.",
            true,
        );
        return;
    }
    let (context, current) = match session.lock() {
        Ok(s) => (s.batch_context.clone(), s.batch_index),
        Err(_) => return,
    };
    if context.is_empty() {
        return;
    }
    let next = (current as i32 + delta).clamp(0, context.len() as i32 - 1) as usize;
    if next == current {
        return;
    }
    let Some(track) = context.get(next).cloned() else {
        return;
    };
    open_batch_track_at(window, track, context, next, art_loader, session);
}

pub(crate) fn wire_tag_editor(
    window: &MainWindow,
    state: &Arc<Mutex<AppState>>,
    audio: &Arc<Mutex<RodioAudioEngine>>,
    art_loader: &Arc<ArtLoader>,
) -> Timer {
    let session = Arc::new(Mutex::new(TagEditorSession::default()));

    // Open by row index (track list, context menu, tag button). When the
    // row is part of a multi-selection, the editor batches over the set.
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let loader = Arc::clone(art_loader);
        let session = Arc::clone(&session);
        window.on_edit_tags_for_track(move |row_idx| {
            let Some(w) = weak.upgrade() else { return };
            let (track, batch) = match state.lock() {
                Ok(guard) => {
                    let track = guard
                        .filtered_tracks
                        .get(row_idx as usize)
                        .and_then(|&idx| guard.all_tracks.get(idx))
                        .cloned();
                    let batch = track.as_ref().and_then(|track| {
                        if guard.selected_paths.len() > 1
                            && guard.selected_paths.contains(&track.audio_path)
                        {
                            Some(
                                guard
                                    .all_tracks
                                    .iter()
                                    .filter(|t| guard.selected_paths.contains(&t.audio_path))
                                    .cloned()
                                    .collect::<Vec<Track>>(),
                            )
                        } else {
                            None
                        }
                    });
                    (track, batch)
                }
                Err(_) => (None, None),
            };
            match (track, batch) {
                (_, Some(tracks)) if tracks.len() > 1 => {
                    open_tag_editor_batch(&w, tracks, &loader, &session)
                }
                (Some(track), _) => open_tag_editor_for_track(&w, track, &loader, &session),
                (None, _) => {
                    w.set_lyrics_action_is_busy(false);
                    w.set_lyrics_action_is_error(false);
                    w.set_lyrics_action_status("No track selected.".into());
                }
            }
        });
    }

    // Open for the track that is (or was last) playing.
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let audio = Arc::clone(audio);
        let loader = Arc::clone(art_loader);
        let session = Arc::clone(&session);
        window.on_edit_tags_for_current(move || {
            let Some(w) = weak.upgrade() else { return };
            let current_path = audio
                .lock()
                .ok()
                .and_then(|engine| engine.current_path.clone());
            let track = state.lock().ok().and_then(|guard| {
                current_path
                    .as_ref()
                    .and_then(|path| track_at_path(&guard, path))
                    .or_else(|| {
                        guard
                            .current_filtered_row
                            .and_then(|row| guard.filtered_tracks.get(row))
                            .and_then(|&idx| guard.all_tracks.get(idx))
                            .cloned()
                    })
            });
            match track {
                Some(track) => open_tag_editor_for_track(&w, track, &loader, &session),
                None => {
                    w.set_lyrics_action_is_busy(false);
                    w.set_lyrics_action_is_error(false);
                    w.set_lyrics_action_status("No track selected.".into());
                }
            }
        });
    }

    // Open by path: the `--edit-tags` shell integration and any future
    // caller that knows the file but not its library row.
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let loader = Arc::clone(art_loader);
        let session = Arc::clone(&session);
        window.on_edit_tags_by_path(move |path| {
            let Some(w) = weak.upgrade() else { return };
            let path_str = path.as_str();
            let track = state
                .lock()
                .ok()
                .and_then(|guard| track_at_path(&guard, path_str))
                .unwrap_or_else(|| synthetic_track(path_str));
            open_tag_editor_for_track(&w, track, &loader, &session);
        });
    }

    // Close: unsaved field edits are dropped, exactly like backing out of
    // the lyrics editor.
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_tag_editor_close(move || {
            if let Some(w) = weak.upgrade() {
                w.set_tag_editor_open(false);
                if let Ok(mut s) = session.lock() {
                    s.targets.clear();
                    s.batch = false;
                    s.cover_action = CoverAction::Keep;
                    s.edited_fields.clear();
                }
            }
        });
    }

    // Record which fields the user touched (batch keep-fields semantics).
    {
        let session = Arc::clone(&session);
        window.on_tag_editor_field_edited(move |name| {
            if let Ok(mut s) = session.lock() {
                s.edited_fields.insert(name.to_string());
            }
        });
    }

    // Prefill the fields from the file name (single-file mode).
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_tag_editor_from_filename(move || {
            let Some(w) = weak.upgrade() else { return };
            let target = session.lock().ok().and_then(|s| {
                if s.batch {
                    None
                } else {
                    s.targets.first().cloned()
                }
            });
            let Some(target) = target else {
                set_status(&w, "Open one track to use From filename.", true);
                return;
            };
            let Some(parsed) = parse_filename(&target.audio_path) else {
                set_status(&w, "Could not parse a title from the file name.", true);
                return;
            };
            let mut filled: Vec<&str> = Vec::new();
            w.set_tag_editor_title(parsed.title.clone().into());
            filled.push("title");
            if let Some(artist) = &parsed.artist {
                w.set_tag_editor_artist(artist.clone().into());
                filled.push("artist");
            }
            if let Some(album) = &parsed.album {
                w.set_tag_editor_album(album.clone().into());
                filled.push("album");
            }
            if let Some(number) = parsed.track_number {
                w.set_tag_editor_track(number.to_string().into());
                filled.push("track");
            }
            if let Ok(mut s) = session.lock() {
                for field in &filled {
                    s.edited_fields.insert(field.to_string());
                }
            }
            w.set_tag_editor_is_dirty(true);
            set_status(&w, "Filled from the file name — review, then Save.", false);
        });
    }

    // Rename the file (and its .lrc companion) from the template, using
    // the field values currently on screen (saved or not).
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let loader = Arc::clone(art_loader);
        let session = Arc::clone(&session);
        window.on_tag_editor_rename_file(move || {
            let Some(w) = weak.upgrade() else { return };
            let target = session.lock().ok().and_then(|s| {
                if s.batch {
                    None
                } else {
                    s.targets.first().cloned()
                }
            });
            let Some(target) = target else {
                set_status(&w, "Open one track to rename its file.", true);
                return;
            };
            let tags = match tags_from_window(&w) {
                Ok(tags) => tags,
                Err(error) => {
                    set_status(&w, error, true);
                    return;
                }
            };
            let stem = match render_filename_template(
                w.get_tag_editor_rename_template().as_str(),
                &tags,
            ) {
                Ok(stem) => stem,
                Err(error) => {
                    set_status(&w, error, true);
                    return;
                }
            };
            let old_path = PathBuf::from(&target.audio_path);
            let new_path = match rename_audio_file(&old_path, &stem) {
                Ok(path) => path,
                Err(error) => {
                    set_status(&w, error, true);
                    return;
                }
            };
            if new_path == old_path {
                set_status(&w, "The file name already matches the template.", false);
                return;
            }

            let mut updated = target.clone();
            updated.audio_path = new_path.to_string_lossy().into_owned();
            updated.lrc_path = new_path
                .with_extension("lrc")
                .to_string_lossy()
                .into_owned();
            let was_playing = w.get_playing_path().as_str() == target.audio_path.as_str();

            // Move the library rows to the new path first (no-op when the
            // file is not tracked yet), then refresh every view from it.
            if let Ok(db) = open_database() {
                if let Err(error) =
                    db.rename_track_path(&target.audio_path, &updated.audio_path, &updated.lrc_path)
                {
                    set_status(
                        &w,
                        format!("File renamed, but the library update failed: {error}"),
                        true,
                    );
                    return;
                }
            }
            if let Some(root) = rename_undo_root() {
                let _ = save_rename_undo(
                    &root,
                    &[(target.audio_path.clone(), updated.audio_path.clone())],
                );
            }
            store_updated_tracks(&state, std::slice::from_ref(&updated));
            if let Ok(mut s) = session.lock() {
                s.targets = vec![updated.clone()];
            }
            invalidate_track_cover(&updated.audio_path);
            load_library_into_ui(&w, &state, &loader);
            if was_playing {
                w.set_track_title(updated.title.clone().into());
                w.set_track_subtitle(format!("{} — {}", updated.artist, updated.album).into());
                w.set_track_album(updated.album.clone().into());
            }
            w.set_tag_editor_file_name(file_name_of(&updated.audio_path).into());
            w.set_tag_editor_file_path(updated.audio_path.clone().into());
            w.set_tag_editor_file_info(file_info_text(&updated).into());
            set_status(
                &w,
                format!("Renamed to {} ✓", file_name_of(&updated.audio_path)),
                false,
            );
        });
    }

    // Choose a replacement cover image.
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_tag_editor_choose_cover(move || {
            let Some(w) = weak.upgrade() else { return };
            let Some(chosen) = rfd::FileDialog::new()
                .set_title("Choose cover art")
                .add_filter(
                    "Images",
                    &["png", "jpg", "jpeg", "webp", "bmp", "gif", "tif", "tiff"],
                )
                .pick_file()
            else {
                return;
            };
            match read_cover_image(&chosen) {
                Ok(data) => {
                    let info = lyrics_core::cover_info_for_bytes(&data);
                    if let Ok(mut s) = session.lock() {
                        s.cover_action = CoverAction::Replace { data: data.clone() };
                    }
                    if let Some(pixels) = decode_cover_rgb(&data) {
                        w.set_tag_editor_cover(slint::Image::from_rgb8(pixels));
                    }
                    w.set_tag_editor_has_cover(true);
                    w.set_tag_editor_cover_info(
                        info.map(|info| format!("New cover · {}", info.display_text()))
                            .unwrap_or_else(|| "New cover".to_string())
                            .into(),
                    );
                    w.set_tag_editor_is_dirty(true);
                    set_status(&w, SharedString::new(), false);
                }
                Err(error) => set_status(&w, error, true),
            }
        });
    }

    // Save the cover currently on screen out to an image file:
        // the just-chosen replacement when one is pending, else the
        // embedded art, else the folder's cover file.
        {
            let weak = window.as_weak();
            let session = Arc::clone(&session);
            window.on_tag_editor_extract_cover(move || {
                let Some(w) = weak.upgrade() else { return };
                let (target_path, pending) = match session.lock() {
                    Ok(s) => {
                        let pending = match &s.cover_action {
                            CoverAction::Replace { data } => Some(data.clone()),
                            _ => None,
                        };
                        (
                            s.targets.first().map(|t| t.audio_path.clone()),
                            pending,
                        )
                    }
                    Err(_) => (None, None),
                };
                let Some(target_path) = target_path else {
                    set_status(&w, "No file loaded to extract a cover from.", true);
                    return;
                };
                let bytes = pending
                    .or_else(|| lyrics_core::read_cover_bytes(&target_path))
                    .or_else(|| {
                        lyrics_core::folder_cover_art(std::path::Path::new(&target_path))
                    });
                let Some(bytes) = bytes.filter(|b| !b.is_empty()) else {
                    set_status(&w, "This file has no cover art to save.", true);
                    return;
                };
                let extension = match lyrics_core::sniff_image_mime(&bytes) {
                    Some("image/png") => "png",
                    Some("image/webp") => "webp",
                    Some("image/gif") => "gif",
                    Some("image/bmp") => "bmp",
                    _ => "jpg",
                };
                let Some(destination) = rfd::FileDialog::new()
                    .add_filter("Images", &["jpg", "jpeg", "png", "webp"])
                    .set_file_name(format!("cover.{extension}"))
                    .save_file()
                else {
                    return;
                };
                match std::fs::write(&destination, &bytes) {
                    Ok(()) => set_status(
                        &w,
                        format!(
                            "Saved cover to {} ({})",
                            destination.display(),
                            format_size(bytes.len() as u64)
                        ),
                        false,
                    ),
                    Err(error) => set_status(
                        &w,
                        format!("Could not save cover: {error}"),
                        true,
                    ),
                }
            });
        }

    // Mark the embedded cover for removal on save.
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_tag_editor_remove_cover(move || {
            let Some(w) = weak.upgrade() else { return };
            if let Ok(mut s) = session.lock() {
                s.cover_action = CoverAction::Remove;
            }
            w.set_tag_editor_cover(slint::Image::default());
            w.set_tag_editor_has_cover(false);
            w.set_tag_editor_cover_info("Cover will be removed on save".into());
            w.set_tag_editor_is_dirty(true);
        });
    }

    // Fetch front-cover art from MusicBrainz in the background (the screen
    // values win; the loaded track's values fill any blanks).
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_tag_editor_fetch_cover(move || {
            let Some(w) = weak.upgrade() else { return };
            let target = session.lock().ok().and_then(|s| s.targets.first().cloned());
            let mut artist = w.get_tag_editor_artist().to_string();
            let mut album = w.get_tag_editor_album().to_string();
            if artist.trim().is_empty() {
                artist = target
                    .as_ref()
                    .map(|t| t.artist.clone())
                    .unwrap_or_default();
            }
            if album.trim().is_empty() {
                album = target.as_ref().map(|t| t.album.clone()).unwrap_or_default();
            }
            set_status(&w, "Searching MusicBrainz for cover art…", false);
            let event_loop = weak.clone();
            let session = Arc::clone(&session);
            std::thread::spawn(move || {
                let result = fetch_cover_art(&artist, &album);
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(w) = event_loop.upgrade() else {
                        return;
                    };
                    match result {
                        Ok(Some(data)) => {
                            let info = lyrics_core::cover_info_for_bytes(&data);
                            if let Ok(mut s) = session.lock() {
                                s.cover_action = CoverAction::Replace { data: data.clone() };
                            }
                            if let Some(pixels) = decode_cover_rgb(&data) {
                                w.set_tag_editor_cover(slint::Image::from_rgb8(pixels));
                            }
                            w.set_tag_editor_has_cover(true);
                            w.set_tag_editor_cover_info(
                                info.map(|info| format!("New cover · {}", info.display_text()))
                                    .unwrap_or_else(|| "New cover".to_string())
                                    .into(),
                            );
                            w.set_tag_editor_is_dirty(true);
                            set_status(&w, SharedString::new(), false);
                        }
                        Ok(None) => set_status(
                            &w,
                            format!("No cover art found for '{artist} — {album}' on MusicBrainz."),
                            true,
                        ),
                        Err(error) => set_status(&w, error, true),
                    }
                });
            });
        });
    }

    // Save: validate numerics first so a typo like "7th" never writes a
    // half-parsed tag set. Single mode writes every field; batch mode
    // writes only the edited ones (see patch_from_window).
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let loader = Arc::clone(art_loader);
        let session = Arc::clone(&session);
        window.on_tag_editor_save(move || {
            let Some(w) = weak.upgrade() else { return };
            let (targets, batch, cover_action, edited) = match session.lock() {
                Ok(guard) => (
                    guard.targets.clone(),
                    guard.batch,
                    guard.cover_action.clone(),
                    guard.edited_fields.clone(),
                ),
                Err(_) => return,
            };
            if targets.is_empty() {
                set_status(&w, "No file loaded to save.", true);
                return;
            }
            if batch {
                save_batch(
                    &w,
                    &state,
                    &loader,
                    &session,
                    &targets,
                    &cover_action,
                    &edited,
                );
            } else {
                save_single(&w, &state, &loader, &session, &targets[0], &cover_action);
            }
        });
    }

    // Embedded-lyrics bridge: extract the tag-embedded lyrics to the .lrc
    // sidecar, or embed the sidecar into the tags (single file).
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_tag_editor_extract_lyrics(move || {
            let Some(w) = weak.upgrade() else { return };
            let target = session.lock().ok().and_then(|s| {
                if s.batch {
                    None
                } else {
                    s.targets.first().cloned()
                }
            });
            let Some(target) = target else {
                set_status(&w, "Open one track to extract its embedded lyrics.", true);
                return;
            };
            match extract_embedded_lyrics_to_sidecar(Path::new(&target.audio_path)) {
                Ok(sidecar) => set_status(
                    &w,
                    format!(
                        "Extracted embedded lyrics to {} ✓",
                        sidecar
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_else(|| sidecar.to_string_lossy().into_owned())
                    ),
                    false,
                ),
                Err(error) => set_status(&w, error, true),
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let loader = Arc::clone(art_loader);
        let session = Arc::clone(&session);
        window.on_tag_editor_embed_lyrics(move || {
            let Some(w) = weak.upgrade() else { return };
            let target = session.lock().ok().and_then(|s| {
                if s.batch {
                    None
                } else {
                    s.targets.first().cloned()
                }
            });
            let Some(target) = target else {
                set_status(&w, "Open one track to embed its sidecar lyrics.", true);
                return;
            };
            match embed_sidecar_lyrics(Path::new(&target.audio_path)) {
                Ok(()) => {
                    w.set_tag_editor_embedded_lyrics_info(
                        embedded_info_text(&target.audio_path).into(),
                    );
                    load_library_into_ui(&w, &state, &loader);
                    set_status(&w, "Sidecar lyrics embedded into the tags ✓", false);
                }
                Err(error) => set_status(&w, error, true),
            }
        });
    }

    // MusicBrainz tag lookup: search by the fields on screen (loaded
    // track's values fill blanks), fill the editor, let Save persist.
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_tag_editor_lookup_musicbrainz(move || {
            let Some(w) = weak.upgrade() else { return };
            let target = session.lock().ok().and_then(|s| s.targets.first().cloned());
            let mut artist = w.get_tag_editor_artist().to_string();
            let mut title = w.get_tag_editor_title().to_string();
            let mut album = w.get_tag_editor_album().to_string();
            if artist.trim().is_empty() {
                artist = target
                    .as_ref()
                    .map(|t| t.artist.clone())
                    .unwrap_or_default();
            }
            if title.trim().is_empty() {
                title = target.as_ref().map(|t| t.title.clone()).unwrap_or_default();
            }
            if album.trim().is_empty() {
                album = target.as_ref().map(|t| t.album.clone()).unwrap_or_default();
            }
            set_status(&w, "Searching MusicBrainz recordings…", false);
            let event_loop = weak.clone();
            let session = Arc::clone(&session);
            std::thread::spawn(move || {
                let result = lookup_musicbrainz_match(&artist, &title, &album);
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(w) = event_loop.upgrade() else {
                        return;
                    };
                    match result {
                        Ok(Some(found)) => {
                            let mut filled: Vec<&str> = Vec::new();
                            if !found.title.is_empty() {
                                w.set_tag_editor_title(found.title.clone().into());
                                filled.push("title");
                            }
                            if !found.artist.is_empty() {
                                w.set_tag_editor_artist(found.artist.clone().into());
                                filled.push("artist");
                            }
                            if !found.album.is_empty() {
                                w.set_tag_editor_album(found.album.clone().into());
                                filled.push("album");
                            }
                            if !found.album_artist.is_empty() {
                                w.set_tag_editor_album_artist(found.album_artist.clone().into());
                                filled.push("album-artist");
                            }
                            if let Some(year) = found.year {
                                w.set_tag_editor_year(year.to_string().into());
                                filled.push("year");
                            }
                            if found.track_number.is_some() || found.track_total.is_some() {
                                w.set_tag_editor_track(
                                    format_number_pair(found.track_number, found.track_total)
                                        .into(),
                                );
                                filled.push("track");
                            }
                            let track_id = if !found.recording_id.is_empty() {
                                found.recording_id.clone()
                            } else {
                                found.track_id.clone()
                            };
                            if !track_id.is_empty() {
                                w.set_tag_editor_musicbrainz_track_id(track_id.into());
                                filled.push("musicbrainz-track-id");
                            }
                            if !found.release_id.is_empty() {
                                w.set_tag_editor_musicbrainz_release_id(
                                    found.release_id.clone().into(),
                                );
                                filled.push("musicbrainz-release-id");
                            }
                            if !found.artist_id.is_empty() {
                                w.set_tag_editor_musicbrainz_artist_id(
                                    found.artist_id.clone().into(),
                                );
                                filled.push("musicbrainz-artist-id");
                            }
                            if !found.album_artist_id.is_empty() {
                                w.set_tag_editor_musicbrainz_album_artist_id(
                                    found.album_artist_id.clone().into(),
                                );
                                filled.push("musicbrainz-album-artist-id");
                            }
                            if let Ok(mut s) = session.lock() {
                                for field in &filled {
                                    s.edited_fields.insert(field.to_string());
                                }
                            }
                            w.set_tag_editor_is_dirty(true);
                            set_status(
                                &w,
                                "MusicBrainz match filled in — review, then Save.",
                                false,
                            );
                        }
                        Ok(None) => set_status(
                            &w,
                            format!("No MusicBrainz recording matched '{artist} — {title}'."),
                            true,
                        ),
                        Err(error) => set_status(&w, error, true),
                    }
                });
            });
        });
    }

    // AcoustID fingerprint identification ("Shazam button"): fpcalc +
    // AcoustID lookup, filled into the editor like the MB lookup.
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_tag_editor_identify_acoustid(move || {
            let Some(w) = weak.upgrade() else { return };
            let target = session.lock().ok().and_then(|s| s.targets.first().cloned());
            let Some(target) = target else {
                set_status(&w, "Open a track first, then identify it by fingerprint.", true);
                return;
            };
            let api_key = lyrics_core::load_settings()
                .map(|settings| settings.acoustid_api_key)
                .unwrap_or_default();
            set_status(&w, "Fingerprinting audio and querying AcoustID…", false);
            let event_loop = weak.clone();
            let session = Arc::clone(&session);
            std::thread::spawn(move || {
                let result = lookup_acoustid(Path::new(&target.audio_path), &api_key);
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(w) = event_loop.upgrade() else { return };
                    match result {
                        Ok(Some(found)) => {
                            let mut filled: Vec<&str> = Vec::new();
                            if !found.title.is_empty() {
                                w.set_tag_editor_title(found.title.clone().into());
                                filled.push("title");
                            }
                            if !found.artist.is_empty() {
                                w.set_tag_editor_artist(found.artist.clone().into());
                                filled.push("artist");
                            }
                            if !found.album.is_empty() {
                                w.set_tag_editor_album(found.album.clone().into());
                                filled.push("album");
                            }
                            if let Some(year) = found.year {
                                w.set_tag_editor_year(year.to_string().into());
                                filled.push("year");
                            }
                            if found.track_number.is_some() || found.track_total.is_some() {
                                w.set_tag_editor_track(
                                    format_number_pair(found.track_number, found.track_total).into(),
                                );
                                filled.push("track");
                            }
                            let track_id = if !found.recording_id.is_empty() {
                                found.recording_id.clone()
                            } else {
                                found.track_id.clone()
                            };
                            if !track_id.is_empty() {
                                w.set_tag_editor_musicbrainz_track_id(track_id.into());
                                filled.push("musicbrainz-track-id");
                            }
                            if !found.release_id.is_empty() {
                                w.set_tag_editor_musicbrainz_release_id(found.release_id.clone().into());
                                filled.push("musicbrainz-release-id");
                            }
                            if !found.artist_id.is_empty() {
                                w.set_tag_editor_musicbrainz_artist_id(found.artist_id.clone().into());
                                filled.push("musicbrainz-artist-id");
                            }
                            if !found.acoustid_id.is_empty() {
                                w.set_tag_editor_acoustid_id(found.acoustid_id.clone().into());
                                filled.push("acoustid-id");
                            }
                            if let Ok(mut s) = session.lock() {
                                for field in &filled {
                                    s.edited_fields.insert(field.to_string());
                                }
                            }
                            w.set_tag_editor_is_dirty(true);
                            set_status(
                                &w,
                                format!(
                                    "AcoustID identified '{} — {}' ({}% match) — review, then Save.",
                                    found.artist,
                                    found.title,
                                    (found.score * 100.0).round() as i32
                                ),
                                false,
                            );
                        }
                        Ok(None) => set_status(
                            &w,
                            "AcoustID did not confidently identify this recording.",
                            true,
                        ),
                        Err(error) => set_status(&w, error, true),
                    }
                });
            });
        });
    }

    // Batch Filename → Tags: apply each file's parsed filename tags to
    // that file right away (Mp3tag converter semantics).
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let loader = Arc::clone(art_loader);
        let session = Arc::clone(&session);
        window.on_tag_editor_batch_filename_to_tags(move || {
            let Some(w) = weak.upgrade() else { return };
            let targets = session.lock().ok().map(|s| {
                if s.batch {
                    s.targets.clone()
                } else {
                    Vec::new()
                }
            });
            let Some(targets) = targets.filter(|targets| !targets.is_empty()) else {
                set_status(
                    &w,
                    "Select multiple tracks to convert every file name to tags.",
                    true,
                );
                return;
            };
            snapshot_targets(&targets, "filename-to-tags");
            let mut updated_tracks: Vec<Track> = Vec::new();
            let mut failures: Vec<String> = Vec::new();
            for target in &targets {
                let patch = filename_tag_patch(Path::new(&target.audio_path));
                let result = (|| -> Result<Track, String> {
                    if patch.is_empty() {
                        return Err("file name has no recognizable title".to_string());
                    }
                    let resulting =
                        write_tags_patch(&target.audio_path, &patch, &CoverAction::Keep)
                            .map_err(|e| e.to_string())?;
                    persist_saved_tags(target, &resulting)
                })();
                match result {
                    Ok(updated) => updated_tracks.push(updated),
                    Err(error) => {
                        failures.push(format!("{}: {error}", file_name_of(&target.audio_path)))
                    }
                }
            }
            if !updated_tracks.is_empty() {
                store_updated_tracks(&state, &updated_tracks);
                lyrics_core::clear_folder_art_cache();
                load_library_into_ui(&w, &state, &loader);
            }
            if failures.is_empty() {
                set_status(
                    &w,
                    format!(
                        "Filled tags from file names on {} track(s)! ✓",
                        updated_tracks.len()
                    ),
                    false,
                );
            } else {
                set_status(
                    &w,
                    format!(
                        "Filled {} of {} track(s). Failed: {}",
                        updated_tracks.len(),
                        targets.len(),
                        failures
                            .iter()
                            .take(2)
                            .cloned()
                            .collect::<Vec<_>>()
                            .join("; ")
                    ),
                    true,
                );
            }
        });
    }

    // Batch Tags → Filename: build the rename plan (each file's own tags
    // plus any unsaved batch edits) and show it in the preview dialog.
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_tag_editor_batch_rename_preview(move || {
            let Some(w) = weak.upgrade() else { return };
            let (targets, edited) = match session.lock() {
                Ok(guard) if guard.batch && !guard.targets.is_empty() => {
                    (guard.targets.clone(), guard.edited_fields.clone())
                }
                _ => {
                    set_status(&w, "Select multiple tracks to rename them all from tags.", true);
                    return;
                }
            };
            let patch = match patch_from_window(&w, &edited) {
                Ok(patch) => patch,
                Err(error) => {
                    set_status(&w, error, true);
                    return;
                }
            };
            let template = w.get_tag_editor_rename_template().to_string();
            let paths: Vec<PathBuf> = targets.iter().map(|t| PathBuf::from(&t.audio_path)).collect();
            let tags_of = |path: &Path| -> Result<AudioTags, String> {
                let mut tags = read_tags(path).map_err(|e| e.to_string())?;
                patch.apply_to(&mut tags);
                Ok(tags)
            };
            let plan = plan_batch_rename(&paths, &template, &tags_of);
            let lines: Vec<String> = plan
                .iter()
                .map(|item| {
                    let old_name = file_name_of(&item.old_path.to_string_lossy());
                    let new_name = file_name_of(&item.new_path.to_string_lossy());
                    let mut line = if item.new_path == item.old_path {
                        format!("{old_name} (unchanged)")
                    } else {
                        format!("{old_name} → {new_name}")
                    };
                    if let Some(error) = &item.error {
                        line.push_str(&format!("  ⚠ {error}"));
                    }
                    line
                })
                .collect();
            if let Ok(mut s) = session.lock() {
                s.pending_batch_rename = plan;
            }
            w.set_preview_kind("batch-rename".into());
            w.set_preview_title(format!("Rename {} file(s) from tags?", targets.len()).into());
            w.set_preview_subtitle(format!("Template: {template} — files and their .lrc companions move together; collisions are refused.").into());
            w.set_preview_lines(ModelRc::new(VecModel::from(
                lines
                    .into_iter()
                    .map(SharedString::from)
                    .collect::<Vec<_>>(),
            )));
            w.set_preview_confirm_label("Rename files".into());
            w.set_preview_open(true);
        });
    }

    // Album / artist entry points: whole-album/artist batch editing from the
    // Albums and Artists pages, plus per-track tag buttons in their detail
    // lists.
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let loader = Arc::clone(art_loader);
        let session = Arc::clone(&session);
        window.on_edit_tags_for_album(move |album_idx| {
            let Some(w) = weak.upgrade() else { return };
            let Some(album) = w.get_albums().row_data(album_idx as usize) else {
                return;
            };
            let name = album.name.to_string();
            let tracks = state
                .lock()
                .map(|guard| {
                    guard
                        .all_tracks
                        .iter()
                        .filter(|t| t.album == name)
                        .cloned()
                        .collect::<Vec<Track>>()
                })
                .unwrap_or_default();
            if tracks.is_empty() {
                set_status(&w, "No tracks found for this album.", true);
                return;
            }
            open_tracks(&w, tracks, &loader, &session);
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let loader = Arc::clone(art_loader);
        let session = Arc::clone(&session);
        window.on_edit_tags_for_album_track(move |row_idx| {
            let Some(w) = weak.upgrade() else { return };
            let track = state.lock().ok().and_then(|guard| {
                guard
                    .album_detail_tracks
                    .get(row_idx as usize)
                    .and_then(|&idx| guard.all_tracks.get(idx))
                    .cloned()
            });
            match track {
                Some(track) => open_tag_editor_for_track(&w, track, &loader, &session),
                None => set_status(&w, "No track selected.", true),
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let loader = Arc::clone(art_loader);
        let session = Arc::clone(&session);
        window.on_edit_tags_for_artist(move |artist_idx| {
            let Some(w) = weak.upgrade() else { return };
            let Some(artist) = w.get_artists().row_data(artist_idx as usize) else {
                return;
            };
            let name = artist.name.to_string();
            let tracks = state
                .lock()
                .map(|guard| {
                    guard
                        .all_tracks
                        .iter()
                        .filter(|t| t.artist == name)
                        .cloned()
                        .collect::<Vec<Track>>()
                })
                .unwrap_or_default();
            if tracks.is_empty() {
                set_status(&w, "No tracks found for this artist.", true);
                return;
            }
            open_tracks(&w, tracks, &loader, &session);
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let loader = Arc::clone(art_loader);
        let session = Arc::clone(&session);
        window.on_edit_tags_for_artist_track(move |row_idx| {
            let Some(w) = weak.upgrade() else { return };
            let track = state.lock().ok().and_then(|guard| {
                guard
                    .artist_detail_tracks
                    .get(row_idx as usize)
                    .and_then(|&idx| guard.all_tracks.get(idx))
                    .cloned()
            });
            match track {
                Some(track) => open_tag_editor_for_track(&w, track, &loader, &session),
                None => set_status(&w, "No track selected.", true),
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let loader = Arc::clone(art_loader);
        let session = Arc::clone(&session);
        window.on_edit_tags_for_browse_track(move |row_idx| {
            let Some(w) = weak.upgrade() else { return };
            let track = state.lock().ok().and_then(|guard| {
                crate::detail_track_at(&guard, crate::DetailSource::Browse, row_idx.max(0) as usize)
            });
            match track {
                Some(track) => open_tag_editor_for_track(&w, track, &loader, &session),
                None => set_status(&w, "No track selected.", true),
            }
        });
    }
    {
        // Batch (album/artist/multi-select) editor: the song list's tag
        // button opens that one song in the full single-track editor so
        // its own metadata can differ from the common batch values.
        let weak = window.as_weak();
        let loader = Arc::clone(art_loader);
        let session = Arc::clone(&session);
        window.on_tag_editor_edit_batch_track(move |row_idx| {
            let Some(w) = weak.upgrade() else { return };
            let idx = row_idx.max(0) as usize;
            let picked = session.lock().ok().and_then(|s| {
                let context = if !s.batch_context.is_empty() {
                    s.batch_context.clone()
                } else {
                    s.targets.clone()
                };
                let track = context.get(idx).cloned();
                track.map(|track| (track, context, idx))
            });
            match picked {
                Some((track, context, idx)) => {
                    open_batch_track_at(&w, track, context, idx, &loader, &session)
                }
                None => set_status(&w, "No track selected.", true),
            }
        });
    }
    {
        // Album walk: Prev/Next between songs of the batch list, and Back
        // returns to the batch editor (common values recomputed from the
        // files, so just-saved per-song edits show through).
        let weak = window.as_weak();
        let loader = Arc::clone(art_loader);
        let session = Arc::clone(&session);
        window.on_tag_editor_batch_prev(move || {
            if let Some(w) = weak.upgrade() {
                batch_navigate(&w, &loader, &session, -1);
            }
        });
    }
    {
        let weak = window.as_weak();
        let loader = Arc::clone(art_loader);
        let session = Arc::clone(&session);
        window.on_tag_editor_batch_next(move || {
            if let Some(w) = weak.upgrade() {
                batch_navigate(&w, &loader, &session, 1);
            }
        });
    }
    {
        let weak = window.as_weak();
        let loader = Arc::clone(art_loader);
        let session = Arc::clone(&session);
        window.on_tag_editor_batch_back(move || {
            let Some(w) = weak.upgrade() else { return };
            if w.get_tag_editor_is_dirty() {
                set_status(
                    &w,
                    "Save this song first (or Close without saving), then go back to the album list.",
                    true,
                );
                return;
            }
            let context = session
                .lock()
                .map(|s| s.batch_context.clone())
                .unwrap_or_default();
            if !context.is_empty() {
                open_tag_editor_batch(&w, context, &loader, &session);
            }
        });
    }
    {
        // Picker filter (both the batch list and the in-context picker):
        // rows are re-filtered on every keystroke by title/artist; the
        // index field keeps full-album positions for clicks.
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_tag_editor_batch_filter_changed(move |query| {
            if let Some(w) = weak.upgrade() {
                refresh_batch_rows(&w, &session, query.as_ref());
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let loader = Arc::clone(art_loader);
        window.on_fetch_missing_covers(move || {
            let Some(w) = weak.upgrade() else { return };
            spawn_fetch_covers(&w, &state, &loader, None);
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let loader = Arc::clone(art_loader);
        window.on_fetch_album_cover(move |album_idx| {
            let Some(w) = weak.upgrade() else { return };
            let name = w
                .get_albums()
                .row_data(album_idx as usize)
                .map(|album| album.name.to_string());
            match name {
                Some(name) => spawn_fetch_covers(&w, &state, &loader, Some(name)),
                None => {
                    w.set_lyrics_action_is_busy(false);
                    w.set_lyrics_action_is_error(false);
                    w.set_lyrics_action_status("No album selected.".into());
                }
            }
        });
    }

    // Remove the lyrics embedded in the tags (single file).
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let loader = Arc::clone(art_loader);
        let session = Arc::clone(&session);
        window.on_tag_editor_remove_embedded_lyrics(move || {
            let Some(w) = weak.upgrade() else { return };
            let target = session.lock().ok().and_then(|s| {
                if s.batch {
                    None
                } else {
                    s.targets.first().cloned()
                }
            });
            let Some(target) = target else {
                set_status(&w, "Open one track to remove its embedded lyrics.", true);
                return;
            };
            snapshot_targets(std::slice::from_ref(&target), "remove-embedded-lyrics");
            match lyrics_core::clear_embedded_lyrics(&target.audio_path) {
                Ok(()) => {
                    w.set_tag_editor_embedded_lyrics_info("".into());
                    w.set_tag_editor_embedded_lyrics_preview("".into());
                    load_library_into_ui(&w, &state, &loader);
                    set_status(
                        &w,
                        "Embedded lyrics removed ✓ (Undo Tags can restore)",
                        false,
                    );
                }
                Err(error) => set_status(
                    &w,
                    format!("Could not remove embedded lyrics: {error}"),
                    true,
                ),
            }
        });
    }

    // Undo the newest tag snapshot (batch save / converters / AcoustID).
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let loader = Arc::clone(art_loader);
        window.on_undo_tag_changes(move || {
            let Some(w) = weak.upgrade() else { return };
            let announce = |message: String, is_error: bool| {
                w.set_lyrics_action_is_busy(false);
                w.set_lyrics_action_is_error(is_error);
                w.set_lyrics_action_sticky(false);
                w.set_lyrics_action_status(message.into());
            };
            let Some(root) = tag_undo_root() else {
                announce("Tag undo storage is unavailable.".to_string(), true);
                return;
            };
            let Some(dir) = latest_tag_snapshot(&root) else {
                announce(
                    "No tag snapshot to undo — snapshots are taken automatically before batch tag changes."
                        .to_string(),
                    false,
                );
                return;
            };
            let label = load_tag_snapshot(&dir)
                .map(|snapshot| snapshot.label)
                .unwrap_or_else(|_| "snapshot".to_string());
            match restore_tag_snapshot(&dir) {
                Ok(restored) => {
                    delete_tag_snapshot(&dir);
                    lyrics_core::clear_folder_art_cache();
                    load_library_into_ui(&w, &state, &loader);
                    announce(
                        format!("Undid '{label}': restored tags for {restored} file(s)."),
                        false,
                    );
                }
                Err(error) => announce(format!("Undo failed ({label}): {error}"), true),
            }
        });
    }

    // Batch AcoustID identification over the multi-selection: fingerprint
    // every track (cached for duplicate detection + Health mismatches),
    // then preview matches before applying any tags.
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let session = Arc::clone(&session);
        window.on_identify_selected_acoustid(move || {
            let Some(w) = weak.upgrade() else { return };
            let targets: Vec<Track> = state
                .lock()
                .map(|guard| {
                    guard
                        .all_tracks
                        .iter()
                        .filter(|t| guard.selected_paths.contains(&t.audio_path))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            if targets.is_empty() {
                w.set_lyrics_action_is_busy(false);
                w.set_lyrics_action_is_error(false);
                w.set_lyrics_action_sticky(false);
                w.set_lyrics_action_status(
                    "Select track(s) first (Ctrl/Cmd+click), then Identify (AcoustID).".into(),
                );
                return;
            }
            let api_key = lyrics_core::load_settings()
                .map(|settings| settings.acoustid_api_key)
                .unwrap_or_default();
            w.set_lyrics_action_is_busy(true);
            w.set_lyrics_action_is_error(false);
            w.set_lyrics_action_sticky(true);
            w.set_lyrics_action_status(format!(
                "Fingerprinting {} track(s) with AcoustID…",
                targets.len()
            ).into());
            let event_loop = weak.clone();
            let session = Arc::clone(&session);
            std::thread::spawn(move || {
                let db = open_database().ok();
                let mut pending: Vec<(String, AcoustIdMatch)> = Vec::new();
                let mut failures = 0usize;
                let mut abort: Option<String> = None;
                for track in &targets {
                    let path = Path::new(&track.audio_path);
                    match lookup_acoustid(path, &api_key) {
                        Ok(Some(found)) => {
                            if let Some(db) = &db {
                                let _ = db.upsert_fingerprint(&FingerprintRecord {
                                    audio_path: track.audio_path.clone(),
                                    fingerprint: found.fingerprint.clone(),
                                    duration_secs: found.duration_secs,
                                    acoustid_id: found.acoustid_id.clone(),
                                    recording_id: found.recording_id.clone(),
                                    match_title: found.title.clone(),
                                    match_artist: found.artist.clone(),
                                    score: found.score,
                                    checked_at: std::time::SystemTime::now()
                                        .duration_since(std::time::UNIX_EPOCH)
                                        .map(|age| age.as_secs() as i64)
                                        .unwrap_or(0),
                                });
                            }
                            pending.push((track.audio_path.clone(), found));
                        }
                        Ok(None) => {
                            if let Ok((fingerprint, duration)) =
                                fingerprint_with_fpcalc(path)
                            {
                                if let Some(db) = &db {
                                    let _ = db.upsert_fingerprint(&FingerprintRecord {
                                        audio_path: track.audio_path.clone(),
                                        fingerprint,
                                        duration_secs: duration,
                                        acoustid_id: String::new(),
                                        recording_id: String::new(),
                                        match_title: String::new(),
                                        match_artist: String::new(),
                                        score: 0.0,
                                        checked_at: std::time::SystemTime::now()
                                            .duration_since(std::time::UNIX_EPOCH)
                                            .map(|age| age.as_secs() as i64)
                                            .unwrap_or(0),
                                    });
                                }
                            }
                        }
                        Err(error) => {
                            if error.contains("fpcalc") || error.contains("API key") {
                                abort = Some(error);
                                break;
                            }
                            failures += 1;
                        }
                    }
                }
                let total = targets.len();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(w) = event_loop.upgrade() else { return };
                    w.set_lyrics_action_is_busy(false);
                    w.set_lyrics_action_is_error(false);
                    w.set_lyrics_action_sticky(false);
                    if let Some(error) = abort {
                        w.set_lyrics_action_is_error(true);
                        w.set_lyrics_action_status(error.into());
                        return;
                    }
                    if pending.is_empty() {
                        w.set_lyrics_action_status(
                            format!(
                                "AcoustID identified none of the {total} selected track(s) ({failures} failed)."
                            )
                            .into(),
                        );
                        return;
                    }
                    let track_by_path: std::collections::HashMap<String, Track> = targets
                        .iter()
                        .map(|t| (t.audio_path.clone(), t.clone()))
                        .collect();
                    let lines: Vec<String> = pending
                        .iter()
                        .map(|(path, found)| {
                            let current = track_by_path.get(path.as_str());
                            let differs = current.is_some_and(|track| {
                                lyrics_core::matching::normalize_title(&found.title)
                                    != lyrics_core::matching::normalize_title(&track.title)
                                    || (!found.artist.trim().is_empty()
                                        && lyrics_core::matching::normalize_title(&found.artist)
                                            != lyrics_core::matching::normalize_title(&track.artist))
                            });
                            format!(
                                "{}: {} — {} ({}%){}",
                                file_name_of(path),
                                found.artist,
                                found.title,
                                (found.score * 100.0).round() as i32,
                                if differs { "  ⚠ tags differ" } else { "" }
                            )
                        })
                        .collect();
                    if let Ok(mut guard) = session.lock() {
                        guard.pending_acoustid = pending;
                    }
                    w.set_preview_kind("acoustid-batch".into());
                    w.set_preview_title(format!(
                        "Apply AcoustID tags to {} track(s)?",
                        lines.len()
                    ).into());
                    w.set_preview_subtitle(
                        "Fingerprints are cached for duplicate detection and Health mismatch checks. Applying overwrites title/artist/album/year/track + MBIDs with spares left filled from the match."
                            .into(),
                    );
                    w.set_preview_lines(ModelRc::new(VecModel::from(
                        lines
                            .into_iter()
                            .map(SharedString::from)
                            .collect::<Vec<_>>(),
                    )));
                    w.set_preview_confirm_label("Apply tags".into());
                    w.set_preview_open(true);
                });
            });
        });
    }

    // Keyless fingerprint scan: cache fpcalc fingerprints for the
    // selection (or the one row) without any AcoustID lookup — powers
    // same-audio duplicate groups; previously matched fields are kept.
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        window.on_fingerprint_track(move |row_idx| {
            let Some(w) = weak.upgrade() else { return };
            let targets = selection_or_row(&state, row_idx);
            if targets.is_empty() {
                w.set_lyrics_action_is_busy(false);
                w.set_lyrics_action_is_error(false);
                w.set_lyrics_action_sticky(false);
                w.set_lyrics_action_status("No track selected to fingerprint.".into());
                return;
            }
            w.set_lyrics_action_is_busy(true);
            w.set_lyrics_action_is_error(false);
            w.set_lyrics_action_sticky(true);
            w.set_lyrics_action_status(
                format!("Fingerprinting {} track(s) with fpcalc…", targets.len()).into(),
            );
            let event_loop = weak.clone();
            std::thread::spawn(move || {
                let db = open_database().ok();
                let existing = db
                    .as_ref()
                    .and_then(|db| db.fingerprint_map().ok())
                    .unwrap_or_default();
                let mut done = 0usize;
                let mut failures = 0usize;
                let mut abort: Option<String> = None;
                for track in &targets {
                    match fingerprint_with_fpcalc(Path::new(&track.audio_path)) {
                        Ok((fingerprint, duration)) => {
                            if let Some(db) = &db {
                                let prior = existing.get(&track.audio_path);
                                let _ = db.upsert_fingerprint(&FingerprintRecord {
                                    audio_path: track.audio_path.clone(),
                                    fingerprint,
                                    duration_secs: duration,
                                    acoustid_id: prior
                                        .map(|r| r.acoustid_id.clone())
                                        .unwrap_or_default(),
                                    recording_id: prior
                                        .map(|r| r.recording_id.clone())
                                        .unwrap_or_default(),
                                    match_title: prior
                                        .map(|r| r.match_title.clone())
                                        .unwrap_or_default(),
                                    match_artist: prior
                                        .map(|r| r.match_artist.clone())
                                        .unwrap_or_default(),
                                    score: prior.map(|r| r.score).unwrap_or(0.0),
                                    checked_at: std::time::SystemTime::now()
                                        .duration_since(std::time::UNIX_EPOCH)
                                        .map(|age| age.as_secs() as i64)
                                        .unwrap_or(0),
                                });
                            }
                            done += 1;
                        }
                        Err(error) => {
                            if error.contains("fpcalc") {
                                abort = Some(error);
                                break;
                            }
                            failures += 1;
                        }
                    }
                }
                let total = targets.len();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(w) = event_loop.upgrade() else { return };
                    w.set_lyrics_action_is_busy(false);
                    w.set_lyrics_action_sticky(false);
                    if let Some(error) = abort {
                        w.set_lyrics_action_is_error(true);
                        w.set_lyrics_action_status(error.into());
                    } else {
                        w.set_lyrics_action_is_error(false);
                        w.set_lyrics_action_status(
                            format!(
                                "Fingerprinted {done} of {total} track(s) (no API key needed; {failures} failed). Duplicates cleanup + Health now know this audio."
                            )
                            .into(),
                        );
                    }
                });
            });
        });
    }

    // Batch MusicBrainz auto-tagging over the selection (or one row):
    // text lookup per track, preview, then apply — no API key needed.
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let session = Arc::clone(&session);
        window.on_autotag_track(move |row_idx| {
            let Some(w) = weak.upgrade() else { return };
            let targets = selection_or_row(&state, row_idx);
            if targets.is_empty() {
                w.set_lyrics_action_is_busy(false);
                w.set_lyrics_action_is_error(false);
                w.set_lyrics_action_sticky(false);
                w.set_lyrics_action_status("No track selected to auto-tag.".into());
                return;
            }
            w.set_lyrics_action_is_busy(true);
            w.set_lyrics_action_is_error(false);
            w.set_lyrics_action_sticky(true);
            w.set_lyrics_action_status(format!(
                "Looking up {} track(s) on MusicBrainz…",
                targets.len()
            ).into());
            let event_loop = weak.clone();
            let session = Arc::clone(&session);
            std::thread::spawn(move || {
                let mut pending: Vec<(String, MusicBrainzMatch)> = Vec::new();
                let mut unmatched = 0usize;
                let mut failures = 0usize;
                for track in &targets {
                    let file_tags = read_tags(&track.audio_path).unwrap_or_default();
                    let pick = |tag_value: &str, fallback: &str| {
                        if tag_value.trim().is_empty() {
                            fallback.to_string()
                        } else {
                            tag_value.trim().to_string()
                        }
                    };
                    let artist = pick(&file_tags.artist, &track.artist);
                    let title = pick(&file_tags.title, &track.title);
                    let album = pick(&file_tags.album, &track.album);
                    match lookup_musicbrainz_match(&artist, &title, &album) {
                        Ok(Some(found)) => pending.push((track.audio_path.clone(), found)),
                        Ok(None) => unmatched += 1,
                        Err(error) => {
                            if error.contains("Enter a title") {
                                unmatched += 1;
                            } else {
                                failures += 1;
                            }
                        }
                    }
                    // MusicBrainz allows ~1 request/second.
                    std::thread::sleep(Duration::from_millis(1100));
                }
                let total = targets.len();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(w) = event_loop.upgrade() else { return };
                    w.set_lyrics_action_is_busy(false);
                    w.set_lyrics_action_sticky(false);
                    if pending.is_empty() {
                        w.set_lyrics_action_is_error(false);
                        w.set_lyrics_action_status(
                            format!(
                                "MusicBrainz matched none of the {total} track(s) ({unmatched} unmatched, {failures} failed)."
                            )
                            .into(),
                        );
                        return;
                    }
                    let track_by_path: std::collections::HashMap<String, Track> = targets
                        .iter()
                        .map(|t| (t.audio_path.clone(), t.clone()))
                        .collect();
                    let lines: Vec<String> = pending
                        .iter()
                        .map(|(path, found)| {
                            let differs = track_by_path.get(path.as_str()).is_some_and(|track| {
                                lyrics_core::matching::normalize_title(&found.title)
                                    != lyrics_core::matching::normalize_title(&track.title)
                                    || lyrics_core::matching::normalize_title(&found.artist)
                                        != lyrics_core::matching::normalize_title(&track.artist)
                            });
                            format!(
                                "{}: {} — {} ({}){}",
                                file_name_of(path),
                                found.artist,
                                found.title,
                                found.album,
                                if differs { "  ⚠ tags differ" } else { "" }
                            )
                        })
                        .collect();
                    if let Ok(mut guard) = session.lock() {
                        guard.pending_autotag = pending;
                    }
                    w.set_preview_kind("autotag-batch".into());
                    w.set_preview_title(format!(
                        "Apply MusicBrainz tags to {} track(s)?",
                        lines.len()
                    ).into());
                    w.set_preview_subtitle(format!(
                        "Matched by current title/artist/album. {unmatched} unmatched, {failures} failed — unmatched tracks are left alone."
                    ).into());
                    w.set_preview_lines(ModelRc::new(VecModel::from(
                        lines
                            .into_iter()
                            .map(SharedString::from)
                            .collect::<Vec<_>>(),
                    )));
                    w.set_preview_confirm_label("Apply tags".into());
                    w.set_preview_open(true);
                });
            });
        });
    }

    // Undo Rename: move the newest batch/single rename back (files and
    // their .lrc companions), refusing collisions.
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let loader = Arc::clone(art_loader);
        window.on_undo_rename(move || {
            let Some(w) = weak.upgrade() else { return };
            let announce = |message: String, is_error: bool| {
                w.set_lyrics_action_is_busy(false);
                w.set_lyrics_action_is_error(is_error);
                w.set_lyrics_action_sticky(false);
                w.set_lyrics_action_status(message.into());
            };
            let Some(root) = rename_undo_root() else {
                announce("Rename undo storage is unavailable.".to_string(), true);
                return;
            };
            let Some(dir) = latest_rename_undo(&root) else {
                announce(
                    "No rename to undo — renames from the tag editor are recorded automatically."
                        .to_string(),
                    false,
                );
                return;
            };
            let pairs = match load_rename_undo(&dir) {
                Ok(pairs) => pairs,
                Err(error) => {
                    announce(format!("Undo rename failed: {error}"), true);
                    return;
                }
            };
            let mut failures: Vec<String> = Vec::new();
            let mut restored = 0usize;
            for entry in pairs.iter().rev() {
                let current = PathBuf::from(&entry.new_path);
                let stem = Path::new(&entry.old_path)
                    .file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
                    .unwrap_or_default();
                match rename_audio_file(&current, &stem) {
                    Ok(restored_path) => {
                        restored += 1;
                        if let Ok(db) = open_database() {
                            let _ = db.rename_track_path(
                                &entry.new_path,
                                &restored_path.to_string_lossy(),
                                &restored_path.with_extension("lrc").to_string_lossy(),
                            );
                        }
                        invalidate_track_cover(&restored_path.to_string_lossy());
                    }
                    Err(error) => {
                        failures.push(format!("{}: {error}", file_name_of(&entry.new_path)))
                    }
                }
            }
            lyrics_core::clear_folder_art_cache();
            load_library_into_ui(&w, &state, &loader);
            if failures.is_empty() {
                delete_rename_undo(&dir);
                announce(format!("Undid rename for {restored} file(s)."), false);
            } else {
                announce(
                    format!(
                        "Undid {restored} rename(s); failed: {}",
                        failures
                            .iter()
                            .take(2)
                            .cloned()
                            .collect::<Vec<_>>()
                            .join("; ")
                    ),
                    true,
                );
            }
        });
    }

    // Fetch front-cover art from Discogs in the background (screen values
    // win; the loaded track's values fill blanks). Also fills parsed
    // artist/album from the matched release for review before Save.
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_tag_editor_fetch_discogs_cover(move || {
            let Some(w) = weak.upgrade() else { return };
            let target = session.lock().ok().and_then(|s| s.targets.first().cloned());
            let mut artist = w.get_tag_editor_artist().to_string();
            let mut album = w.get_tag_editor_album().to_string();
            if artist.trim().is_empty() {
                artist = target
                    .as_ref()
                    .map(|t| t.artist.clone())
                    .unwrap_or_default();
            }
            if album.trim().is_empty() {
                album = target.as_ref().map(|t| t.album.clone()).unwrap_or_default();
            }
            let token = lyrics_core::load_settings()
                .map(|settings| settings.discogs_token)
                .unwrap_or_default();
            set_status(&w, "Searching Discogs for cover art…", false);
            let event_loop = weak.clone();
            let session = Arc::clone(&session);
            std::thread::spawn(move || {
                let result = fetch_discogs_cover_art(&artist, &album, &token);
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(w) = event_loop.upgrade() else {
                        return;
                    };
                    match result {
                        Ok(Some(found)) => {
                            let info = lyrics_core::cover_info_for_bytes(&found.cover_bytes);
                            if let Ok(mut s) = session.lock() {
                                s.cover_action = CoverAction::Replace {
                                    data: found.cover_bytes.clone(),
                                };
                                if !found.artist.is_empty() {
                                    s.edited_fields.insert("artist".to_string());
                                }
                                if !found.album.is_empty() {
                                    s.edited_fields.insert("album".to_string());
                                }
                                if found.year.is_some() {
                                    s.edited_fields.insert("year".to_string());
                                }
                            }
                            if !found.artist.is_empty() {
                                w.set_tag_editor_artist(found.artist.clone().into());
                            }
                            if !found.album.is_empty() {
                                w.set_tag_editor_album(found.album.clone().into());
                            }
                            if let Some(year) = found.year {
                                w.set_tag_editor_year(year.to_string().into());
                            }
                            if let Some(pixels) = decode_cover_rgb(&found.cover_bytes) {
                                w.set_tag_editor_cover(slint::Image::from_rgb8(pixels));
                            }
                            w.set_tag_editor_has_cover(true);
                            w.set_tag_editor_cover_info(
                                info.map(|info| format!("New cover · {}", info.display_text()))
                                    .unwrap_or_else(|| "New cover".to_string())
                                    .into(),
                            );
                            w.set_tag_editor_is_dirty(true);
                            set_status(&w, "Discogs match filled in — review, then Save.", false);
                        }
                        Ok(None) => set_status(
                            &w,
                            format!("No Discogs release matched '{artist} — {album}'."),
                            true,
                        ),
                        Err(error) => set_status(&w, error, true),
                    }
                });
            });
        });
    }

    // Cover manager: compare candidates from folder art, MusicBrainz,
    // and Discogs for the file on screen, then stage the pick into the
    // editor (Save writes it). Also offers in-place shrinking of an
    // oversized embedded cover.
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_tag_editor_compare_covers(move || {
            let Some(w) = weak.upgrade() else { return };
            let target = session.lock().ok().and_then(|s| s.targets.first().cloned());
            let Some(target) = target else { return };
            let mut artist = w.get_tag_editor_artist().to_string();
            let mut album = w.get_tag_editor_album().to_string();
            if artist.trim().is_empty() {
                artist = target.artist.clone();
            }
            if album.trim().is_empty() {
                album = target.album.clone();
            }
            let token = lyrics_core::load_settings()
                .map(|settings| settings.discogs_token)
                .unwrap_or_default();
            set_status(
                &w,
                "Comparing cover candidates (folder, MusicBrainz, Discogs)…",
                false,
            );
            let event_loop = weak.clone();
            let session = Arc::clone(&session);
            let path = target.audio_path.clone();
            std::thread::spawn(move || {
                let mut candidates: Vec<CoverCandidate> = Vec::new();
                if let Some(folder) = folder_cover_candidate(Path::new(&path)) {
                    candidates.push(folder);
                }
                if let Ok(remote) = fetch_cover_candidates(&artist, &album, &token) {
                    candidates.extend(remote);
                }
                let embedded = read_tags(&path)
                    .ok()
                    .and_then(|tags| tags.cover)
                    .map(|cover| cover.display_text())
                    .unwrap_or_else(|| "none".to_string());
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(w) = event_loop.upgrade() else {
                        return;
                    };
                    if let Ok(mut guard) = session.lock() {
                        guard.pending_covers = candidates.clone();
                    }
                    let row_models: Vec<crate::CoverManagerRow> = candidates
                        .iter()
                        .map(|candidate| crate::CoverManagerRow {
                            title: format!("[{}] {}", candidate.source, candidate.label).into(),
                            subtitle: candidate
                                .info
                                .as_ref()
                                .map(|info| info.display_text())
                                .unwrap_or_else(|| "unknown size".to_string())
                                .into(),
                        })
                        .collect();
                    w.set_cover_manager_rows(slint::ModelRc::new(slint::VecModel::from(
                        row_models,
                    )));
                    w.set_cover_manager_title("Cover manager".into());
                    w.set_cover_manager_subtitle(
                        format!(
                            "{} — pick a candidate to stage it, then Save the tag editor",
                            file_name_of(&path)
                        )
                        .into(),
                    );
                    w.set_cover_manager_embedded_info(embedded.into());
                    w.set_cover_manager_open(true);
                    set_status(&w, SharedString::new(), false);
                });
            });
        });
    }
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_cover_manager_apply(move |idx| {
            let Some(w) = weak.upgrade() else { return };
            let candidate = session
                .lock()
                .ok()
                .and_then(|guard| guard.pending_covers.get(idx as usize).cloned());
            let Some(candidate) = candidate else {
                w.set_cover_manager_open(false);
                return;
            };
            if let Ok(mut guard) = session.lock() {
                guard.cover_action = CoverAction::Replace {
                    data: candidate.bytes.clone(),
                };
            }
            if let Some(pixels) = decode_cover_rgb(&candidate.bytes) {
                w.set_tag_editor_cover(slint::Image::from_rgb8(pixels));
            }
            w.set_tag_editor_has_cover(true);
            w.set_tag_editor_cover_info(
                candidate
                    .info
                    .as_ref()
                    .map(|info| format!("New cover · {}", info.display_text()))
                    .unwrap_or_else(|| "New cover".to_string())
                    .into(),
            );
            w.set_tag_editor_is_dirty(true);
            w.set_cover_manager_open(false);
            set_status(
                &w,
                format!(
                    "[{}] {} staged — Save the tag editor to embed it.",
                    candidate.source, candidate.label
                ),
                false,
            );
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let loader = Arc::clone(art_loader);
        let session = Arc::clone(&session);
        window.on_cover_manager_optimize(move || {
            if weak.upgrade().is_none() {
                return;
            }
            let target = session.lock().ok().and_then(|s| s.targets.first().cloned());
            let Some(target) = target else { return };
            snapshot_targets(std::slice::from_ref(&target), "cover-optimize");
            let event_loop = weak.clone();
            let state = Arc::clone(&state);
            let loader = Arc::clone(&loader);
            let path = target.audio_path.clone();
            std::thread::spawn(move || {
                let result = optimize_embedded_cover(&path, 1000, 85);
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(w) = event_loop.upgrade() else {
                        return;
                    };
                    match result {
                        Ok(Some(saved)) => {
                            lyrics_core::clear_folder_art_cache();
                            invalidate_track_cover(&path);
                            load_library_into_ui(&w, &state, &loader);
                            set_status(
                                &w,
                                format!("Cover shrunk — saved {}.", format_size(saved)),
                                false,
                            );
                        }
                        Ok(None) => set_status(
                            &w,
                            "Cover is already 1000px or smaller — nothing to shrink.",
                            true,
                        ),
                        Err(error) => set_status(&w, error, true),
                    }
                });
            });
        });
    }
    {
        let weak = window.as_weak();
        window.on_cover_manager_close(move || {
            if let Some(w) = weak.upgrade() {
                w.set_cover_manager_open(false);
            }
        });
    }

    // Release-level MusicBrainz tagging: search releases for the album
    // on screen (or the batch's common album), match local tracks to
    // the best release's tracklist by disc/track/title/duration, and
    // preview the patches before applying.
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_tag_editor_match_release(move || {
            let Some(w) = weak.upgrade() else { return };
            let targets = session
                .lock()
                .ok()
                .map(|guard| guard.targets.clone())
                .unwrap_or_default();
            if targets.is_empty() {
                return;
            }
            let mut artist = w.get_tag_editor_artist().to_string();
            let mut album = w.get_tag_editor_album().to_string();
            if artist.trim().is_empty() {
                artist = targets.first().map(|t| t.artist.clone()).unwrap_or_default();
            }
            if album.trim().is_empty() {
                album = targets.first().map(|t| t.album.clone()).unwrap_or_default();
            }
            set_status(&w, "Searching MusicBrainz releases…", false);
            let event_loop = weak.clone();
            let weak_bg = weak.clone();
            let session = Arc::clone(&session);
            std::thread::spawn(move || {
                let result = (|| -> Result<Vec<String>, String> {
                    let summaries = search_musicbrainz_releases(&artist, &album)?;
                    let Some(first) = summaries.first() else {
                        return Err(format!(
                            "No MusicBrainz release found for '{artist} — {album}'."
                        ));
                    };
                    let release = fetch_musicbrainz_release(&first.id)?;
                    let locals: Vec<MusicBrainzReleaseLocalTrack> = targets
                        .iter()
                        .map(|track| {
                            let tags = read_tags(&track.audio_path).unwrap_or_default();
                            MusicBrainzReleaseLocalTrack {
                                path: track.audio_path.clone(),
                                title: if tags.title.trim().is_empty() {
                                    track.title.clone()
                                } else {
                                    tags.title.clone()
                                },
                                artist: if tags.artist.trim().is_empty() {
                                    track.artist.clone()
                                } else {
                                    tags.artist.clone()
                                },
                                album: if tags.album.trim().is_empty() {
                                    track.album.clone()
                                } else {
                                    tags.album.clone()
                                },
                                duration_secs: track.duration_seconds,
                                track_number: tags.track_number,
                                disc_number: tags.disc_number,
                            }
                        })
                        .collect();
                    let plan = plan_musicbrainz_release(&release, &locals);
                    let mut lines: Vec<String> = vec![format!(
                        "Release: {} [{}]",
                        release.summary.display_text(),
                        release.summary.id
                    )];
                    let mut pending: Vec<(String, TagPatch)> = Vec::new();
                    for m in &plan {
                        lines.push(m.summary.clone());
                        if m.release_track_index.is_some() {
                            pending.push((locals[m.local_index].path.clone(), m.patch.clone()));
                        }
                    }
                    if pending.is_empty() {
                        return Err(
                            "No confident release matches — check titles/track numbers, or use the CLI picker."
                                .to_string(),
                        );
                    }
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(w) = event_loop.upgrade() else { return };
                        if let Ok(mut guard) = session.lock() {
                            guard.pending_release = pending;
                        }
                        set_status(&w, SharedString::new(), false);
                        show_generic_preview(
                            &w,
                            "Match album to MusicBrainz release",
                            "Confident matches only. Applying writes album fields, MBIDs, label, and track/disc numbers (snapshot first).",
                            lines,
                            "Apply release tags",
                            "release-tag",
                        );
                    });
                    Ok(vec![])
                })();
                if let Err(error) = result {
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(w) = weak_bg.upgrade() else { return };
                        set_status(&w, error, true);
                    });
                }
            });
        });
    }

    // Write-ReplayGain actions: from the tag editor (its targets) and
    // from the track context menu (row or multi-selection).
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_tag_editor_write_replaygain(move || {
            let Some(w) = weak.upgrade() else { return };
            let paths: Vec<String> = session
                .lock()
                .ok()
                .map(|guard| guard.targets.iter().map(|t| t.audio_path.clone()).collect())
                .unwrap_or_default();
            spawn_replaygain_preview(&w, &session, paths);
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let session = Arc::clone(&session);
        window.on_write_replaygain_track(move |idx| {
            let Some(w) = weak.upgrade() else { return };
            let targets = selection_or_row(&state, idx);
            let paths: Vec<String> = targets.iter().map(|t| t.audio_path.clone()).collect();
            spawn_replaygain_preview(&w, &session, paths);
        });
    }

    // Organize: preview the folder-template move plan for the whole
    // library, then confirm in the generic preview dialog.
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let session = Arc::clone(&session);
        window.on_organize_preview(move || {
            let Some(w) = weak.upgrade() else { return };
            let template = w.get_organize_template().to_string();
            let tracks = state
                .lock()
                .ok()
                .map(|guard| guard.all_tracks.clone())
                .unwrap_or_default();
            if tracks.is_empty() {
                set_status(&w, "The library is empty — nothing to organize.", true);
                return;
            }
            let root = organize_root_for(&tracks);
            let items: Vec<OrganizeItem> = tracks
                .iter()
                .map(|track| OrganizeItem {
                    old_path: PathBuf::from(&track.audio_path),
                    tags: read_tags(&track.audio_path).unwrap_or_else(|_| AudioTags {
                        title: track.title.clone(),
                        artist: track.artist.clone(),
                        album: track.album.clone(),
                        ..Default::default()
                    }),
                })
                .collect();
            let plan = plan_organize(&items, &root, &template);
            let movable = plan
                .iter()
                .filter(|p| p.error.is_none() && p.old_path != p.new_path)
                .count();
            let mut lines: Vec<String> = Vec::new();
            for p in &plan {
                match &p.error {
                    Some(error) => lines.push(format!("ERROR {}: {error}", p.old_path.display())),
                    None => {
                        if p.old_path != p.new_path {
                            lines.push(format!(
                                "{} -> {}",
                                p.old_path.display(),
                                p.new_path.display()
                            ));
                        }
                    }
                }
            }
            if movable == 0 {
                set_status(&w, "No files would move with this template.", true);
                return;
            }
            if let Ok(mut guard) = session.lock() {
                guard.pending_organize = plan;
            }
            w.set_organize_open(false);
            show_generic_preview(
                &w,
                "Organize library",
                &format!(
                    "{} file(s) would move under {} (audio + .lrc together; collisions block the file).",
                    movable,
                    root.display()
                ),
                lines,
                "Move files",
                "organize",
            );
        });
    }
    {
        let weak = window.as_weak();
        window.on_organize_close(move || {
            if let Some(w) = weak.upgrade() {
                w.set_organize_open(false);
            }
        });
    }

    // Generic preview confirm/cancel: dispatch on the preview kind. Batch
    // rename executes the stored plan; duplicates runs the resolver whose
    // dry-run plan the dialog just showed.
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let loader = Arc::clone(art_loader);
        let session = Arc::clone(&session);
        window.on_preview_confirm(move || {
            let Some(w) = weak.upgrade() else { return };
            let kind = w.get_preview_kind().to_string();
            w.set_preview_open(false);
            match kind.as_str() {
                "batch-rename" => {
                    let (plan, targets) = match session.lock() {
                        Ok(mut guard) => (
                            std::mem::take(&mut guard.pending_batch_rename),
                            guard.targets.clone(),
                        ),
                        Err(_) => return,
                    };
                    let mut updated_tracks: Vec<Track> = Vec::new();
                    let mut failures: Vec<String> = Vec::new();
                    let mut rename_pairs: Vec<(String, String)> = Vec::new();
                    let mut by_old_path: std::collections::HashMap<String, Track> =
                        Default::default();
                    for item in &plan {
                        if item.error.is_some() || item.new_path == item.old_path {
                            continue;
                        }
                        let stem = item
                            .new_path
                            .file_stem()
                            .map(|stem| stem.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        match rename_audio_file(&item.old_path, &stem) {
                            Ok(new_path) => {
                                if let Some(mut track) = targets.iter().find(|t| {
                                    Path::new(&t.audio_path) == item.old_path.as_path()
                                }).cloned() {
                                    track.audio_path = new_path.to_string_lossy().into_owned();
                                    track.lrc_path = new_path
                                        .with_extension("lrc")
                                        .to_string_lossy()
                                        .into_owned();
                                    if let Ok(db) = open_database() {
                                        let _ = db.rename_track_path(
                                            &item.old_path.to_string_lossy(),
                                            &track.audio_path,
                                            &track.lrc_path,
                                        );
                                    }
                                    invalidate_track_cover(&track.audio_path);
                                    by_old_path.insert(
                                        item.old_path.to_string_lossy().into_owned(),
                                        track.clone(),
                                    );
                                    rename_pairs.push((
                                        item.old_path.to_string_lossy().into_owned(),
                                        track.audio_path.clone(),
                                    ));
                                    updated_tracks.push(track);
                                }
                            }
                            Err(error) => failures.push(format!(
                                "{}: {error}",
                                file_name_of(&item.old_path.to_string_lossy())
                            )),
                        }
                    }
                    if !rename_pairs.is_empty() {
                        if let Some(root) = rename_undo_root() {
                            let _ = save_rename_undo(&root, &rename_pairs);
                        }
                    }
                    if !updated_tracks.is_empty() {
                        store_updated_tracks(&state, &updated_tracks);
                        if let Ok(mut guard) = session.lock() {
                            guard.targets = guard
                                .targets
                                .iter()
                                .map(|t| {
                                    by_old_path
                                        .get(&t.audio_path)
                                        .cloned()
                                        .unwrap_or_else(|| t.clone())
                                })
                                .collect();
                        }
                        lyrics_core::clear_folder_art_cache();
                        load_library_into_ui(&w, &state, &loader);
                    }
                    if failures.is_empty() {
                        set_status(
                            &w,
                            format!("Renamed {} file(s)! ✓", updated_tracks.len()),
                            false,
                        );
                    } else {
                        set_status(
                            &w,
                            format!(
                                "Renamed {} file(s). Failed: {}",
                                updated_tracks.len(),
                                failures.iter().take(2).cloned().collect::<Vec<_>>().join("; ")
                            ),
                            true,
                        );
                    }
                }
                "autotag-batch" => {
                    let pending = match session.lock() {
                        Ok(mut guard) => std::mem::take(&mut guard.pending_autotag),
                        Err(_) => return,
                    };
                    let track_by_path: std::collections::HashMap<String, Track> = state
                        .lock()
                        .map(|guard| {
                            guard
                                .all_tracks
                                .iter()
                                .map(|t| (t.audio_path.clone(), t.clone()))
                                .collect()
                        })
                        .unwrap_or_default();
                    let paths: Vec<String> =
                        pending.iter().map(|(path, _)| path.clone()).collect();
                    snapshot_paths(&paths, "autotag-musicbrainz");
                    let mut applied = 0usize;
                    let mut failures: Vec<String> = Vec::new();
                    for (path, found) in &pending {
                        let Some(track) = track_by_path.get(path.as_str()) else {
                            continue;
                        };
                        let result = (|| -> Result<Track, String> {
                            let mut tags = read_tags(path).map_err(|e| e.to_string())?;
                            if !found.title.is_empty() {
                                tags.title = found.title.clone();
                            }
                            if !found.artist.is_empty() {
                                tags.artist = found.artist.clone();
                            }
                            if !found.album.is_empty() {
                                tags.album = found.album.clone();
                            }
                            if !found.album_artist.is_empty() {
                                tags.album_artist = found.album_artist.clone();
                            }
                            if found.year.is_some() {
                                tags.year = found.year;
                            }
                            if found.track_number.is_some() {
                                tags.track_number = found.track_number;
                            }
                            if found.track_total.is_some() {
                                tags.track_total = found.track_total;
                            }
                            let track_id = if !found.recording_id.is_empty() {
                                found.recording_id.clone()
                            } else {
                                found.track_id.clone()
                            };
                            if !track_id.is_empty() {
                                tags.musicbrainz_track_id = track_id;
                            }
                            if !found.release_id.is_empty() {
                                tags.musicbrainz_release_id = found.release_id.clone();
                            }
                            if !found.artist_id.is_empty() {
                                tags.musicbrainz_artist_id = found.artist_id.clone();
                            }
                            if !found.album_artist_id.is_empty() {
                                tags.musicbrainz_album_artist_id =
                                    found.album_artist_id.clone();
                            }
                            write_tags(path, &tags, &CoverAction::Keep)
                                .map_err(|e| e.to_string())?;
                            persist_saved_tags(track, &tags)
                        })();
                        match result {
                            Ok(updated) => {
                                applied += 1;
                                store_updated_tracks(&state, std::slice::from_ref(&updated));
                            }
                            Err(error) => failures.push(format!("{}: {error}", file_name_of(path))),
                        }
                    }
                    if applied > 0 {
                        lyrics_core::clear_folder_art_cache();
                        load_library_into_ui(&w, &state, &loader);
                    }
                    w.set_lyrics_action_is_busy(false);
                    w.set_lyrics_action_sticky(false);
                    if failures.is_empty() {
                        w.set_lyrics_action_is_error(false);
                        w.set_lyrics_action_status(
                            format!(
                                "MusicBrainz tags applied to {applied} track(s)! ✓ (Undo Tags can revert)"
                            )
                            .into(),
                        );
                    } else {
                        w.set_lyrics_action_is_error(true);
                        w.set_lyrics_action_status(
                            format!(
                                "Applied {applied} track(s). Failed: {}",
                                failures.iter().take(2).cloned().collect::<Vec<_>>().join("; ")
                            )
                            .into(),
                        );
                    }
                }
                "acoustid-batch" => {
                    let pending = match session.lock() {
                        Ok(mut guard) => std::mem::take(&mut guard.pending_acoustid),
                        Err(_) => return,
                    };
                    let track_by_path: std::collections::HashMap<String, Track> = state
                        .lock()
                        .map(|guard| {
                            guard
                                .all_tracks
                                .iter()
                                .map(|t| (t.audio_path.clone(), t.clone()))
                                .collect()
                        })
                        .unwrap_or_default();
                    let paths: Vec<String> =
                        pending.iter().map(|(path, _)| path.clone()).collect();
                    snapshot_paths(&paths, "acoustid-identify");
                    let mut applied = 0usize;
                    let mut failures: Vec<String> = Vec::new();
                    for (path, found) in &pending {
                        let Some(track) = track_by_path.get(path.as_str()) else {
                            continue;
                        };
                        let result = (|| -> Result<Track, String> {
                            let mut tags = read_tags(path).map_err(|e| e.to_string())?;
                            if !found.title.is_empty() {
                                tags.title = found.title.clone();
                            }
                            if !found.artist.is_empty() {
                                tags.artist = found.artist.clone();
                            }
                            if !found.album.is_empty() {
                                tags.album = found.album.clone();
                            }
                            if found.year.is_some() {
                                tags.year = found.year;
                            }
                            if found.track_number.is_some() {
                                tags.track_number = found.track_number;
                            }
                            if found.track_total.is_some() {
                                tags.track_total = found.track_total;
                            }
                            let track_id = if !found.recording_id.is_empty() {
                                found.recording_id.clone()
                            } else {
                                found.track_id.clone()
                            };
                            if !track_id.is_empty() {
                                tags.musicbrainz_track_id = track_id;
                            }
                            if !found.release_id.is_empty() {
                                tags.musicbrainz_release_id = found.release_id.clone();
                            }
                            if !found.artist_id.is_empty() {
                                tags.musicbrainz_artist_id = found.artist_id.clone();
                            }
                            if !found.acoustid_id.is_empty() {
                                tags.acoustid_id = found.acoustid_id.clone();
                            }
                            write_tags(path, &tags, &CoverAction::Keep)
                                .map_err(|e| e.to_string())?;
                            persist_saved_tags(track, &tags)
                        })();
                        match result {
                            Ok(updated) => {
                                applied += 1;
                                store_updated_tracks(&state, std::slice::from_ref(&updated));
                            }
                            Err(error) => failures.push(format!("{}: {error}", file_name_of(path))),
                        }
                    }
                    if applied > 0 {
                        lyrics_core::clear_folder_art_cache();
                        load_library_into_ui(&w, &state, &loader);
                    }
                    w.set_lyrics_action_is_busy(false);
                    w.set_lyrics_action_sticky(false);
                    if failures.is_empty() {
                        w.set_lyrics_action_is_error(false);
                        w.set_lyrics_action_status(
                            format!(
                                "AcoustID tags applied to {applied} track(s)! ✓ (Undo Tags can revert)"
                            )
                            .into(),
                        );
                    } else {
                        w.set_lyrics_action_is_error(true);
                        w.set_lyrics_action_status(
                            format!(
                                "Applied {applied} track(s). Failed: {}",
                                failures.iter().take(2).cloned().collect::<Vec<_>>().join("; ")
                            )
                            .into(),
                        );
                    }
                }
                "release-tag" => {
                    let pending = match session.lock() {
                        Ok(mut guard) => std::mem::take(&mut guard.pending_release),
                        Err(_) => return,
                    };
                    let track_by_path: std::collections::HashMap<String, Track> = state
                        .lock()
                        .map(|guard| {
                            guard
                                .all_tracks
                                .iter()
                                .map(|t| (t.audio_path.clone(), t.clone()))
                                .collect()
                        })
                        .unwrap_or_default();
                    let paths: Vec<String> =
                        pending.iter().map(|(path, _)| path.clone()).collect();
                    snapshot_paths(&paths, "release-tag");
                    let mut applied = 0usize;
                    let mut failures: Vec<String> = Vec::new();
                    for (path, patch) in &pending {
                        let Some(track) = track_by_path.get(path.as_str()) else {
                            continue;
                        };
                        let result = write_tags_patch(path, patch, &CoverAction::Keep)
                            .map_err(|e| e.to_string())
                            .and_then(|tags| persist_saved_tags(track, &tags));
                        match result {
                            Ok(updated) => {
                                applied += 1;
                                store_updated_tracks(&state, std::slice::from_ref(&updated));
                            }
                            Err(error) => {
                                failures.push(format!("{}: {error}", file_name_of(path)))
                            }
                        }
                    }
                    if applied > 0 {
                        lyrics_core::clear_folder_art_cache();
                        load_library_into_ui(&w, &state, &loader);
                    }
                    w.set_lyrics_action_is_busy(false);
                    w.set_lyrics_action_sticky(false);
                    if failures.is_empty() {
                        w.set_lyrics_action_is_error(false);
                        w.set_lyrics_action_status(
                            format!("Release tags applied to {applied} track(s)! ✓ (Undo Tags can revert)")
                                .into(),
                        );
                    } else {
                        w.set_lyrics_action_is_error(true);
                        w.set_lyrics_action_status(
                            format!(
                                "Applied {applied} track(s). Failed: {}",
                                failures.iter().take(2).cloned().collect::<Vec<_>>().join("; ")
                            )
                            .into(),
                        );
                    }
                }
                "replaygain-write" => {
                    let pending = match session.lock() {
                        Ok(mut guard) => std::mem::take(&mut guard.pending_replaygain),
                        Err(_) => return,
                    };
                    let paths: Vec<String> =
                        pending.iter().map(|(path, _, _)| path.clone()).collect();
                    snapshot_paths(&paths, "replaygain-write");
                    let undo_ref = tag_undo_root()
                        .and_then(|root| latest_tag_snapshot(&root))
                        .and_then(|dir| {
                            dir.file_name()
                                .map(|name| name.to_string_lossy().into_owned())
                        });
                    let mut written = 0usize;
                    let mut failures: Vec<String> = Vec::new();
                    if let Ok(db) = open_database() {
                        for (path, lufs, values) in &pending {
                            match write_replay_gain(path, values) {
                                Ok(()) => {
                                    written += 1;
                                    let _ = db.set_track_loudness(path, *lufs);
                                    let _ = db.add_history_detailed(
                                        path,
                                        "replaygain-write",
                                        None,
                                        &format!(
                                            "track {:+.2} dB, album {:+.2} dB",
                                            values.track_gain_db.unwrap_or(0.0),
                                            values.album_gain_db.unwrap_or(0.0)
                                        ),
                                        None,
                                        undo_ref.as_deref(),
                                    );
                                }
                                Err(error) => {
                                    failures.push(format!("{}: {error}", file_name_of(path)))
                                }
                            }
                        }
                    }
                    if written > 0 {
                        load_library_into_ui(&w, &state, &loader);
                        if let Ok(guard) = session.lock() {
                            if let Some(first) = guard.targets.first() {
                                if let Ok(values) = read_replay_gain(&first.audio_path) {
                                    w.set_tag_editor_replaygain_info(
                                        replaygain_info_text(&values).into(),
                                    );
                                }
                            }
                        }
                    }
                    w.set_lyrics_action_is_busy(false);
                    w.set_lyrics_action_sticky(false);
                    if failures.is_empty() {
                        w.set_lyrics_action_is_error(false);
                        w.set_lyrics_action_status(
                            format!("ReplayGain tags written to {written} file(s)! ✓")
                                .into(),
                        );
                    } else {
                        w.set_lyrics_action_is_error(true);
                        w.set_lyrics_action_status(
                            format!(
                                "Wrote {written} file(s). Failed: {}",
                                failures.iter().take(2).cloned().collect::<Vec<_>>().join("; ")
                            )
                            .into(),
                        );
                    }
                }
                "organize" => {
                    let plan = match session.lock() {
                        Ok(mut guard) => std::mem::take(&mut guard.pending_organize),
                        Err(_) => return,
                    };
                    let (moved, failures) = apply_organize_plan(&plan);
                    let mut undo_ref: Option<String> = None;
                    if !moved.is_empty() {
                        if let Some(root) = rename_undo_root() {
                            if let Ok(dir) = save_rename_undo(&root, &moved) {
                                undo_ref = dir
                                    .file_name()
                                    .map(|name| name.to_string_lossy().into_owned());
                            }
                        }
                    }
                    let mut updated_tracks: Vec<Track> = Vec::new();
                    if let Ok(db) = open_database() {
                        for (old, new) in &moved {
                            let new_lrc = Path::new(new).with_extension("lrc");
                            let _ = db.rename_track_path(
                                old,
                                new,
                                &new_lrc.to_string_lossy(),
                            );
                            let _ = db.add_history_detailed(
                                new,
                                "organize",
                                None,
                                &format!("{old} -> {new}"),
                                None,
                                undo_ref.as_deref(),
                            );
                        }
                    }
                    if let Ok(mut guard) = state.lock() {
                        for track in guard.all_tracks.iter_mut() {
                            if let Some((_, new)) =
                                moved.iter().find(|(old, _)| old == &track.audio_path)
                            {
                                track.audio_path = new.clone();
                                track.lrc_path =
                                    Path::new(new).with_extension("lrc").to_string_lossy().into_owned();
                                updated_tracks.push(track.clone());
                            }
                        }
                    }
                    if !updated_tracks.is_empty() {
                        lyrics_core::clear_folder_art_cache();
                        load_library_into_ui(&w, &state, &loader);
                    }
                    w.set_lyrics_action_is_busy(false);
                    w.set_lyrics_action_sticky(false);
                    if failures.is_empty() {
                        w.set_lyrics_action_is_error(false);
                        w.set_lyrics_action_status(
                            format!("Organized {} file(s)! ✓ (Undo Rename can revert)", moved.len())
                                .into(),
                        );
                    } else {
                        w.set_lyrics_action_is_error(true);
                        w.set_lyrics_action_status(
                            format!(
                                "Moved {} file(s). Failed: {}",
                                moved.len(),
                                failures.iter().take(2).cloned().collect::<Vec<_>>().join("; ")
                            )
                            .into(),
                        );
                    }
                }
                "tag-health" => {
                    let issues = match state.lock() {
                        Ok(mut guard) => std::mem::take(&mut guard.pending_tag_health),
                        Err(_) => return,
                    };
                    let track_by_path: std::collections::HashMap<String, Track> = state
                        .lock()
                        .map(|guard| {
                            guard
                                .all_tracks
                                .iter()
                                .map(|t| (t.audio_path.clone(), t.clone()))
                                .collect()
                        })
                        .unwrap_or_default();
                    let mut affected: Vec<String> = Vec::new();
                    for issue in issues.iter().filter(|issue| issue.is_safe) {
                        if !affected.contains(&issue.audio_path) {
                            affected.push(issue.audio_path.clone());
                        }
                    }
                    snapshot_paths(&affected, "tag-health fixes");
                    let undo_ref = tag_undo_root()
                        .and_then(|root| latest_tag_snapshot(&root))
                        .and_then(|dir| {
                            dir.file_name()
                                .map(|name| name.to_string_lossy().into_owned())
                        });
                    let settings = lyrics_core::load_settings().ok();
                    let db = open_database().ok();
                    let mut applied = 0usize;
                    let mut failures: Vec<String> = Vec::new();
                    for issue in issues.iter().filter(|issue| issue.is_safe) {
                        let path = Path::new(&issue.audio_path);
                        let attempt: Result<(), String> = match issue.category {
                            lyrics_core::TagHealthCategory::OversizedCover => {
                                optimize_embedded_cover(path, 1000, 85).map(|_| ())
                            }
                            lyrics_core::TagHealthCategory::MissingLoudness => {
                                match measure_loudness_detailed(path) {
                                    Ok(measurement) => {
                                        if let Some(db) = &db {
                                            let _ = db.set_track_loudness(
                                                &issue.audio_path,
                                                measurement.integrated_lufs,
                                            );
                                        }
                                        if settings
                                            .as_ref()
                                            .map(|s| s.write_replaygain_tags)
                                            .unwrap_or(false)
                                        {
                                            write_replay_gain(
                                                path,
                                                &ReplayGainValues {
                                                    track_gain_db: Some(
                                                        -14.0 - measurement.integrated_lufs,
                                                    ),
                                                    track_peak: Some(measurement.peak_linear),
                                                    album_gain_db: None,
                                                    album_peak: None,
                                                },
                                            )
                                            .map_err(|e| e.to_string())
                                        } else {
                                            Ok(())
                                        }
                                    }
                                    Err(error) => Err(error),
                                }
                            }
                            _ => match &issue.suggested_patch {
                                Some(patch) => {
                                    lyrics_core::apply_tag_health_patch(path, patch).map(
                                        |()| {
                                            if let Some(track) =
                                                track_by_path.get(issue.audio_path.as_str())
                                            {
                                                if let Ok(tags) = read_tags(path) {
                                                    if let Ok(updated) =
                                                        persist_saved_tags(track, &tags)
                                                    {
                                                        store_updated_tracks(
                                                            &state,
                                                            std::slice::from_ref(&updated),
                                                        );
                                                    }
                                                }
                                            }
                                        },
                                    )
                                }
                                None => Ok(()),
                            },
                        };
                        match attempt {
                            Ok(()) => {
                                applied += 1;
                                if let Some(db) = &db {
                                    let _ = db.add_history_detailed(
                                        &issue.audio_path,
                                        "tag-health-fix",
                                        None,
                                        &format!(
                                            "{} ({})",
                                            issue.category.as_str(),
                                            issue.field
                                        ),
                                        None,
                                        undo_ref.as_deref(),
                                    );
                                }
                            }
                            Err(error) => {
                                failures.push(format!("{}: {error}", file_name_of(&issue.audio_path)))
                            }
                        }
                    }
                    if applied > 0 {
                        lyrics_core::clear_folder_art_cache();
                        load_library_into_ui(&w, &state, &loader);
                    }
                    w.set_lyrics_action_is_busy(false);
                    w.set_lyrics_action_sticky(false);
                    if failures.is_empty() {
                        w.set_lyrics_action_is_error(false);
                        w.set_lyrics_action_status(
                            format!("Tag health: applied {applied} safe fix(es)! ✓")
                                .into(),
                        );
                    } else {
                        w.set_lyrics_action_is_error(true);
                        w.set_lyrics_action_status(
                            format!(
                                "Applied {applied} fix(es). Failed: {}",
                                failures.iter().take(2).cloned().collect::<Vec<_>>().join("; ")
                            )
                            .into(),
                        );
                    }
                }
                "duplicates" => {
                    w.set_lyrics_action_is_busy(true);
                    w.set_lyrics_action_is_error(false);
                    w.set_lyrics_action_sticky(false);
                    w.set_lyrics_action_status("Resolving duplicates…".into());
                    let weak2 = w.as_weak();
                    let state2 = Arc::clone(&state);
                    let loader2 = Arc::clone(&loader);
                    std::thread::spawn(move || {
                        let result = (|| -> Result<(usize, usize), String> {
                            let db = open_database()?;
                            let resolutions = db
                                .resolve_duplicates(false, None)
                                .map_err(|e| e.to_string())?;
                            let title_moved: usize =
                                resolutions.iter().map(|r| r.moved.len()).sum();
                            // Content pass: fingerprint-identical audio that
                            // remains in the library after the title pass.
                            let remaining: std::collections::HashSet<String> = db
                                .tracks()
                                .map(|tracks| {
                                    tracks
                                        .iter()
                                        .map(|t| t.audio_path.clone())
                                        .collect()
                                })
                                .unwrap_or_default();
                            let fingerprints = db.fingerprint_map().unwrap_or_default();
                            let records: Vec<(String, String, u32)> = fingerprints
                                .values()
                                .filter(|record| {
                                    !record.fingerprint.is_empty()
                                        && remaining.contains(&record.audio_path)
                                })
                                .map(|record| {
                                    (
                                        record.audio_path.clone(),
                                        record.fingerprint.clone(),
                                        record.duration_secs,
                                    )
                                })
                                .collect();
                            let groups = content_duplicate_groups(&records, 0.9);
                            let extras: Vec<String> = groups
                                .iter()
                                .flat_map(|group| group.extras.clone())
                                .collect();
                            let content_moved = if extras.is_empty() {
                                0
                            } else {
                                db.resolve_content_duplicates(&extras, false)
                                    .map(|moved| moved.len())
                                    .unwrap_or(0)
                            };
                            Ok((title_moved, content_moved))
                        })();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(w) = weak2.upgrade() {
                                load_library_into_ui(&w, &state2, &loader2);
                                w.set_lyrics_action_is_busy(false);
                                match result {
                                    Ok((title_moved, content_moved)) => {
                                        w.set_lyrics_action_is_error(false);
                                        w.set_lyrics_action_status(
                                            format!(
                                                "Moved {title_moved} duplicate file(s) into _Duplicates folders{}",
                                                if content_moved > 0 {
                                                    format!(
                                                        " ({content_moved} by fingerprint match)"
                                                    )
                                                } else {
                                                    String::new()
                                                }
                                            )
                                            .into(),
                                        );
                                    }
                                    Err(error) => {
                                        w.set_lyrics_action_is_error(true);
                                        w.set_lyrics_action_status(
                                            format!("Duplicate resolve failed: {error}").into(),
                                        );
                                    }
                                }
                            }
                        });
                    });
                }
                _ => {}
            }
            w.set_preview_kind("".into());
        });
    }
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_preview_cancel(move || {
            if let Some(w) = weak.upgrade() {
                w.set_preview_open(false);
                w.set_preview_kind("".into());
            }
            if let Ok(mut guard) = session.lock() {
                guard.pending_batch_rename.clear();
                guard.pending_acoustid.clear();
                guard.pending_autotag.clear();
                guard.pending_replaygain.clear();
                guard.pending_release.clear();
                guard.pending_organize.clear();
            }
        });
    }

    // `--edit-tags <file>` hands the path over through AppState because the
    // launch import that puts the file in the library runs on a worker
    // thread. Polling it here keeps this wiring free of scan internals;
    // the first poll that finds the path opens the editor (from the
    // library row when the import landed, from the file itself otherwise).
    let timer = Timer::default();
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let loader = Arc::clone(art_loader);
        let session = Arc::clone(&session);
        timer.start(TimerMode::Repeated, Duration::from_millis(200), move || {
            let Some(w) = weak.upgrade() else { return };
            let pending = state
                .lock()
                .ok()
                .and_then(|mut guard| guard.pending_tag_path.take());
            let Some(path) = pending else { return };
            let track = state
                .lock()
                .ok()
                .and_then(|guard| track_at_path(&guard, &path))
                .unwrap_or_else(|| synthetic_track(&path));
            open_tag_editor_for_track(&w, track, &loader, &session);
        });
    }
    timer
}
