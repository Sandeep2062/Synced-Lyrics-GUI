//! Importing online playlist exports (Spotify / YouTube Music takeout)
//! and fuzzy-matching their entries against the local library.
//!
//! Accepted shapes: CSV with a header row (Spotify's `Playlist*.csv` and
//! YouTube Music's `liked_songs.csv` / playlist CSVs both qualify),
//! JSON exports (arrays of track objects, or Spotify's `YourLibrary.json`
//! with nested `track` objects), and plain-text `Artist - Title` lines.
//! Matching reuses the lyrics candidate scorer, so version noise
//! (remasters, feat. credits) and swapped artist/title rows behave the
//! same way they do everywhere else in the app.

use crate::matching::{score_candidate, Candidate};
use crate::model::Track;
use crate::providers::ProviderName;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OnlinePlaylistEntry {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_secs: Option<f64>,
    #[serde(default)]
    pub raw: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OnlinePlaylistMatch {
    pub entry: OnlinePlaylistEntry,
    pub matched_path: Option<String>,
    pub matched_title: String,
    pub matched_artist: String,
    pub score: f64,
    pub runner_up_score: f64,
    pub ambiguous: bool,
}

fn get_ci<'a>(value: &'a serde_json::Value, keys: &[&str]) -> Option<&'a serde_json::Value> {
    let object = value.as_object()?;
    for (key, candidate) in object {
        let normalized: String = key
            .to_ascii_lowercase()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();
        if keys.contains(&normalized.as_str()) {
            return Some(candidate);
        }
    }
    None
}

fn json_string(value: &serde_json::Value, keys: &[&str]) -> String {
    match get_ci(value, keys) {
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter_map(|item| {
                if let serde_json::Value::String(text) = item {
                    Some(text.clone())
                } else {
                    let name = json_string(item, &["name"]);
                    (!name.is_empty()).then_some(name)
                }
            })
            .collect::<Vec<_>>()
            .join(", "),
        Some(other) => json_string(other, &["name"]),
        None => String::new(),
    }
}

fn json_duration_secs(value: &serde_json::Value) -> Option<f64> {
    let raw = get_ci(
        value,
        &[
            "durationms",
            "duration_ms",
            "durationsecs",
            "duration",
            "lengthms",
            "length",
        ],
    )?;
    let number = raw.as_f64()?;
    let key_is_ms = ["durationms", "duration_ms", "lengthms"]
        .iter()
        .any(|needle| {
            value
                .as_object()
                .map(|object| {
                    object
                        .keys()
                        .any(|key| key.to_ascii_lowercase().replace('_', "") == *needle)
                })
                .unwrap_or(false)
        });
    if key_is_ms || number > 100_000.0 {
        Some(number / 1000.0)
    } else {
        Some(number)
    }
}

fn entry_from_json_object(value: &serde_json::Value) -> Option<OnlinePlaylistEntry> {
    // Spotify library JSON nests the real track under "track".
    let track_value = get_ci(value, &["track"]).filter(|nested| nested.is_object());
    let source = track_value.unwrap_or(value);
    let title = json_string(source, &["title", "trackname", "name", "song"]);
    let artist = {
        let direct = json_string(
            source,
            &["artist", "artistname", "artists", "creator", "performer"],
        );
        if direct.is_empty() {
            // {"artists": [{"name": ...}, ...]}
            get_ci(source, &["artists"])
                .and_then(|artists| artists.as_array())
                .map(|items| {
                    items
                        .iter()
                        .map(|item| json_string(item, &["name"]))
                        .filter(|name| !name.is_empty())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default()
        } else {
            direct
        }
    };
    let album = {
        let direct = json_string(source, &["album", "albumname"]);
        if direct.is_empty() {
            get_ci(source, &["album"])
                .map(|album| json_string(album, &["name"]))
                .unwrap_or_default()
        } else {
            direct
        }
    };
    if title.trim().is_empty() && artist.trim().is_empty() {
        return None;
    }
    Some(OnlinePlaylistEntry {
        title: title.trim().to_string(),
        artist: artist.trim().to_string(),
        album: album.trim().to_string(),
        duration_secs: json_duration_secs(source),
        raw: String::new(),
    })
}

fn collect_json_entries(value: &serde_json::Value, out: &mut Vec<OnlinePlaylistEntry>) {
    match value {
        serde_json::Value::Array(items) => {
            for item in items {
                collect_json_entries(item, out);
            }
        }
        serde_json::Value::Object(_) => {
            if let Some(entry) = entry_from_json_object(value) {
                out.push(entry);
                return;
            }
            if let Some(map) = value.as_object() {
                for child in map.values() {
                    collect_json_entries(child, out);
                }
            }
        }
        _ => {}
    }
}

/// Minimal RFC-4180-ish CSV reader (quotes, escaped quotes, CRLF,
/// embedded newlines) — enough for takeout exports without a new crate.
pub fn parse_csv_rows(text: &str) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(c);
            }
        } else {
            match c {
                '"' if field.is_empty() => in_quotes = true,
                ',' => {
                    row.push(std::mem::take(&mut field));
                }
                '\n' => {
                    row.push(std::mem::take(&mut field));
                    rows.push(std::mem::take(&mut row));
                }
                '\r' => {}
                _ => field.push(c),
            }
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    rows.into_iter()
        .filter(|row| row.iter().any(|cell| !cell.trim().is_empty()))
        .collect()
}

