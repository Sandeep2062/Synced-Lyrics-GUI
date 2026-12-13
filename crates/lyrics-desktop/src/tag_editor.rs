//! Mp3tag-style audio-tag editor.
//!
//! One file at a time: every field on screen is exactly what saving writes,
//! an emptied field clears its tag, and the cover can be replaced or
//! removed. Saving goes through `lyrics_core::write_tags` (Lofty), then the
//! library row, the database and the cached row cover are refreshed so the
//! list never shows the pre-edit values.

use crate::art_loader::{decode_cover_rgb, track_cover_now, ArtLoader};
use crate::library_model::{
    format_time, invalidate_track_cover, load_library_into_ui, open_database, same_audio_path,
    AppState,
};
use crate::playback::RodioAudioEngine;
use crate::MainWindow;
use lyrics_core::{
    format_number_pair, format_size, parse_filename, parse_number_pair, parse_year,
    read_cover_image, read_tags, write_tags, AudioTags, CoverAction, LyricsStatus, Track,
    TrackMetadata,
};
use slint::{ComponentHandle, SharedString, Timer, TimerMode};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Default)]
pub(crate) struct TagEditorSession {
    pub(crate) target: Option<Track>,
    pub(crate) cover_action: CoverAction,
}

fn file_name_of(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string())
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

pub(crate) fn open_tag_editor_for_track(
    window: &MainWindow,
    track: Track,
    art_loader: &Arc<ArtLoader>,
    session: &Arc<Mutex<TagEditorSession>>,
) {
    let (tags, read_error) = match read_tags(&track.audio_path) {
        Ok(tags) => (tags, None),
        Err(error) => {
            // Opening the editor must not fail just because the tag read
            // did: the scanner's artist/title/album are the honest values
            // to show, and saving will create a fresh tag.
            let fallback = AudioTags {
                artist: track.artist.clone(),
                title: track.title.clone(),
                album: track.album.clone(),
                ..Default::default()
            };
            (fallback, Some(error.to_string()))
        }
    };

    if let Ok(mut s) = session.lock() {
        s.target = Some(track.clone());
        s.cover_action = CoverAction::Keep;
    }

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
        Some(error) => {
            window.set_tag_editor_status_is_error(true);
            window.set_tag_editor_status_message(format!("Could not read tags: {error}").into());
        }
        None => {
            window.set_tag_editor_status_is_error(false);
            window.set_tag_editor_status_message(SharedString::new());
        }
    }
    window.set_tag_editor_open(true);
}

fn track_at_path(state: &AppState, path: &str) -> Option<Track> {
    state
        .all_tracks
        .iter()
        .find(|track| same_audio_path(&track.audio_path, path))
        .cloned()
}

