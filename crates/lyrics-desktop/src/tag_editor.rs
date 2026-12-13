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
    fetch_cover_art, format_number_pair, format_size, parse_filename, parse_number_pair,
    parse_year, read_cover_image, read_tags, rename_audio_file, render_filename_template,
    write_tags, write_tags_patch, AudioTags, CoverAction, LyricsStatus, TagPatch, Track,
    TrackMetadata,
};
use slint::{ComponentHandle, SharedString, Timer, TimerMode};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Default)]
pub(crate) struct TagEditorSession {
    /// One track in single mode, many in batch mode.
    pub(crate) targets: Vec<Track>,
    pub(crate) batch: bool,
    pub(crate) cover_action: CoverAction,
    /// Field names the user edited (batch mode: only these are applied).
    pub(crate) edited_fields: HashSet<String>,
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
    Ok(patch)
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
    }

    window.set_tag_editor_batch_mode(false);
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
    }

    window.set_tag_editor_batch_mode(true);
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
    }
    w.set_tag_editor_is_dirty(false);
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
        }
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
