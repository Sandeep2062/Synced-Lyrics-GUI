//! Dedicated LRCGET-style lyrics editor.
//!
//! Provides interactive editing of plain and synced lyrics:
//! - Plain text mode: line-by-line list with line numbers + raw text view.
//! - Synced mode: line-by-line timing adjustments, real-time sync with playback,
//!   nudge back/forward, and global time offset shifting.
//! - Saves atomically with backup and immediately updates the app.

use crate::art_loader::ArtLoader;
use crate::library_model::{load_library_into_ui, open_database, AppState};
use crate::playback::RodioAudioEngine;
use crate::{EditorPlainLine, EditorSyncedLine, MainWindow};
use lyrics_core::{is_synced, load_settings, parse_lines, AudioEngine, LrcLine, Track};
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Default)]
pub(crate) struct EditorSession {
    pub(crate) target: Option<Track>,
    pub(crate) lines: Vec<LrcLine>,
    pub(crate) plain_text: String,
    pub(crate) plain_lines: Vec<String>,
    /// The plain view was edited since the last conversion, so switching to
    /// Synced has to rebuild the timed lines from `plain_text`.
    pub(crate) plain_edited: bool,
    /// The timed lines were edited, so switching to Plain has to rebuild
    /// `plain_text` from `lines`.
    pub(crate) synced_edited: bool,
    /// Audition player for the edited track. The editor must not drive the main
    /// player: it can be editing a song that is not the one playing.
    pub(crate) engine: Option<RodioAudioEngine>,
    /// The main player was playing when the audition took the speakers over.
    pub(crate) main_was_playing: bool,
}

fn format_lrc_timestamp(seconds: f64) -> String {
    let s = seconds.max(0.0);
    // Round to centiseconds first so arithmetic drift ("1.9999999") cannot turn
    // into an off-by-one timestamp in the file.
    let centis = (s * 100.0).round() / 100.0;
    let mins = (centis / 60.0).floor() as u64;
    let rem_secs = centis - mins as f64 * 60.0;
    format!("[{:02}:{:05.2}]", mins, rem_secs)
}

fn format_lrc_pill(seconds: f64) -> String {
    let s = seconds.max(0.0);
    let mins = (s / 60.0).floor() as u64;
    let rem_secs = s % 60.0;
    format!("{:02}:{:05.2}", mins, rem_secs)
}

/// Strip non-printable, control, or private-use area Unicode characters that appear
/// in metadata/tags and cause missing glyph boxes (like 󰀀).
fn sanitize_clean_text(s: &str) -> String {
    s.chars()
        .filter(|c| {
            !c.is_control()
                && !('\u{E000}'..='\u{F8FF}').contains(c)
                && !('\u{F0000}'..='\u{FFFFD}').contains(c)
                && !('\u{100000}'..='\u{10FFFD}').contains(c)
                && *c != '\u{FFFD}'
        })
        .collect::<String>()
        .trim()
        .to_string()
}

fn lines_to_ui(lines: &[LrcLine]) -> Vec<EditorSyncedLine> {
    lines
        .iter()
        .enumerate()
        .map(|(i, l)| EditorSyncedLine {
            line_number: (i + 1) as i32,
            timestamp: l.timestamp_seconds as f32,
            timestamp_str: format_lrc_pill(l.timestamp_seconds).into(),
            text: l.text.clone().into(),
        })
        .collect()
}

/// Splits plain lyrics into one entry per line, keeping trailing empty lines.
///
/// `str::lines()` drops the final empty line, which made "+ Add Line" append a
/// row that the list never rendered (and made every index-based edit disagree
/// with the text). `split('\n')` keeps the 1:1 mapping the editor relies on.
pub(crate) fn split_plain_lines(text: &str) -> Vec<String> {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    if normalized.is_empty() {
        return Vec::new();
    }
    normalized
        .split('\n')
        .map(|line| line.to_string())
        .collect()
}

fn text_to_plain_lines(text: &str) -> Vec<EditorPlainLine> {
    split_plain_lines(text)
        .into_iter()
        .enumerate()
        .map(|(i, line)| EditorPlainLine {
            line_number: (i + 1) as i32,
            text: line.into(),
        })
        .collect()
}

/// Builds timed lines from the plain text, keeping the timestamps of the lines
/// that already exist and advancing by one interval for every added line.
fn lines_from_plain_text(plain_lines: &[String], existing: &[LrcLine]) -> Vec<LrcLine> {
    const INTERVAL_SECONDS: f64 = 3.0;
    let texts: Vec<&str> = plain_lines
        .iter()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .collect();
    let mut lines: Vec<LrcLine> = Vec::new();
    for (index, text) in texts.iter().enumerate() {
        let timestamp_seconds = match existing.get(index) {
            Some(line) => line.timestamp_seconds,
            None => existing
                .last()
                .map_or(INTERVAL_SECONDS * index as f64, |last| {
                    // Added lines continue after the last existing one, never
                    // before it, so the built list stays chronological.
                    let extra = (index + 1 - existing.len()) as f64;
                    (last.timestamp_seconds + INTERVAL_SECONDS * extra).max(last.timestamp_seconds)
                }),
        };
        lines.push(LrcLine {
            timestamp_seconds,
            text: text.to_string(),
            words: Vec::new(),
        });
    }
    lines
}

/// Rebuilds every plain-view mirror (`plain_text` and `plain_lines`) from the
/// timed lines so both views always show the same lyrics.
fn plain_from_lines(lines: &[LrcLine]) -> (String, Vec<String>) {
    let text = lines
        .iter()
        .map(|line| line.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let plain_lines = split_plain_lines(&text);
    (text, plain_lines)
}

/// Picks the last line whose timestamp is at or before `position`.
///
/// Timestamps can be temporarily out of order while editing (a line is nudged
/// past its neighbours), so this scans everything instead of stopping at the
/// first line that is in the future.
fn active_line_for_position(lines: &[EditorSyncedLine], position: f64) -> i32 {
    let mut best = -1;
    let mut best_timestamp = f64::NEG_INFINITY;
    for (i, line) in lines.iter().enumerate() {
        let timestamp = line.timestamp as f64;
        if timestamp <= position && timestamp >= best_timestamp {
            best = i as i32;
            best_timestamp = timestamp;
        }
    }
    best
}

/// Gives the main player its speakers back after an audition or a failed start.
fn resume_main(audio: &Arc<Mutex<RodioAudioEngine>>) {
    if let Ok(engine) = audio.lock() {
        if let Some(sink) = engine.sink.as_ref() {
            if sink.is_paused() {
                sink.play();
            }
        }
    }
}

/// Lyrics text the way the player shows it: sidecar `.lrc` (or same-stem
/// `.txt`) first, embedded tag lyrics when no sidecar file exists. Reading
/// by bytes + lossy UTF-8 keeps non-UTF-8 sidecars from opening blank.
/// Returns the text plus the first non-NotFound read error, if any.
fn resolve_editor_contents(track: &Track) -> (String, Option<String>) {
    let mut first_error: Option<String> = None;
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if !track.lrc_path.trim().is_empty() {
        candidates.push(std::path::PathBuf::from(&track.lrc_path));
    }
    let audio = std::path::Path::new(&track.audio_path);
    candidates.push(audio.with_extension("lrc"));
    candidates.push(audio.with_extension("txt"));
    for candidate in candidates {
        match std::fs::read(&candidate) {
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes).into_owned();
                if !text.trim().is_empty() {
                    return (text, None);
                }
            }
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                if first_error.is_none() {
                    first_error = Some(format!("{}: {e}", candidate.display()));
                }
            }
            Err(_) => {}
        }
    }
    match lyrics_core::embedded_lyrics(audio) {
        Some(text) if !text.trim().is_empty() => (text, None),
        _ => (String::new(), first_error),
    }
}