fn normalize_header(cell: &str) -> String {
    cell.to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect()
}

fn parse_duration_text(text: &str, header_is_ms: bool) -> Option<f64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if text.contains(':') {
        let mut total = 0.0f64;
        for part in text.split(':') {
            let value: f64 = part.trim().parse().ok()?;
            total = total * 60.0 + value;
        }
        return Some(total);
    }
    let value: f64 = text.parse().ok()?;
    if header_is_ms || value > 100_000.0 {
        Some(value / 1000.0)
    } else {
        Some(value)
    }
}

fn parse_csv_playlist(text: &str) -> Vec<OnlinePlaylistEntry> {
    let rows = parse_csv_rows(text);
    if rows.is_empty() {
        return Vec::new();
    }
    let header: Vec<String> = rows[0].iter().map(|cell| normalize_header(cell)).collect();
    let find = |needles: &[&str]| {
        header
            .iter()
            .position(|name| needles.contains(&name.as_str()))
    };
    let title_col = find(&["title", "trackname", "track", "name", "songname", "song"]);
    let artist_col = find(&["artist", "artistname", "artists", "creator", "performer"]);
    let album_col = find(&["album", "albumname", "albumtitle"]);
    let duration_col = find(&[
        "duration",
        "durationms",
        "durationsecs",
        "length",
        "lengthms",
    ]);
    let duration_is_ms = duration_col
        .map(|index| rows[0][index].to_ascii_lowercase().contains("ms"))
        .unwrap_or(false)
        || rows[0]
            .iter()
            .any(|cell| normalize_header(cell).contains("durationms"));
    let has_header = title_col.is_some() || artist_col.is_some();
    let (title_i, artist_i, album_i, duration_i) = if has_header {
        (
            title_col.unwrap_or(0),
            artist_col.unwrap_or(1),
            album_col,
            duration_col,
        )
    } else {
        (0, 1, None, None)
    };
    let data_rows: &[Vec<String>] = if has_header { &rows[1..] } else { &rows };
    data_rows
        .iter()
        .filter_map(|row| {
            let get = |index: usize| {
                row.get(index)
                    .map(|cell| cell.trim().to_string())
                    .unwrap_or_default()
            };
            let title = get(title_i);
            let artist = get(artist_i);
            if title.is_empty() && artist.is_empty() {
                return None;
            }
            Some(OnlinePlaylistEntry {
                duration_secs: duration_i.and_then(|index| {
                    row.get(index)
                        .and_then(|cell| parse_duration_text(cell, duration_is_ms))
                }),
                album: album_i.map(get).unwrap_or_default(),
                raw: row.join(", "),
                title,
                artist,
            })
        })
        .collect()
}

