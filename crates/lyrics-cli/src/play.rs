//! Headless terminal playback through the same Rodio/Symphonia decoder the
//! desktop app uses. Plays files/directories, a saved playlist, or the manual
//! play queue; supports shuffle/repeat, speed, volume, ReplayGain, optional
//! live synced-lyric lines, and play-history recording.

use crate::{resolve_track, Cli};
use lyrics_core::audio_source::FileSource;
use lyrics_core::{find_active_line_index, LibraryDb, LrcLine, Track};
use rodio::{OutputStream, Sink, Source as _};
use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

fn parse_repeat(value: &str) -> Result<u8, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "off" | "none" | "0" => Ok(0),
        "all" | "1" => Ok(1),
        "one" | "track" | "2" => Ok(2),
        other => Err(format!("unknown --repeat '{other}' (off|all|one)")),
    }
}

fn format_time(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    format!("{}:{:02}", total / 60, total % 60)
}

fn shuffle_tracks(tracks: &mut [Track]) {
    let mut seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|age| age.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9_7F4A_7C15);
    if seed == 0 {
        seed = 0x9E37_79B9_7F4A_7C15;
    }
    let len = tracks.len();
    for i in (1..len).rev() {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let j = (seed >> 33) as usize % (i + 1);
        tracks.swap(i, j);
    }
}

fn collect_play_tracks(cli: &Cli, db: &LibraryDb) -> Result<(Vec<Track>, bool), String> {
    if cli.play_queue {
        let paths = db.queue_paths().map_err(|e| e.to_string())?;
        let mut tracks = Vec::new();
        for path in paths {
            match resolve_track(db, &path) {
                Ok(track) => tracks.push(track),
                Err(error) => eprintln!("{path}: {error}"),
            }
        }
        return Ok((tracks, true));
    }
    if let Some(reference) = &cli.playlist_ref {
        let (id, _name) = crate::resolve_playlist(db, reference)?;
        let paths = db.playlist_tracks(id).map_err(|e| e.to_string())?;
        let track_map = db.get_tracks_map().unwrap_or_default();
        let mut tracks = Vec::new();
        for path in paths {
            if let Some(track) = track_map.get(&path) {
                tracks.push(track.clone());
                continue;
            }
            match resolve_track(db, &path) {
                Ok(track) => tracks.push(track),
                Err(error) => eprintln!("{path}: {error}"),
            }
        }
        return Ok((tracks, false));
    }
    if cli.positionals.is_empty() {
        return Err(
            "play needs audio files/directories, --playlist <id|name>, or --queue".to_string(),
        );
    }
    let mut paths: Vec<PathBuf> = Vec::new();
    for input in &cli.positionals {
        let path = PathBuf::from(input);
        if path.is_dir() {
            let start = paths.len();
            lyrics_core::collect_audio_paths(&path, &mut paths)
                .map_err(|error| format!("could not read {}: {error:?}", path.display()))?;
            paths[start..].sort();
        } else if path.is_file() {
            paths.push(path);
        } else {
            return Err(format!("audio file or folder not found: {input}"));
        }
    }
    let mut tracks = Vec::new();
    for path in paths {
        let path_string = path.to_string_lossy().into_owned();
        match resolve_track(db, &path_string) {
            Ok(track) => {
                let _ = db.upsert_tracks(std::slice::from_ref(&track));
                tracks.push(track);
            }
            Err(error) => eprintln!("{path_string}: {error}"),
        }
    }
    Ok((tracks, false))
}

fn load_lyrics(track: &Track, translation_lang: Option<&str>) -> (Vec<LrcLine>, Vec<String>) {
    let text = std::fs::read_to_string(&track.lrc_path)
        .ok()
        .filter(|contents| !contents.trim().is_empty())
        .or_else(|| lyrics_core::embedded_lyrics(Path::new(&track.audio_path)));
    let Some(text) = text else {
        return (Vec::new(), Vec::new());
    };
    let lines = lyrics_core::parse_lines(&text);
    let translations = translation_lang
        .map(|lang| {
            let translated =
                lyrics_core::load_translation_lines_for_lang(Path::new(&track.audio_path), lang);
            lyrics_core::align_translations(&lines, &translated)
        })
        .unwrap_or_default();
    (lines, translations)
}

fn print_active_line(
    lines: &[LrcLine],
    translations: &[String],
    position: f64,
    last_shown: &mut Option<usize>,
) {
    let index = find_active_line_index(lines, position);
    if index < 0 {
        return;
    }
    let index = index as usize;
    if *last_shown == Some(index) {
        return;
    }
    *last_shown = Some(index);
    let line = &lines[index];
    if line.text.trim().is_empty() {
        return;
    }
    println!(
        "[{:02}:{:05.2}] {}",
        line.timestamp_seconds / 60.0,
        line.timestamp_seconds % 60.0,
        line.text
    );
    if let Some(translation) = translations.get(index).filter(|t| !t.trim().is_empty()) {
        println!("   {translation}");
    }
}