pub(crate) fn wire_tag_editor(
    window: &MainWindow,
    state: &Arc<Mutex<AppState>>,
    audio: &Arc<Mutex<RodioAudioEngine>>,
    art_loader: &Arc<ArtLoader>,
) -> Timer {
    let session = Arc::new(Mutex::new(TagEditorSession::default()));

    // Open by row index (track list, context menu, tag button).
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let loader = Arc::clone(art_loader);
        let session = Arc::clone(&session);
        window.on_edit_tags_for_track(move |row_idx| {
            let Some(w) = weak.upgrade() else { return };
            let track = state.lock().ok().and_then(|guard| {
                guard
                    .filtered_tracks
                    .get(row_idx as usize)
                    .and_then(|&idx| guard.all_tracks.get(idx))
                    .cloned()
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
                    s.target = None;
                    s.cover_action = CoverAction::Keep;
                }
            }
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
                    w.set_tag_editor_status_is_error(false);
                    w.set_tag_editor_status_message(SharedString::new());
                }
                Err(error) => {
                    w.set_tag_editor_status_is_error(true);
                    w.set_tag_editor_status_message(error.into());
                }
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

    // Save: validate the numeric fields first so a typo like "7th" never
    // writes a half-parsed tag set.
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let loader = Arc::clone(art_loader);
        let session = Arc::clone(&session);
        window.on_tag_editor_save(move || {
            let Some(w) = weak.upgrade() else { return };
            let (target, cover_action) = match session.lock() {
                Ok(guard) => (guard.target.clone(), guard.cover_action.clone()),
                Err(_) => return,
            };
            let Some(target) = target else {
                w.set_tag_editor_status_is_error(true);
                w.set_tag_editor_status_message("No file loaded to save.".into());
                return;
            };

            let year = match parse_year(w.get_tag_editor_year().as_str()) {
                Ok(year) => year,
                Err(error) => {
                    w.set_tag_editor_status_is_error(true);
                    w.set_tag_editor_status_message(error.into());
                    return;
                }
            };
            let (track_number, track_total) =
                match parse_number_pair(w.get_tag_editor_track().as_str()) {
                    Ok(pair) => pair,
                    Err(error) => {
                        w.set_tag_editor_status_is_error(true);
                        w.set_tag_editor_status_message(error.into());
                        return;
                    }
                };
            let (disc_number, disc_total) =
                match parse_number_pair(w.get_tag_editor_disc().as_str()) {
                    Ok(pair) => pair,
                    Err(error) => {
                        w.set_tag_editor_status_is_error(true);
                        w.set_tag_editor_status_message(error.into());
                        return;
                    }
                };

            let tags = AudioTags {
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
            };

            if let Err(error) = write_tags(&target.audio_path, &tags, &cover_action) {
                w.set_tag_editor_status_is_error(true);
                w.set_tag_editor_status_message(format!("Save error: {error}").into());
                return;
            }

            let (artist, title, album) = display_values(&target.audio_path, &tags);
            let mut updated = target.clone();
            updated.artist = artist.clone();
            updated.title = title.clone();
            updated.album = album.clone();
            updated.mtime = std::fs::metadata(&target.audio_path)
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|age| age.as_secs_f64());

            // Persist the row and the genre/year metadata. The metadata row
            // is read-modify-write so fields the editor does not own
            // (word timings, loudness) keep their scanned values.
            let db_result = (|| -> Result<(), String> {
                let db = open_database()?;
                db.upsert_tracks(std::slice::from_ref(&updated))
                    .map_err(|e| e.to_string())?;
                let mut metadata = db
                    .track_metadata_map()
                    .map_err(|e| e.to_string())?
                    .remove(&updated.audio_path)
                    .unwrap_or_default();
                metadata.audio_path = updated.audio_path.clone();
                metadata.genre =
                    (!tags.genre.trim().is_empty()).then(|| tags.genre.trim().to_string());
                metadata.year = tags.year.map(|year| year as i32);
                metadata.file_size_bytes =
                    std::fs::metadata(&updated.audio_path).map(|m| m.len()).ok();
                db.upsert_track_metadata(&[TrackMetadata {
                    has_word_timings: metadata.has_word_timings,
                    loudness_lufs: metadata.loudness_lufs,
                    ..metadata
                }])
                .map_err(|e| e.to_string())?;
                let _ =
                    db.add_history(&updated.audio_path, "edit-tags", None, "Updated audio tags");
                Ok(())
            })();
            if let Err(error) = db_result {
                w.set_tag_editor_status_is_error(true);
                w.set_tag_editor_status_message(
                    format!("Tags saved to the file, but the library update failed: {error}")
                        .into(),
                );
                return;
            }

            if let Ok(mut guard) = state.lock() {
                if let Some(stored) = guard
                    .all_tracks
                    .iter_mut()
                    .find(|track| track.audio_path == updated.audio_path)
                {
                    *stored = updated.clone();
                } else {
                    guard.all_tracks.push(updated.clone());
                }
            }
            if let Ok(mut s) = session.lock() {
                s.target = Some(updated.clone());
                s.cover_action = CoverAction::Keep;
            }

            // The row model reuses previously decoded covers by path, so
            // the edited track's tile must be dropped or the old artwork
            // would outlive the save. The file's new mtime makes every
            // stamp-keyed cache miss on its own.
            invalidate_track_cover(&updated.audio_path);
            lyrics_core::clear_folder_art_cache();
            load_library_into_ui(&w, &state, &loader);
            if w.get_playing_path().as_str() == updated.audio_path.as_str() {
                w.set_track_title(title.clone().into());
                w.set_track_subtitle(format!("{artist} — {album}").into());
                w.set_track_album(album.clone().into());
            }

            // Refresh the cover info line from what is actually embedded
            // now (a replaced or removed cover changes it).
            if let Ok(saved) = read_tags(&updated.audio_path) {
                w.set_tag_editor_cover_info(
                    saved
                        .cover
                        .as_ref()
                        .map(|cover| cover.display_text())
                        .unwrap_or_else(|| "No cover art".to_string())
                        .into(),
                );
                let image = track_cover_now(&updated, &loader);
                w.set_tag_editor_has_cover(image.is_some() || saved.cover.is_some());
                if let Some(image) = image {
                    w.set_tag_editor_cover(image);
                }
                w.set_tag_editor_file_info(file_info_text(&updated).into());
            }
            w.set_tag_editor_is_dirty(false);
            w.set_tag_editor_status_is_error(false);
            w.set_tag_editor_status_message("Saved successfully! ✓".into());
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