pub(crate) fn open_editor_for_track(
    window: &MainWindow,
    track: Track,
    audio: &Arc<Mutex<RodioAudioEngine>>,
    session: &Arc<Mutex<EditorSession>>,
) {
    let (raw_lyrics, read_error) = resolve_editor_contents(&track);
    let has_sync = is_synced(&raw_lyrics);
    let parsed_lines = if has_sync {
        parse_lines(&raw_lyrics)
    } else {
        Vec::new()
    };

    let plain = if has_sync {
        parsed_lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        raw_lyrics.clone()
    };

    let plain_lines_vec = split_plain_lines(&plain);

    let duration = if let Ok(engine) = audio.lock() {
        let same_track = engine.current_path.as_deref() == Some(track.audio_path.as_str());
        if same_track {
            engine.duration.or(track.duration_seconds).unwrap_or(0.0)
        } else {
            track.duration_seconds.unwrap_or(0.0)
        }
    } else {
        track.duration_seconds.unwrap_or(0.0)
    };

    if let Ok(mut s) = session.lock() {
        // A previous audition must never keep playing under the new editor.
        s.engine = None;
        s.main_was_playing = false;
        s.target = Some(track.clone());
        s.lines = parsed_lines.clone();
        s.plain_text = plain.clone();
        s.plain_lines = plain_lines_vec;
        s.plain_edited = false;
        s.synced_edited = false;
    }

    let clean_title = sanitize_clean_text(&track.title);
    let clean_artist = sanitize_clean_text(&track.artist);

    window.set_editor_track_title(clean_title.into());
    window.set_editor_track_artist(clean_artist.into());
    window.set_editor_audio_path(track.audio_path.clone().into());
    window.set_editor_mode(if has_sync { 1 } else { 0 });
    window.set_editor_plain_text(plain.clone().into());
    window.set_editor_plain_lines(ModelRc::new(VecModel::from(text_to_plain_lines(&plain))));
    window.set_editor_synced_lines(ModelRc::new(VecModel::from(lines_to_ui(&parsed_lines))));
    window.set_editor_current_time(0.0);
    window.set_editor_total_duration(duration as f32);
    window.set_editor_is_playing(false);
    window.set_editor_is_dirty(false);
    if let Some(error) = read_error {
        window.set_editor_status_is_error(true);
        window
            .set_editor_status_message(format!("Could not read the lyrics file ({error}).").into());
    } else if raw_lyrics.trim().is_empty() {
        window.set_editor_status_is_error(false);
        window.set_editor_status_message(
            "No lyrics found yet — add text and Save to create the .lrc file.".into(),
        );
    } else {
        window.set_editor_status_is_error(false);
        window.set_editor_status_message(SharedString::new());
    }
    window.set_editor_active_line_index(-1);
    // Translation panel starts closed with any existing sidecar loaded.
    window.set_editor_translation_open(false);
    window.set_editor_translation_busy(false);
    let originals_for_translation = if has_sync {
        parsed_lines.clone()
    } else {
        parse_lines(&plain)
    };
    window.set_editor_translation_text(
        lyrics_core::aligned_plain_text_for_lang(
            &originals_for_translation,
            std::path::Path::new(&track.audio_path),
            &window.get_settings_translation_lang(),
        )
        .into(),
    );
    window.set_editor_open(true);
}

/// Translate one track's lyrics into `lang` and write its sidecar.
/// `Err("no lyrics")` means there was nothing to translate (caller counts
/// it as skipped); other errors are real failures (network/write).
pub(crate) fn translate_track_lyrics(track: &Track, lang: &str) -> Result<usize, String> {
    let (contents, _) = resolve_editor_contents(track);
    if contents.trim().is_empty() {
        return Err("no lyrics".into());
    }
    let lines = parse_lines(&contents);
    if lines.is_empty() {
        return Err("no lyric lines".into());
    }
    let texts: Vec<String> = lines.iter().map(|l| l.text.clone()).collect();
    let translated = lyrics_core::translate_lines(&texts, "auto", lang)
        .or_else(|_| lyrics_core::translate_lines(&texts, "en", lang))?;
    lyrics_core::write_translation_sidecar_for_lang(
        std::path::Path::new(&track.audio_path),
        &lines,
        &translated,
        lang,
    )?;
    Ok(translated.len())
}