fn parse_text_playlist(text: &str) -> Vec<OnlinePlaylistEntry> {
    text.lines()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .map(|line| {
            if let Some(parsed) = crate::identify::parse_filename(line) {
                OnlinePlaylistEntry {
                    title: parsed.title,
                    artist: parsed.artist.unwrap_or_default(),
                    album: parsed.album.unwrap_or_default(),
                    duration_secs: None,
                    raw: line.to_string(),
                }
            } else {
                OnlinePlaylistEntry {
                    title: line.to_string(),
                    artist: String::new(),
                    album: String::new(),
                    duration_secs: None,
                    raw: line.to_string(),
                }
            }
        })
        .collect()
}

/// Parse an online playlist export (CSV/JSON/text) into entries.
pub fn parse_online_playlist(text: &str) -> Result<Vec<OnlinePlaylistEntry>, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("the playlist file is empty".to_string());
    }
    if trimmed.starts_with('[') || trimmed.starts_with('{') {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
            let mut entries = Vec::new();
            collect_json_entries(&value, &mut entries);
            if !entries.is_empty() {
                return Ok(entries);
            }
        }
    }
    if trimmed.contains(',') {
        let entries = parse_csv_playlist(text);
        if !entries.is_empty() {
            return Ok(entries);
        }
    }
    let entries = parse_text_playlist(text);
    if entries.is_empty() {
        return Err("no playlist entries could be read".to_string());
    }
    Ok(entries)
}

/// Fuzzy-match every entry against the library. A match needs the usual
/// candidate gates plus a small margin over the runner-up; close calls
/// are reported as ambiguous instead of guessing.
pub fn match_online_playlist(
    entries: &[OnlinePlaylistEntry],
    tracks: &[Track],
) -> Vec<OnlinePlaylistMatch> {
    entries
        .iter()
        .map(|entry| {
            let candidate = Candidate {
                title: entry.title.clone(),
                artist: entry.artist.clone(),
                album: (!entry.album.trim().is_empty()).then(|| entry.album.clone()),
                duration_seconds: entry.duration_secs,
                synced: None,
                plain: None,
                provider: ProviderName::Lrclib,
            };
            let mut scored: Vec<(f64, usize)> = tracks
                .iter()
                .enumerate()
                .map(|(index, track)| (score_candidate(track, &candidate).total, index))
                .collect();
            scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
            let best = scored.first().copied().unwrap_or((0.0, usize::MAX));
            let runner_up = scored.get(1).map(|(score, _)| *score).unwrap_or(0.0);
            let (matched_path, matched_title, matched_artist, ambiguous) =
                if best.1 != usize::MAX && !tracks.is_empty() {
                    let track = &tracks[best.1];
                    let score = score_candidate(track, &candidate);
                    if score.is_match() && best.0 - runner_up >= 0.03 {
                        (
                            Some(track.audio_path.clone()),
                            track.title.clone(),
                            track.artist.clone(),
                            false,
                        )
                    } else if score.is_match() {
                        (None, String::new(), String::new(), true)
                    } else {
                        (None, String::new(), String::new(), false)
                    }
                } else {
                    (None, String::new(), String::new(), false)
                };
            OnlinePlaylistMatch {
                entry: entry.clone(),
                matched_path,
                matched_title,
                matched_artist,
                score: best.0,
                runner_up_score: runner_up,
                ambiguous,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_spotify_style_csv() {
        let text =
            "Track Name,Artist Name,Album Name,Duration (ms)\n\"Hello, World\",Adele,25,295000\n";
        let entries = parse_online_playlist(text).expect("csv");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].title, "Hello, World");
        assert_eq!(entries[0].artist, "Adele");
        assert_eq!(entries[0].duration_secs, Some(295.0));
    }

    #[test]
    fn parses_youtube_duration_colon_form() {
        let text = "Title,Artist,Album,Duration\nSong One,The Band,Alb,3:30\n";
        let entries = parse_online_playlist(text).expect("csv");
        assert_eq!(entries[0].duration_secs, Some(210.0));
    }

    #[test]
    fn parses_json_array() {
        let text = r#"[{"title":"Song","artist":"Band","duration_ms":200000}]"#;
        let entries = parse_online_playlist(text).expect("json");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].duration_secs, Some(200.0));
    }

    #[test]
    fn parses_text_lines() {
        let entries = parse_online_playlist("Radiohead - Creep\n").expect("text");
        assert_eq!(entries[0].artist, "Radiohead");
        assert_eq!(entries[0].title, "Creep");
    }
}