pub fn run_play(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let settings = lyrics_core::load_settings().unwrap_or_default();
    let (mut tracks, from_queue) = collect_play_tracks(cli, db)?;
    if tracks.is_empty() {
        if cli.json {
            println!(
                "{}",
                serde_json::json!({"played": 0, "tracks": [], "elapsed_seconds": 0.0})
            );
        } else {
            println!("nothing to play");
        }
        return Ok(ExitCode::SUCCESS);
    }
    if cli.shuffle || settings.shuffle_enabled {
        shuffle_tracks(&mut tracks);
    }
    let repeat = match &cli.repeat {
        Some(value) => parse_repeat(value)?,
        None => settings.repeat_mode.min(2),
    };
    let base_volume = cli.volume.unwrap_or(settings.volume);
    let volume = if settings.muted { 0.0 } else { base_volume };
    let speed = cli.speed.unwrap_or(settings.playback_speed).clamp(0.5, 2.0);
    let max_seconds = cli.duration.filter(|secs| *secs > 0.0);
    let show_lyrics = cli.play_lyrics && !cli.json && std::io::stdout().is_terminal();
    let translation_lang = if settings.show_translation || cli.translation_lang.is_some() {
        Some(
            cli.translation_lang
                .clone()
                .unwrap_or_else(|| settings.translation_lang.clone()),
        )
        .filter(|lang| !lang.trim().is_empty())
    } else {
        None
    };

    let (_stream, handle) = OutputStream::try_default()
        .map_err(|error| format!("could not open an audio output device: {error}"))?;
    let metadata = db.track_metadata_map().unwrap_or_default();
    let started = Instant::now();
    let mut played = 0usize;
    let mut failed = 0usize;
    let mut rows: Vec<serde_json::Value> = Vec::new();
    let mut index = 0usize;
    let mut consecutive_failures = 0usize;
    let total = tracks.len();
    let mut stop_all = false;

    while !stop_all {
        if let Some(limit) = max_seconds {
            if started.elapsed().as_secs_f64() >= limit {
                break;
            }
        }
        let track = &tracks[index];
        if from_queue {
            let _ = db.queue_pop_front();
        }
        let mut sink_volume = volume;
        if settings.replay_gain_enabled {
            if let Some(lufs) = metadata
                .get(&track.audio_path)
                .and_then(|meta| meta.loudness_lufs)
            {
                let gain_db = (-14.0 - lufs).clamp(-12.0, 12.0) as f32;
                sink_volume = (sink_volume * 10f32.powf(gain_db / 20.0)).clamp(0.0, 1.5);
            }
        }
        let source = match FileSource::open(Path::new(&track.audio_path)) {
            Ok(source) => source,
            Err(error) => {
                failed += 1;
                consecutive_failures += 1;
                eprintln!("{}: {error}", track.audio_path);
                rows.push(serde_json::json!({
                    "path": track.audio_path,
                    "artist": track.artist,
                    "title": track.title,
                    "played": false,
                    "error": error,
                }));
                if consecutive_failures >= total {
                    break;
                }
                index = next_index(index, total, repeat, &mut stop_all);
                continue;
            }
        };
        consecutive_failures = 0;
        let duration = source
            .total_duration()
            .map(|d| d.as_secs_f64())
            .or(track.duration_seconds);
        let sink = Sink::try_new(&handle).map_err(|error| format!("audio sink error: {error}"))?;
        sink.set_volume(sink_volume);
        sink.set_speed(speed);
        sink.append(source);
        sink.play();
        if !cli.no_record_play {
            let _ = db.record_play(&track.audio_path);
        }
        played += 1;
        if !cli.json {
            println!(
                "▶ {} — {}{}",
                track.artist,
                track.title,
                duration
                    .map(|secs| format!(" ({})", format_time(secs)))
                    .unwrap_or_default()
            );
        }
        let (lines, translations) = if show_lyrics {
            load_lyrics(track, translation_lang.as_deref())
        } else {
            (Vec::new(), Vec::new())
        };
        let mut last_line: Option<usize> = None;
        let track_started = Instant::now();
        loop {
            if let Some(limit) = max_seconds {
                if started.elapsed().as_secs_f64() >= limit {
                    sink.stop();
                    stop_all = true;
                    break;
                }
            }
            let position = sink.get_pos().as_secs_f64();
            if show_lyrics {
                print_active_line(&lines, &translations, position, &mut last_line);
            }
            if sink.empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let played_seconds = track_started.elapsed().as_secs_f64();
        rows.push(serde_json::json!({
            "path": track.audio_path,
            "artist": track.artist,
            "title": track.title,
            "played": true,
            "duration_seconds": duration,
            "elapsed_seconds": played_seconds,
        }));
        if stop_all {
            break;
        }
        if repeat == 2 {
            continue;
        }
        index = next_index(index, total, repeat, &mut stop_all);
    }

    let elapsed = started.elapsed().as_secs_f64();
    if cli.json {
        println!(
            "{}",
            serde_json::json!({
                "played": played,
                "failed": failed,
                "elapsed_seconds": elapsed,
                "tracks": rows,
            })
        );
    } else if played > 0 {
        println!(
            "played {} track(s) in {} ({} failed)",
            played,
            format_time(elapsed),
            failed
        );
    }
    Ok(if played == 0 && failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn next_index(index: usize, total: usize, repeat: u8, stop_all: &mut bool) -> usize {
    if index + 1 < total {
        return index + 1;
    }
    if repeat == 1 {
        0
    } else {
        *stop_all = true;
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeat_parser_accepts_names_and_numbers() {
        assert_eq!(parse_repeat("off").unwrap(), 0);
        assert_eq!(parse_repeat("all").unwrap(), 1);
        assert_eq!(parse_repeat("one").unwrap(), 2);
        assert_eq!(parse_repeat("2").unwrap(), 2);
        assert!(parse_repeat("sometimes").is_err());
    }

    #[test]
    fn next_index_wraps_only_when_repeating_all() {
        let mut stop = false;
        assert_eq!(next_index(0, 3, 0, &mut stop), 1);
        assert!(!stop);
        assert_eq!(next_index(2, 3, 0, &mut stop), 0);
        assert!(stop);
        let mut stop = false;
        assert_eq!(next_index(2, 3, 1, &mut stop), 0);
        assert!(!stop);
    }

    #[test]
    fn formats_times() {
        assert_eq!(format_time(0.0), "0:00");
        assert_eq!(format_time(65.0), "1:05");
    }
}