pub(crate) fn wire_lyrics_editor(
    window: &MainWindow,
    state: &Arc<Mutex<AppState>>,
    audio: &Arc<Mutex<RodioAudioEngine>>,
    art_loader: &Arc<ArtLoader>,
    lyric_state: &Arc<Mutex<Vec<LrcLine>>>,
) -> Timer {
    #[allow(clippy::arc_with_non_send_sync)]
    let session = Arc::new(Mutex::new(EditorSession::default()));

    // Albums page "Translate album": auto-translate every song on the
    // album into the configured language (background thread; songs
    // without lyrics are skipped, network failures counted).
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        window.on_translate_album(move |album_idx| {
            let Some(w) = weak.upgrade() else { return };
            let Some(album) = w.get_albums().row_data(album_idx.max(0) as usize) else {
                return;
            };
            let album_name = album.name.to_string();
            let tracks: Vec<Track> = state
                .lock()
                .map(|s| {
                    s.all_tracks
                        .iter()
                        .filter(|t| t.album == album_name)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            if tracks.is_empty() {
                w.set_lyrics_action_is_busy(false);
                w.set_lyrics_action_is_error(true);
                w.set_lyrics_action_sticky(true);
                w.set_lyrics_action_status("No tracks found for this album.".into());
                return;
            }
            let lang = {
                let lang = w.get_settings_translation_lang().to_string();
                if lang.trim().is_empty() {
                    "es".to_string()
                } else {
                    lang
                }
            };
            w.set_lyrics_action_is_busy(true);
            w.set_lyrics_action_is_error(false);
            w.set_lyrics_action_sticky(true);
            w.set_lyrics_action_status(
                format!("Translating album “{album_name}” into {lang}…").into(),
            );
            let weak_bg = w.as_weak();
            std::thread::spawn(move || {
                let (mut done, mut skipped, mut failed) = (0usize, 0usize, 0usize);
                for track in &tracks {
                    match translate_track_lyrics(track, &lang) {
                        Ok(_) => done += 1,
                        Err(e) if e == "no lyrics" || e == "no lyric lines" => skipped += 1,
                        Err(_) => failed += 1,
                    }
                }
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = weak_bg.upgrade() {
                        w.set_lyrics_action_is_busy(false);
                        w.set_lyrics_action_is_error(failed > 0 && done == 0);
                        w.set_lyrics_action_status(
                            format!(
                                "Album “{album_name}” translation: {done} translated, {skipped} skipped (no lyrics), {failed} failed."
                            )
                            .into(),
                        );
                    }
                });
            });
        });
    }

    // Open from current playing track
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let audio = Arc::clone(audio);
        let session = Arc::clone(&session);
        window.on_edit_lyrics_for_current(move || {
            let Some(w) = weak.upgrade() else { return };
            let current_path = audio.lock().ok().and_then(|e| e.current_path.clone());
            let Ok(s) = state.lock() else { return };
            let track = current_path
                .as_ref()
                .and_then(|path| s.all_tracks.iter().find(|t| &t.audio_path == path).cloned())
                .or_else(|| {
                    s.current_filtered_row
                        .and_then(|row| s.filtered_tracks.get(row))
                        .and_then(|&idx| s.all_tracks.get(idx))
                        .cloned()
                });
            drop(s);
            if let Some(track) = track {
                open_editor_for_track(&w, track, &audio, &session);
            } else {
                w.set_lyrics_action_is_busy(false);
                w.set_lyrics_action_is_error(false);
                w.set_lyrics_action_status("No track selected.".into());
            }
        });
    }

    // Open from track list row
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let audio = Arc::clone(audio);
        let session = Arc::clone(&session);
        window.on_edit_lyrics_for_track(move |row_idx| {
            let Some(w) = weak.upgrade() else { return };
            let Ok(s) = state.lock() else { return };
            let track = s
                .filtered_tracks
                .get(row_idx as usize)
                .and_then(|&idx| s.all_tracks.get(idx))
                .cloned();
            drop(s);
            if let Some(track) = track {
                open_editor_for_track(&w, track, &audio, &session);
            } else {
                w.set_lyrics_action_is_busy(false);
                w.set_lyrics_action_is_error(false);
                w.set_lyrics_action_status("No track selected.".into());
            }
        });
    }

    // Open from album / artist / browse detail rows (same editor, the
    // track is resolved through the detail-list indices).
    for source in [
        crate::DetailSource::Album,
        crate::DetailSource::Artist,
        crate::DetailSource::Browse,
    ] {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let audio = Arc::clone(audio);
        let session = Arc::clone(&session);
        let open_detail = move |row_idx: i32| {
            let Some(w) = weak.upgrade() else { return };
            let track = state
                .lock()
                .ok()
                .and_then(|s| crate::detail_track_at(&s, source, row_idx.max(0) as usize));
            match track {
                Some(track) => open_editor_for_track(&w, track, &audio, &session),
                None => {
                    w.set_lyrics_action_is_busy(false);
                    w.set_lyrics_action_is_error(false);
                    w.set_lyrics_action_status("No track selected.".into());
                }
            }
        };
        match source {
            crate::DetailSource::Album => window.on_edit_lyrics_for_album_track(open_detail),
            crate::DetailSource::Artist => window.on_edit_lyrics_for_artist_track(open_detail),
            crate::DetailSource::Browse => window.on_edit_lyrics_for_browse_track(open_detail),
        }
    }

    // Translation panel: toggle, save sidecar, auto-translate.
    {
        let weak = window.as_weak();
        window.on_editor_toggle_translation(move || {
            if let Some(w) = weak.upgrade() {
                w.set_editor_translation_open(!w.get_editor_translation_open());
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let session = Arc::clone(&session);
        let lyrics = Arc::clone(lyric_state);
        window.on_editor_save_translation(move || {
            let Some(w) = weak.upgrade() else { return };
            let (audio_path, originals) = {
                let Ok(s) = session.lock() else { return };
                let Some(target) = &s.target else {
                    w.set_editor_status_is_error(true);
                    w.set_editor_status_message("No track is open in the editor.".into());
                    return;
                };
                let originals = if !s.lines.is_empty() {
                    s.lines.clone()
                } else {
                    parse_lines(&s.plain_text)
                };
                (target.audio_path.clone(), originals)
            };
            if originals.is_empty() {
                w.set_editor_status_is_error(true);
                w.set_editor_status_message(
                    "Save the lyrics first — the translation aligns to them.".into(),
                );
                return;
            }
            let translations: Vec<String> = w
                .get_editor_translation_text()
                .split('\n')
                .map(|l| l.trim().to_string())
                .collect();
            match lyrics_core::write_translation_sidecar_for_lang(
                std::path::Path::new(&audio_path),
                &originals,
                &translations,
                &w.get_settings_translation_lang(),
            ) {
                Ok(path) => {
                    w.set_editor_status_is_error(false);
                    w.set_editor_status_message(
                        format!(
                            "Translation saved ({}). Turn on Settings → “Lyric translation” to show it in the player.",
                            path.file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default()
                        )
                        .into(),
                    );
                    // Refresh the player if this song is the one playing.
                    if w.get_playing_path().as_str() == audio_path {
                        if let Ok(s) = state.lock() {
                            if let Some(track) =
                                s.all_tracks.iter().find(|t| t.audio_path == audio_path).cloned()
                            {
                                crate::setup_lyrics_for_track(&track, &w, &lyrics);
                            }
                        }
                    }
                }
                Err(e) => {
                    w.set_editor_status_is_error(true);
                    w.set_editor_status_message(e.into());
                }
            }
        });
    }
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_editor_auto_translate(move || {
            let Some(w) = weak.upgrade() else { return };
            if w.get_editor_translation_busy() {
                return;
            }
            let texts: Vec<String> = {
                let Ok(s) = session.lock() else { return };
                if !s.lines.is_empty() {
                    s.lines.iter().map(|l| l.text.clone()).collect()
                } else {
                    s.plain_text.lines().map(|l| l.to_string()).collect()
                }
            };
            if texts.is_empty() || texts.iter().all(|t| t.trim().is_empty()) {
                w.set_editor_status_is_error(true);
                w.set_editor_status_message("Nothing to translate yet — add lyrics first.".into());
                return;
            }
            let lang = w.get_settings_translation_lang().to_string();
            let lang = if lang.trim().is_empty() {
                "es".to_string()
            } else {
                lang
            };
            w.set_editor_translation_busy(true);
            let weak_bg = w.as_weak();
            std::thread::spawn(move || {
                // Source language: let the service detect ("auto"), with an
                // English retry when detection yields nothing usable.
                let translated = lyrics_core::translate_lines(&texts, "auto", &lang)
                    .or_else(|_| lyrics_core::translate_lines(&texts, "en", &lang));
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = weak_bg.upgrade() {
                        w.set_editor_translation_busy(false);
                        match translated {
                            Ok(lines) => {
                                w.set_editor_translation_text(lines.join("\n").into());
                                w.set_editor_status_is_error(false);
                                w.set_editor_status_message(
                                    "Auto-translated — review it, then “Save translation”.".into(),
                                );
                            }
                            Err(e) => {
                                w.set_editor_status_is_error(true);
                                w.set_editor_status_message(
                                    format!("Auto-translate failed: {e}").into(),
                                );
                            }
                        }
                    }
                });
            });
        });
    }

    // Open by audio path (from health view with resilient match)
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let audio = Arc::clone(audio);
        let session = Arc::clone(&session);
        window.on_edit_lyrics_by_path(move |path| {
            let Some(w) = weak.upgrade() else { return };
            let Ok(s) = state.lock() else { return };
            let p_str = path.as_str();
            let track = s
                .all_tracks
                .iter()
                .find(|t| {
                    t.audio_path == p_str
                        || t.audio_path.eq_ignore_ascii_case(p_str)
                        || std::path::Path::new(&t.audio_path) == std::path::Path::new(p_str)
                })
                .cloned()
                .or_else(|| {
                    let target_stem = std::path::Path::new(p_str).file_stem()?.to_str()?;
                    s.all_tracks
                        .iter()
                        .find(|t| {
                            std::path::Path::new(&t.audio_path)
                                .file_stem()
                                .and_then(|st| st.to_str())
                                == Some(target_stem)
                        })
                        .cloned()
                });
            drop(s);
            if let Some(track) = track {
                open_editor_for_track(&w, track, &audio, &session);
            } else {
                w.set_lyrics_action_is_busy(false);
                w.set_lyrics_action_is_error(false);
                w.set_lyrics_action_status(
                    "This song is no longer in the library. Run Refresh audit.".into(),
                );
            }
        });
    }

    // Close
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        let audio = Arc::clone(audio);
        window.on_editor_close(move || {
            if let Some(w) = weak.upgrade() {
                w.set_editor_open(false);
                w.set_editor_is_playing(false);
                if let Ok(mut s) = session.lock() {
                    // Dropping the engine stops the audition immediately.
                    s.engine = None;
                    let resume = s.main_was_playing;
                    s.main_was_playing = false;
                    s.target = None;
                    s.lines.clear();
                    s.plain_text.clear();
                    s.plain_lines.clear();
                    s.plain_edited = false;
                    s.synced_edited = false;
                    drop(s);
                    if resume {
                        resume_main(&audio);
                    }
                }
            }
        });
    }

    // Toggle Play/Pause
    {
        let weak = window.as_weak();
        let audio = Arc::clone(audio);
        let session = Arc::clone(&session);
        window.on_editor_toggle_play(move || {
            let Some(w) = weak.upgrade() else { return };
            let mut playing = false;
            let mut duration = None;
            let mut error = None;
            {
                let Ok(mut s) = session.lock() else { return };
                // A sink that drained to the end cannot be resumed; drop it so
                // the next click starts a fresh audition.
                let exhausted = s.engine.as_ref().is_some_and(|engine| {
                    engine
                        .sink
                        .as_ref()
                        .map(|sink| sink.empty())
                        .unwrap_or(false)
                });
                if exhausted {
                    s.engine = None;
                }
                if let Some(engine) = s.engine.as_mut() {
                    let _ = engine.toggle_pause();
                    playing = engine.is_playing();
                    duration = engine.duration_seconds();
                } else if let Some(track) = s.target.clone() {
                    // Audition owns the speakers; pause the main player so the
                    // same track never plays twice.
                    let (volume, main_was_playing) = match audio.lock() {
                        Ok(mut main) => {
                            let was = if main.is_playing() {
                                matches!(main.toggle_pause(), Ok(true))
                            } else {
                                false
                            };
                            (main.volume, was)
                        }
                        Err(_) => {
                            error = Some("Audio device unavailable.".to_string());
                            (0.0, false)
                        }
                    };
                    s.main_was_playing = main_was_playing;
                    let mut engine = RodioAudioEngine::new();
                    engine.set_volume(volume);
                    match engine.play(&track.audio_path) {
                        Ok(()) => {
                            let start = w.get_editor_current_time() as f64;
                            if start > 0.05 {
                                let _ = engine.seek(start);
                            }
                            duration = engine.duration_seconds().or(track.duration_seconds);
                            playing = true;
                            s.engine = Some(engine);
                        }
                        Err(failure) => {
                            error = Some(format!("Playback error: {failure}"));
                            if main_was_playing {
                                resume_main(&audio);
                            }
                            s.main_was_playing = false;
                        }
                    }
                } else {
                    error = Some("No track loaded to play.".to_string());
                }
            }
            match error {
                Some(message) => {
                    w.set_editor_status_is_error(true);
                    w.set_editor_status_message(message.into());
                }
                // A successful play clears a stale error, but must not wipe the
                // "Saved" confirmation the user is still reading.
                None => {
                    if w.get_editor_status_is_error() {
                        w.set_editor_status_is_error(false);
                        w.set_editor_status_message(SharedString::new());
                    }
                }
            }
            w.set_editor_is_playing(playing);
            if let Some(duration) = duration.filter(|duration| *duration > 0.0) {
                w.set_editor_total_duration(duration as f32);
            }
        });
    }

    // Seek
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_editor_seek(move |time_sec| {
            let Some(w) = weak.upgrade() else { return };
            if let Ok(mut s) = session.lock() {
                if let Some(engine) = s.engine.as_mut() {
                    let _ = engine.seek(time_sec.max(0.0) as f64);
                }
            }
            w.set_editor_current_time(time_sec.max(0.0));
        });
    }

    // Set Line Time (= SYNC)
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_editor_set_line_time(move |idx| {
            let Some(w) = weak.upgrade() else { return };
            let Ok(mut s) = session.lock() else { return };
            let current = s
                .engine
                .as_ref()
                .and_then(|engine| engine.position_seconds())
                .unwrap_or_else(|| w.get_editor_current_time() as f64);
            if let Some(line) = s.lines.get_mut(idx as usize) {
                line.timestamp_seconds = current;
                s.synced_edited = true;
                let ui_lines = lines_to_ui(&s.lines);
                w.set_editor_synced_lines(ModelRc::new(VecModel::from(ui_lines)));
                w.set_editor_is_dirty(true);
            }
        });
    }

    // Nudge Line Time (<< or >>)
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_editor_nudge_line_time(move |idx, delta| {
            let Some(w) = weak.upgrade() else { return };
            if let Ok(mut s) = session.lock() {
                if let Some(line) = s.lines.get_mut(idx as usize) {
                    line.timestamp_seconds = (line.timestamp_seconds + delta as f64).max(0.0);
                    s.synced_edited = true;
                    let ui_lines = lines_to_ui(&s.lines);
                    w.set_editor_synced_lines(ModelRc::new(VecModel::from(ui_lines)));
                    w.set_editor_is_dirty(true);
                }
            }
        });
    }

    // Edit Line Text (Synced)
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_editor_edit_line_text(move |idx, new_text| {
            let Some(w) = weak.upgrade() else { return };
            if let Ok(mut s) = session.lock() {
                if let Some(line) = s.lines.get_mut(idx as usize) {
                    line.text = new_text.to_string();
                    s.synced_edited = true;
                    w.set_editor_is_dirty(true);
                }
            }
        });
    }

    // Add Line (Synced)
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_editor_add_line(move || {
            let Some(w) = weak.upgrade() else { return };
            let Ok(mut s) = session.lock() else { return };
            let current_pos = s
                .engine
                .as_ref()
                .and_then(|engine| engine.position_seconds())
                .unwrap_or_else(|| w.get_editor_current_time() as f64);
            s.lines.push(LrcLine {
                timestamp_seconds: current_pos,
                text: "New lyric line".to_string(),
                words: Vec::new(),
            });
            s.synced_edited = true;
            s.lines.sort_by(|a, b| {
                a.timestamp_seconds
                    .partial_cmp(&b.timestamp_seconds)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            let ui_lines = lines_to_ui(&s.lines);
            w.set_editor_synced_lines(ModelRc::new(VecModel::from(ui_lines)));
            w.set_editor_is_dirty(true);
        });
    }

    // Delete Line (Synced)
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_editor_delete_line(move |idx| {
            let Some(w) = weak.upgrade() else { return };
            if let Ok(mut s) = session.lock() {
                if (idx as usize) < s.lines.len() {
                    s.lines.remove(idx as usize);
                    s.synced_edited = true;
                    let ui_lines = lines_to_ui(&s.lines);
                    w.set_editor_synced_lines(ModelRc::new(VecModel::from(ui_lines)));
                    w.set_editor_is_dirty(true);
                }
            }
        });
    }

    // Shift All Lines
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_editor_shift_all(move |delta| {
            let Some(w) = weak.upgrade() else { return };
            if let Ok(mut s) = session.lock() {
                for line in s.lines.iter_mut() {
                    line.timestamp_seconds = (line.timestamp_seconds + delta as f64).max(0.0);
                }
                s.synced_edited = true;
                let ui_lines = lines_to_ui(&s.lines);
                w.set_editor_synced_lines(ModelRc::new(VecModel::from(ui_lines)));
                w.set_editor_is_dirty(true);
            }
        });
    }

    // Plain: Edit single line
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_editor_edit_plain_line(move |idx, text| {
            let Some(w) = weak.upgrade() else { return };
            if let Ok(mut s) = session.lock() {
                if let Some(line) = s.plain_lines.get_mut(idx as usize) {
                    *line = text.to_string();
                    s.plain_text = s.plain_lines.join("\n");
                    s.plain_edited = true;
                    w.set_editor_plain_text(s.plain_text.clone().into());
                    w.set_editor_is_dirty(true);
                }
            }
            // Keep the row model in sync without replacing it: rebuilding the
            // whole list on every keystroke would drop the input focus. Only the
            // edited row changes, so the Lines view cannot show stale text.
            let rows = w.get_editor_plain_lines();
            if let Some(mut row) = rows.row_data(idx as usize) {
                if row.text.as_str() != text.as_str() {
                    row.text = text;
                    rows.set_row_data(idx as usize, row);
                }
            }
        });
    }

    // Plain: Add line
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_editor_add_plain_line(move || {
            let Some(w) = weak.upgrade() else { return };
            if let Ok(mut s) = session.lock() {
                s.plain_lines.push(String::new());
                s.plain_text = s.plain_lines.join("\n");
                s.plain_edited = true;
                w.set_editor_plain_text(s.plain_text.clone().into());
                w.set_editor_plain_lines(ModelRc::new(VecModel::from(text_to_plain_lines(
                    &s.plain_text,
                ))));
                w.set_editor_is_dirty(true);
            }
        });
    }

    // Plain: Delete line
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_editor_delete_plain_line(move |idx| {
            let Some(w) = weak.upgrade() else { return };
            if let Ok(mut s) = session.lock() {
                if (idx as usize) < s.plain_lines.len() {
                    s.plain_lines.remove(idx as usize);
                    s.plain_text = s.plain_lines.join("\n");
                    s.plain_edited = true;
                    w.set_editor_plain_text(s.plain_text.clone().into());
                    w.set_editor_plain_lines(ModelRc::new(VecModel::from(text_to_plain_lines(
                        &s.plain_text,
                    ))));
                    w.set_editor_is_dirty(true);
                }
            }
        });
    }

    // Plain: Apply freeform text
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_editor_apply_freeform_text(move |new_text| {
            let Some(w) = weak.upgrade() else { return };
            if let Ok(mut s) = session.lock() {
                s.plain_text = new_text.to_string();
                s.plain_lines = split_plain_lines(&s.plain_text);
                s.plain_edited = true;
                w.set_editor_plain_text(s.plain_text.clone().into());
                w.set_editor_plain_lines(ModelRc::new(VecModel::from(text_to_plain_lines(
                    &s.plain_text,
                ))));
                w.set_editor_is_dirty(true);
            }
        });
    }

    // Plain text changed (freeform typing)
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_editor_plain_text_changed(move |new_text| {
            let Some(w) = weak.upgrade() else { return };
            if let Ok(mut s) = session.lock() {
                s.plain_text = new_text.to_string();
                s.plain_lines = split_plain_lines(&s.plain_text);
                s.plain_edited = true;
                if w.get_editor_plain_text().as_str() != s.plain_text {
                    w.set_editor_plain_text(s.plain_text.clone().into());
                }
                w.set_editor_plain_lines(ModelRc::new(VecModel::from(text_to_plain_lines(
                    &s.plain_text,
                ))));
                w.set_editor_is_dirty(true);
            }
        });
    }

    // Mode conversion (Plain <-> Synced)
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_editor_convert_mode(move |target_mode| {
            let Some(w) = weak.upgrade() else { return };
            let mut changed = false;
            if let Ok(mut s) = session.lock() {
                if target_mode == 1 {
                    // Only (re)build the timed lines when there is nothing to
                    // lose or when the plain view was edited since the last
                    // conversion. A no-op switch must stay a no-op.
                    if s.lines.is_empty() || s.plain_edited {
                        let previous = s.lines.clone();
                        s.lines = lines_from_plain_text(&s.plain_lines, &previous);
                        s.plain_edited = false;
                        changed = s.lines != previous;
                        w.set_editor_synced_lines(ModelRc::new(VecModel::from(lines_to_ui(
                            &s.lines,
                        ))));
                    }
                } else if !s.lines.is_empty() {
                    // Rebuild the plain view when the timed lines are the newer
                    // copy. Plain edits that were never converted back win: they
                    // hold the user's most recent text.
                    let lines_are_newer = s.synced_edited || !s.plain_edited;
                    if lines_are_newer {
                        let (text, plain_lines) = plain_from_lines(&s.lines);
                        changed = text != s.plain_text;
                        s.plain_text = text;
                        s.plain_lines = plain_lines;
                        s.plain_edited = false;
                        s.synced_edited = false;
                        w.set_editor_plain_text(s.plain_text.clone().into());
                        w.set_editor_plain_lines(ModelRc::new(VecModel::from(
                            text_to_plain_lines(&s.plain_text),
                        )));
                    }
                }
            }
            w.set_editor_mode(target_mode);
            if changed {
                // Converting between formats rewrites the file on save, so the
                // header must stop claiming the track is already saved.
                w.set_editor_is_dirty(true);
            }
        });
    }

    // Guided auto-sync: fetch the best timed provider candidate and
    // transfer its timings onto the current plain lines (monotonic
    // alignment + interpolation), landing in Synced mode for review.
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        window.on_editor_auto_sync(move || {
            let Some(w) = weak.upgrade() else { return };
            let (target, plain_source) = match session.lock() {
                Ok(s) => {
                    let source = if s.plain_edited || s.lines.is_empty() {
                        if s.plain_text.trim().is_empty() {
                            s.plain_lines
                                .iter()
                                .filter(|line| !line.trim().is_empty())
                                .cloned()
                                .collect::<Vec<_>>()
                                .join("\n")
                        } else {
                            s.plain_text.clone()
                        }
                    } else {
                        s.plain_lines
                            .iter()
                            .filter(|line| !line.trim().is_empty())
                            .cloned()
                            .collect::<Vec<_>>()
                            .join("\n")
                    };
                    (s.target.clone(), source)
                }
                Err(_) => return,
            };
            let Some(track) = target else {
                w.set_editor_status_is_error(true);
                w.set_editor_status_message("No track loaded.".into());
                return;
            };
            let plain = lyrics_core::plain_lines_from_text(&plain_source);
            if plain.is_empty() {
                w.set_editor_status_is_error(true);
                w.set_editor_status_message(
                    "Add some plain lyric lines first, then auto-sync.".into(),
                );
                return;
            }
            w.set_editor_status_is_error(false);
            w.set_editor_status_message("Finding a timed reference to transfer timings from…".into());
            let event_loop = weak.clone();
            // EditorSession holds the audition engine (not Send), so the
            // shared Arc cannot cross into invoke_from_event_loop's Send
            // bound. SAFETY: the wrapper is only dereferenced inside the
            // event-loop closure (UI thread, like every other session
            // access); the worker thread merely carries it there.
            struct SendSession(Arc<Mutex<EditorSession>>);
            unsafe impl Send for SendSession {}
            impl SendSession {
                fn lock(
                    &self,
                ) -> Result<
                    std::sync::MutexGuard<'_, EditorSession>,
                    std::sync::PoisonError<std::sync::MutexGuard<'_, EditorSession>>,
                > {
                    self.0.lock()
                }
            }
            let session = SendSession(Arc::clone(&session));
            std::thread::spawn(move || {
                let result = (|| -> Result<lyrics_core::AutoSyncResult, String> {
                    let settings = load_settings().map_err(|e| e.to_string())?;
                    let db = open_database()?;
                    let providers =
                        crate::downloads::providers_for_settings(&db, &track, &settings)?;
                    if providers.is_empty() {
                        return Err("No lyrics providers are enabled in Settings.".to_string());
                    }
                    let cancelled = std::sync::atomic::AtomicBool::new(false);
                    let scored = lyrics_core::collect_all_candidates_with_preference(
                        &track,
                        &providers,
                        &cancelled,
                        settings.prefer_word_sync,
                        |_| {},
                    );
                    let reference_text = scored
                        .iter()
                        .find_map(|c| c.candidate.synced.clone())
                        .ok_or_else(|| {
                            "No timed (synced) candidate found to transfer timings from."
                                .to_string()
                        })?;
                    let reference = parse_lines(&reference_text);
                    if reference.len() < 3 {
                        return Err(
                            "The timed reference has too few timestamps to transfer.".to_string()
                        );
                    }
                    let mut metadata = lyrics_core::parse_metadata(&plain_source);
                    if metadata.title.is_none() {
                        metadata.title = Some(track.title.clone());
                    }
                    if metadata.artist.is_none() {
                        metadata.artist = Some(track.artist.clone());
                    }
                    if metadata.album.is_none() && !track.album.trim().is_empty() {
                        metadata.album = Some(track.album.clone());
                    }
                    Ok(lyrics_core::auto_sync_lines(
                        &plain,
                        &reference,
                        &metadata,
                        track.duration_seconds,
                        0.0,
                    ))
                })();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(w) = event_loop.upgrade() else { return };
                    match result {
                        Ok(result) => {
                            if let Ok(mut s) = session.lock() {
                                s.lines = result.lines.clone();
                                s.synced_edited = true;
                                s.plain_edited = false;
                                let (text, plain_lines) = plain_from_lines(&s.lines);
                                s.plain_text = text;
                                s.plain_lines = plain_lines;
                                w.set_editor_plain_text(s.plain_text.clone().into());
                                w.set_editor_plain_lines(ModelRc::new(VecModel::from(
                                    text_to_plain_lines(&s.plain_text),
                                )));
                                w.set_editor_synced_lines(ModelRc::new(VecModel::from(
                                    lines_to_ui(&s.lines),
                                )));
                            }
                            w.set_editor_mode(1);
                            w.set_editor_is_dirty(true);
                            w.set_editor_status_is_error(false);
                            w.set_editor_status_message(
                                format!(
                                    "Auto-sync matched {}/{} lines (confidence {:.0}%) — review, nudge, then Save.",
                                    result.matched,
                                    result.total,
                                    result.confidence * 100.0
                                )
                                .into(),
                            );
                        }
                        Err(error) => {
                            w.set_editor_status_is_error(true);
                            w.set_editor_status_message(error.into());
                        }
                    }
                });
            });
        });
    }

    // Save
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let art_loader = Arc::clone(art_loader);
        let audio = Arc::clone(audio);
        let lyrics = Arc::clone(lyric_state);
        let session = Arc::clone(&session);
        window.on_editor_save(move || {
            let Some(w) = weak.upgrade() else { return };
            let mode = w.get_editor_mode();
            let (target, mut content) = {
                let Ok(mut s) = session.lock() else { return };
                let content = if mode == 1 {
                    // Timestamps can be out of order while editing (a line was
                    // nudged past a neighbour). LRC files are chronological, so
                    // sort a stable copy and refresh the list to match what is
                    // written to disk.
                    s.lines
                        .sort_by(|a, b| a.timestamp_seconds.total_cmp(&b.timestamp_seconds));
                    s.synced_edited = false;
                    let (plain_text, plain_lines) = plain_from_lines(&s.lines);
                    s.plain_text = plain_text;
                    s.plain_lines = plain_lines;
                    s.plain_edited = false;
                    w.set_editor_plain_text(s.plain_text.clone().into());
                    w.set_editor_plain_lines(ModelRc::new(VecModel::from(text_to_plain_lines(
                        &s.plain_text,
                    ))));
                    w.set_editor_synced_lines(ModelRc::new(VecModel::from(lines_to_ui(&s.lines))));
                    // Synced LRC format
                    s.lines
                        .iter()
                        .map(|l| {
                            format!("{} {}", format_lrc_timestamp(l.timestamp_seconds), l.text)
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                } else {
                    // Plain text
                    s.plain_lines.join("\n")
                };
                (s.target.clone(), content)
            };
            content = content.replace('\r', "");

            let Some(mut track) = target else {
                w.set_editor_status_is_error(true);
                w.set_editor_status_message("No track loaded to save.".into());
                return;
            };
            if !std::path::Path::new(&track.audio_path).is_file() {
                w.set_editor_status_is_error(true);
                w.set_editor_status_message("Audio file is missing — lyrics not saved.".into());
                return;
            }
            // Tracks imported without a sidecar still need somewhere to write.
            let derived_lrc_path = track.lrc_path.trim().is_empty();
            if derived_lrc_path {
                track.lrc_path = std::path::Path::new(&track.audio_path)
                    .with_extension("lrc")
                    .to_string_lossy()
                    .into_owned();
            }

            let new_status = if mode == 1 {
                lyrics_core::LyricsStatus::Synced
            } else {
                lyrics_core::LyricsStatus::Plain
            };
            let result = (|| -> Result<(), String> {
                let db = open_database().map_err(|e| format!("DB error: {e}"))?;
                let settings = load_settings().map_err(|e| format!("Settings error: {e}"))?;
                lyrics_core::write_atomic_with_backup(
                    &track.lrc_path,
                    &content,
                    settings.backup_lyrics_before_overwrite,
                )
                .map_err(|e| e.to_string())?;
                // Mirror the saved lyrics into the audio tags when enabled; a tag
                // failure is logged, never surfaced as a save failure.
                crate::lyrics_sync::embed_lyrics_if_enabled(&settings, &track.audio_path, &content);

                db.update_lyrics_status(&track.audio_path, new_status, Some("manual-edit"))
                    .map_err(|e| e.to_string())?;
                if derived_lrc_path {
                    // Persist the path that was actually written, otherwise the
                    // next library reload forgets where the lyrics live. The row
                    // keeps the status this save just established.
                    track.status = new_status;
                    track.suspicious_reason = None;
                    db.upsert_tracks(std::slice::from_ref(&track))
                        .map_err(|e| e.to_string())?;
                }
                Ok(())
            })();

            match result {
                Ok(()) => {
                    w.set_editor_is_dirty(false);
                    w.set_editor_status_is_error(false);
                    w.set_editor_status_message("Saved successfully! ✓".into());
                    // The library rows and the editor session itself have to
                    // show the saved status/path, not the copy loaded earlier.
                    if let Ok(mut s) = state.lock() {
                        if let Some(stored) = s
                            .all_tracks
                            .iter_mut()
                            .find(|t| t.audio_path == track.audio_path)
                        {
                            stored.lrc_path = track.lrc_path.clone();
                            stored.status = new_status;
                            stored.suspicious_reason = None;
                        }
                    }
                    if let Ok(mut s) = session.lock() {
                        if let Some(stored) = s.target.as_mut() {
                            stored.lrc_path = track.lrc_path.clone();
                            stored.status = new_status;
                            stored.suspicious_reason = None;
                        }
                    }
                    load_library_into_ui(&w, &state, &art_loader);
                    // The side panel and Now Playing must show the lyrics that
                    // were just saved, not the copy loaded when the editor opened.
                    let is_current = audio
                        .lock()
                        .ok()
                        .and_then(|e| e.current_path.clone())
                        .as_deref()
                        == Some(track.audio_path.as_str());
                    if is_current {
                        let mut refreshed = track.clone();
                        refreshed.status = new_status;
                        refreshed.suspicious_reason = None;
                        let visible = w.get_lyrics_visible();
                        crate::lyrics_sync::setup_lyrics_for_track(&refreshed, &w, &lyrics);
                        w.set_lyrics_visible(visible);
                    }
                }
                Err(err) => {
                    w.set_editor_status_is_error(true);
                    w.set_editor_status_message(format!("Save error: {err}").into());
                }
            }
        });
    }

    // Audition clock: the editor owns its own player, so its playhead and active
    // line must follow that engine rather than the main player.
    let timer = Timer::default();
    {
        let weak = window.as_weak();
        let session = Arc::clone(&session);
        let audio = Arc::clone(audio);
        timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
            let Some(w) = weak.upgrade() else { return };
            if !w.get_editor_open() {
                return;
            }
            let was_playing = w.get_editor_is_playing();
            let audition = {
                let Ok(mut s) = session.lock() else { return };
                let Some(engine) = s.engine.as_ref() else {
                    return;
                };
                let position = engine.position_seconds().unwrap_or(0.0);
                let duration = engine.duration_seconds();
                let playing = engine.is_playing();
                // A rodio sink that drained to the end is neither paused nor
                // playing. Keeping it would leave Play a no-op, so the finished
                // audition is dropped and the main player gets its speakers back.
                let exhausted = engine
                    .sink
                    .as_ref()
                    .map(|sink| sink.empty())
                    .unwrap_or(true);
                let finished = !playing
                    && was_playing
                    && (exhausted
                        || duration
                            .map(|duration| duration > 0.0 && position >= duration - 0.5)
                            .unwrap_or(false));
                if finished {
                    s.engine = None;
                    let resume = s.main_was_playing;
                    s.main_was_playing = false;
                    (0.0, duration, false, resume)
                } else {
                    (position, duration, playing, false)
                }
            };
            let (position, duration, playing, resume) = audition;
            if resume {
                resume_main(&audio);
            }
            if (w.get_editor_current_time() as f64 - position).abs() > 0.01 {
                w.set_editor_current_time(position as f32);
            }
            if let Some(duration) = duration.filter(|duration| {
                *duration > 0.0 && (w.get_editor_total_duration() as f64 - *duration).abs() > 0.01
            }) {
                w.set_editor_total_duration(duration as f32);
            }
            if w.get_editor_is_playing() != playing {
                w.set_editor_is_playing(playing);
            }
            let synced_lines = w.get_editor_synced_lines();
            let rows: Vec<EditorSyncedLine> = (0..synced_lines.row_count())
                .filter_map(|i| synced_lines.row_data(i))
                .collect();
            let best = active_line_for_position(&rows, position);
            if w.get_editor_active_line_index() != best {
                w.set_editor_active_line_index(best);
            }
        });
    }
    timer
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timed_line(timestamp_seconds: f64, text: &str) -> LrcLine {
        LrcLine {
            timestamp_seconds,
            text: text.to_string(),
            words: Vec::new(),
        }
    }

    #[test]
    fn split_plain_lines_keeps_trailing_blank_lines() {
        assert_eq!(
            split_plain_lines("first\nsecond\n"),
            vec!["first", "second", ""]
        );
        assert_eq!(
            split_plain_lines("first\r\nsecond\r\n"),
            vec!["first", "second", ""]
        );
        assert_eq!(
            split_plain_lines("first\rsecond\r"),
            vec!["first", "second", ""]
        );
        assert_eq!(split_plain_lines("\n\n"), vec!["", "", ""]);
        assert!(split_plain_lines("").is_empty());
    }

    #[test]
    fn added_blank_line_survives_the_round_trip() {
        let mut plain_lines = split_plain_lines("only line\n");
        plain_lines.push(String::new());
        let text = plain_lines.join("\n");
        assert_eq!(split_plain_lines(&text).len(), plain_lines.len());
        let ui_lines = text_to_plain_lines(&text);
        assert_eq!(ui_lines.len(), 3);
        assert_eq!(ui_lines[2].text.as_str(), "");
    }

    #[test]
    fn plain_lines_convert_with_three_second_intervals() {
        let lines = lines_from_plain_text(&["  alpha  ".into(), "".into(), "beta".into()], &[]);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].text, "alpha");
        assert_eq!(lines[0].timestamp_seconds, 0.0);
        assert_eq!(lines[1].text, "beta");
        assert_eq!(lines[1].timestamp_seconds, 3.0);
    }

    #[test]
    fn conversion_preserves_existing_timestamps_and_appends_after_the_last() {
        let existing = vec![timed_line(1.5, "alpha"), timed_line(7.25, "beta")];
        let lines = lines_from_plain_text(
            &[
                "alpha".into(),
                "beta".into(),
                "gamma".into(),
                "delta".into(),
            ],
            &existing,
        );
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0].timestamp_seconds, 1.5);
        assert_eq!(lines[1].timestamp_seconds, 7.25);
        // Added lines continue after the last known timestamp, one interval apart.
        assert!((lines[2].timestamp_seconds - 10.25).abs() < 1e-9);
        assert_eq!(lines[3].text, "delta");
        assert!((lines[3].timestamp_seconds - 13.25).abs() < 1e-9);
    }

    #[test]
    fn plain_synced_plain_round_trip_keeps_edits() {
        // Plain -> Synced: build timed lines at 3s intervals.
        let mut lines = lines_from_plain_text(&split_plain_lines("alpha\nbeta\ngamma\n"), &[]);
        assert_eq!(lines.len(), 3);
        assert_eq!(
            lines
                .iter()
                .map(|line| line.timestamp_seconds)
                .collect::<Vec<_>>(),
            vec![0.0, 3.0, 6.0]
        );

        // Synced edit: retime the first line, rewrite the last one.
        lines[0].timestamp_seconds = 4.5;
        lines[2].text = "gamma (edited)".to_string();

        // Synced -> Plain: the plain view mirrors the timed lines.
        let (plain_after, mut plain_lines_after) = plain_from_lines(&lines);
        assert_eq!(plain_after, "alpha\nbeta\ngamma (edited)");
        assert_eq!(plain_lines_after.len(), 3);

        // Plain edit: replace the middle line, then convert back to Synced.
        plain_lines_after[1] = "beta (edited)".to_string();
        let rebuilt = lines_from_plain_text(&plain_lines_after, &lines);
        assert_eq!(rebuilt.len(), 3);
        assert_eq!(rebuilt[0].timestamp_seconds, 4.5);
        assert_eq!(rebuilt[1].timestamp_seconds, 3.0);
        assert_eq!(rebuilt[2].timestamp_seconds, 6.0);
        assert_eq!(rebuilt[0].text, "alpha");
        assert_eq!(rebuilt[1].text, "beta (edited)");
        assert_eq!(rebuilt[2].text, "gamma (edited)");
    }

    #[test]
    fn synced_lines_sort_chronologically_on_save() {
        let mut lines = [
            timed_line(9.0, "third"),
            timed_line(1.0, "first"),
            timed_line(5.0, "second"),
            timed_line(5.0, "second again"),
        ];
        lines.sort_by(|a, b| a.timestamp_seconds.total_cmp(&b.timestamp_seconds));
        let saved = lines
            .iter()
            .map(|line| {
                format!(
                    "{} {}",
                    format_lrc_timestamp(line.timestamp_seconds),
                    line.text
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            saved,
            "[00:01.00] first\n[00:05.00] second\n[00:05.00] second again\n[00:09.00] third"
        );
    }

    #[test]
    fn active_line_scans_out_of_order_timestamps() {
        let rows = [
            EditorSyncedLine {
                line_number: 1,
                timestamp: 6.0,
                timestamp_str: "00:06.00".into(),
                text: "late".into(),
            },
            EditorSyncedLine {
                line_number: 2,
                timestamp: 2.0,
                timestamp_str: "00:02.00".into(),
                text: "early".into(),
            },
            EditorSyncedLine {
                line_number: 3,
                timestamp: 4.0,
                timestamp_str: "00:04.00".into(),
                text: "middle".into(),
            },
        ];
        assert_eq!(active_line_for_position(&rows, 0.5), -1);
        assert_eq!(active_line_for_position(&rows, 3.0), 1);
        assert_eq!(active_line_for_position(&rows, 5.0), 2);
        assert_eq!(active_line_for_position(&rows, 6.0), 0);
        assert_eq!(active_line_for_position(&rows, 99.0), 0);
        assert_eq!(active_line_for_position(&[], 3.0), -1);
    }

    #[test]
    fn lrc_timestamp_matches_written_format() {
        assert_eq!(format_lrc_timestamp(0.0), "[00:00.00]");
        assert_eq!(format_lrc_timestamp(65.5), "[01:05.50]");
        assert_eq!(format_lrc_timestamp(-2.0), "[00:00.00]");
    }
}
