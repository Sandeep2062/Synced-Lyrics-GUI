//! Smart playlists: named, auto-updating track selections described by a
//! small rule set evaluated against the library's stored metadata (genre,
//! year, bitrate, loudness, word-timed lyrics) plus favorites and play
//! counts. Rules are AND-combined; empty/zero fields mean "any".

use crate::db::TrackMetadata;
use crate::model::{LyricsStatus, Track};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SmartRules {
    /// Substring match (case-insensitive) against the track's genre.
    #[serde(default)]
    pub genre_contains: String,
    /// Substring match against the artist.
    #[serde(default)]
    pub artist_contains: String,
    /// Substring match against the album.
    #[serde(default)]
    pub album_contains: String,
    /// 0 = any decade; otherwise e.g. 1990 matches years 1990..=1999.
    #[serde(default)]
    pub decade: i32,
    /// Inclusive year bounds; 0 = unbounded on that side.
    #[serde(default)]
    pub year_from: i32,
    #[serde(default)]
    pub year_to: i32,
    /// Minimum bitrate in kbps; 0 = any.
    #[serde(default)]
    pub min_bitrate_kbps: u32,
    /// Lossless container ext or >= 800 kbps.
    #[serde(default)]
    pub lossless_only: bool,
    /// "" = any; otherwise synced | plain | missing | suspicious.
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub favorites_only: bool,
    /// Only tracks whose lyrics carry word timings.
    #[serde(default)]
    pub word_only: bool,
    /// -1 = any play count; otherwise plays <= value (0 = never played).
    #[serde(default = "default_any_plays")]
    pub max_plays: i32,
    /// Minimum stored loudness (LUFS); 0.0 = any. Negative values are
    /// typical (e.g. -20.0 keeps tracks quieter than -20 LUFS).
    #[serde(default)]
    pub min_loudness_lufs: f64,
    /// Minimum user rating (1..=5 stars); 0 = any, including unrated.
    /// Unrated tracks never satisfy a positive minimum.
    #[serde(default)]
    pub min_rating: i32,
}

fn default_any_plays() -> i32 {
    -1
}

impl Default for SmartRules {
    fn default() -> Self {
        Self {
            genre_contains: String::new(),
            artist_contains: String::new(),
            album_contains: String::new(),
            decade: 0,
            year_from: 0,
            year_to: 0,
            min_bitrate_kbps: 0,
            lossless_only: false,
            status: String::new(),
            favorites_only: false,
            word_only: false,
            max_plays: -1,
            min_loudness_lufs: 0.0,
            min_rating: 0,
        }
    }
}

impl SmartRules {
    pub fn is_empty(&self) -> bool {
        self == &SmartRules::default()
    }

    /// Human-readable one-line summary for lists and CLI output.
    pub fn describe(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if !self.genre_contains.trim().is_empty() {
            parts.push(format!("genre ~ {}", self.genre_contains.trim()));
        }
        if !self.artist_contains.trim().is_empty() {
            parts.push(format!("artist ~ {}", self.artist_contains.trim()));
        }
        if !self.album_contains.trim().is_empty() {
            parts.push(format!("album ~ {}", self.album_contains.trim()));
        }
        if self.decade != 0 {
            parts.push(format!("{}s", self.decade));
        } else {
            if self.year_from != 0 && self.year_to != 0 {
                parts.push(format!("{}-{}", self.year_from, self.year_to));
            } else if self.year_from != 0 {
                parts.push(format!(">= {}", self.year_from));
            } else if self.year_to != 0 {
                parts.push(format!("<= {}", self.year_to));
            }
        }
        if self.min_bitrate_kbps > 0 {
            parts.push(format!(">= {} kbps", self.min_bitrate_kbps));
        }
        if self.lossless_only {
            parts.push("lossless".into());
        }
        let status = self.status.trim().to_ascii_lowercase();
        if !status.is_empty() && status != "any" {
            parts.push(format!("lyrics: {status}"));
        }
        if self.favorites_only {
            parts.push("favorites only".into());
        }
        if self.word_only {
            parts.push("word-synced".into());
        }
        if self.max_plays >= 0 {
            if self.max_plays == 0 {
                parts.push("never played".into());
            } else {
                parts.push(format!("plays <= {}", self.max_plays));
            }
        }
        if self.min_loudness_lufs != 0.0 {
            parts.push(format!("loudness >= {:.0} LUFS", self.min_loudness_lufs));
        }
        if self.min_rating > 0 {
            parts.push(format!("rated >= {}★", self.min_rating));
        }
        if parts.is_empty() {
            "whole library".into()
        } else {
            parts.join(" · ")
        }
    }
}

fn contains_ci(haystack: &str, needle: &str) -> bool {
    let needle = needle.trim();
    needle.is_empty()
        || haystack
            .to_ascii_lowercase()
            .contains(&needle.to_ascii_lowercase())
}

pub fn is_lossless(track: &Track, metadata: Option<&TrackMetadata>) -> bool {
    let lossless_ext = track.audio_path.rsplit('.').next().is_some_and(|ext| {
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "flac" | "wav" | "wave" | "ape" | "wv" | "aiff" | "aif"
        )
    });
    lossless_ext
        || metadata
            .and_then(|m| m.bitrate_kbps)
            .is_some_and(|kbps| kbps >= 800)
}

/// Whether one track satisfies every set rule.
pub fn track_matches_smart(
    track: &Track,
    metadata: Option<&TrackMetadata>,
    is_favorite: bool,
    play_count: i64,
    rating: i32,
    rules: &SmartRules,
) -> bool {
    if !contains_ci(
        metadata.and_then(|m| m.genre.as_deref()).unwrap_or(""),
        &rules.genre_contains,
    ) {
        return false;
    }
    if !contains_ci(&track.artist, &rules.artist_contains) {
        return false;
    }
    if !contains_ci(&track.album, &rules.album_contains) {
        return false;
    }
    let year = metadata.and_then(|m| m.year).unwrap_or(0);
    if rules.decade != 0 && (year < rules.decade || year > rules.decade + 9) {
        return false;
    }
    if rules.year_from != 0 && year < rules.year_from {
        return false;
    }
    if rules.year_to != 0 && year > rules.year_to {
        return false;
    }
    if rules.min_bitrate_kbps > 0 {
        let bitrate = metadata.and_then(|m| m.bitrate_kbps).unwrap_or(0);
        if bitrate < rules.min_bitrate_kbps {
            return false;
        }
    }
    if rules.lossless_only && !is_lossless(track, metadata) {
        return false;
    }
    let status = rules.status.trim().to_ascii_lowercase();
    if !status.is_empty() && status != "any" {
        let matches = match status.as_str() {
            "synced" => track.status == LyricsStatus::Synced,
            "plain" => track.status == LyricsStatus::Plain,
            "missing" => track.status == LyricsStatus::Missing,
            "suspicious" | "audit" => track.status == LyricsStatus::Suspicious,
            _ => true,
        };
        if !matches {
            return false;
        }
    }
    if rules.favorites_only && !is_favorite {
        return false;
    }
    if rules.word_only && !metadata.is_some_and(|m| m.has_word_timings) {
        return false;
    }
    if rules.max_plays >= 0 && play_count > i64::from(rules.max_plays) {
        return false;
    }
    if rules.min_loudness_lufs != 0.0 {
        let loudness = metadata.and_then(|m| m.loudness_lufs).unwrap_or(0.0);
        if loudness < rules.min_loudness_lufs {
            return false;
        }
    }
    // min_rating 0 = any (including unrated); a positive minimum never
    // matches an unrated track (rating 0).
    !(rules.min_rating > 0 && rating < rules.min_rating)
}

/// Rank "similar" tracks for auto-continue radio: same artist scores
/// highest, then same genre, same decade, highly rated, and synced
/// lyrics. The current track and everything in `exclude` (recently
/// played) are skipped. Returns at most `limit` paths, best first;
/// ties break by path so the pick is deterministic for a given library.
pub fn radio_candidates(
    current: &Track,
    tracks: &[Track],
    metadata: &HashMap<String, TrackMetadata>,
    ratings: &HashMap<String, i32>,
    exclude: &HashSet<String>,
    limit: usize,
) -> Vec<String> {
    let current_meta = metadata.get(&current.audio_path);
    let current_genre = current_meta
        .and_then(|m| m.genre.as_deref())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let current_decade = current_meta
        .and_then(|m| m.year)
        .filter(|y| *y > 0)
        .map(|y| (y / 10) * 10);
    let mut scored: Vec<(i32, String)> = Vec::new();
    for track in tracks {
        if track.audio_path == current.audio_path || exclude.contains(&track.audio_path) {
            continue;
        }
        let mut score = 0i32;
        if !current.artist.trim().is_empty()
            && track.artist.eq_ignore_ascii_case(current.artist.trim())
        {
            score += 3;
        }
        let meta = metadata.get(&track.audio_path);
        let genre = meta
            .and_then(|m| m.genre.as_deref())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !current_genre.is_empty() && genre == current_genre {
            score += 2;
        }
        if let (Some(want), Some(year)) =
            (current_decade, meta.and_then(|m| m.year).filter(|y| *y > 0))
        {
            if (year / 10) * 10 == want {
                score += 1;
            }
        }
        if ratings.get(&track.audio_path).copied().unwrap_or(0) >= 4 {
            score += 1;
        }
        if track.status == LyricsStatus::Synced {
            score += 1;
        }
        if score > 0 {
            scored.push((score, track.audio_path.clone()));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.truncate(limit);
    scored.into_iter().map(|(_, path)| path).collect()
}

/// Evaluate a smart playlist over the whole library, returning matching
/// audio paths in library order.
pub fn evaluate_smart(
    tracks: &[Track],
    metadata: &HashMap<String, TrackMetadata>,
    favorites: &HashSet<String>,
    play_counts: &HashMap<String, i64>,
    ratings: &HashMap<String, i32>,
    rules: &SmartRules,
) -> Vec<String> {
    tracks
        .iter()
        .filter(|track| {
            track_matches_smart(
                track,
                metadata.get(&track.audio_path),
                favorites.contains(&track.audio_path),
                play_counts.get(&track.audio_path).copied().unwrap_or(0),
                ratings.get(&track.audio_path).copied().unwrap_or(0),
                rules,
            )
        })
        .map(|track| track.audio_path.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Track;

    fn track(path: &str, artist: &str, album: &str, status: LyricsStatus) -> Track {
        Track {
            audio_path: path.into(),
            lrc_path: String::new(),
            artist: artist.into(),
            title: "Song".into(),
            album: album.into(),
            duration_seconds: Some(200.0),
            status,
            mtime: None,
            last_checked: None,
            suspicious_reason: None,
            lyrics_offset_ms: 0,
            audit_approved: false,
        }
    }

    fn meta(path: &str, genre: &str, year: i32, bitrate: u32) -> (String, TrackMetadata) {
        (
            path.into(),
            TrackMetadata {
                audio_path: path.into(),
                genre: Some(genre.into()),
                year: Some(year),
                bitrate_kbps: Some(bitrate),
                ..Default::default()
            },
        )
    }

    #[test]
    fn decade_and_genre_rules_combine() {
        let tracks = vec![
            track("/m/a.flac", "Nirvana", "Nevermind", LyricsStatus::Synced),
            track("/m/b.mp3", "Nirvana", "In Utero", LyricsStatus::Synced),
            track(
                "/m/c.flac",
                "Oasis",
                "Definitely Maybe",
                LyricsStatus::Plain,
            ),
        ];
        let metadata: HashMap<String, TrackMetadata> = [
            meta("/m/a.flac", "Grunge", 1991, 900),
            meta("/m/b.mp3", "Grunge", 1993, 192),
            meta("/m/c.flac", "Britpop", 1994, 1000),
        ]
        .into_iter()
        .collect();
        let rules = SmartRules {
            decade: 1990,
            genre_contains: "grunge".into(),
            min_bitrate_kbps: 320,
            ..Default::default()
        };
        let paths = evaluate_smart(
            &tracks,
            &metadata,
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            &rules,
        );
        assert_eq!(paths, vec!["/m/a.flac".to_string()]);
        assert!(rules.describe().contains("1990s"));
    }

    #[test]
    fn never_played_synced_favorites_and_word_rules() {
        let tracks = vec![
            track("/m/a.mp3", "A", "", LyricsStatus::Synced),
            track("/m/b.mp3", "B", "", LyricsStatus::Synced),
            track("/m/c.mp3", "C", "", LyricsStatus::Plain),
        ];
        let mut metadata: HashMap<String, TrackMetadata> = HashMap::new();
        metadata.insert(
            "/m/a.mp3".into(),
            TrackMetadata {
                audio_path: "/m/a.mp3".into(),
                has_word_timings: true,
                ..Default::default()
            },
        );
        let favorites: HashSet<String> =
            ["/m/a.mp3".into(), "/m/b.mp3".into()].into_iter().collect();
        let play_counts: HashMap<String, i64> = [("/m/b.mp3".to_string(), 3)].into_iter().collect();
        let rules = SmartRules {
            status: "synced".into(),
            favorites_only: true,
            word_only: true,
            max_plays: 0,
            ..Default::default()
        };
        let paths = evaluate_smart(
            &tracks,
            &metadata,
            &favorites,
            &play_counts,
            &HashMap::new(),
            &rules,
        );
        assert_eq!(paths, vec!["/m/a.mp3".to_string()]);
    }

    #[test]
    fn empty_rules_match_everything_and_describe_says_so() {
        let rules = SmartRules::default();
        assert!(rules.is_empty());
        assert_eq!(rules.describe(), "whole library");
        let tracks = vec![track("/m/a.mp3", "A", "", LyricsStatus::Missing)];
        let paths = evaluate_smart(
            &tracks,
            &HashMap::new(),
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            &rules,
        );
        assert_eq!(paths.len(), 1);
    }

    #[test]
    fn radio_ranks_same_artist_genre_and_rated_first() {
        let tracks = vec![
            track("/m/cur.mp3", "Alpha", "", LyricsStatus::Synced),
            track("/m/same-artist.mp3", "Alpha", "", LyricsStatus::Plain),
            track("/m/same-genre.mp3", "Beta", "", LyricsStatus::Plain),
            track("/m/unrelated.mp3", "Gamma", "", LyricsStatus::Missing),
            track("/m/recent.mp3", "Alpha", "", LyricsStatus::Synced),
        ];
        let metadata: HashMap<String, TrackMetadata> = [
            meta("/m/cur.mp3", "Rock", 1992, 320),
            meta("/m/same-genre.mp3", "Rock", 2005, 320),
        ]
        .into_iter()
        .collect();
        let ratings: HashMap<String, i32> =
            [("/m/same-genre.mp3".to_string(), 5)].into_iter().collect();
        let exclude: HashSet<String> = ["/m/recent.mp3".to_string()].into_iter().collect();
        let picks = radio_candidates(&tracks[0], &tracks, &metadata, &ratings, &exclude, 10);
        // same-artist (3) outranks same-genre+rated (2+1); unrelated (0)
        // and excluded/recent never appear.
        assert_eq!(
            picks.first().map(String::as_str),
            Some("/m/same-artist.mp3")
        );
        assert!(picks.contains(&"/m/same-genre.mp3".to_string()));
        assert!(!picks.contains(&"/m/unrelated.mp3".to_string()));
        assert!(!picks.contains(&"/m/recent.mp3".to_string()));
        assert!(!picks.contains(&"/m/cur.mp3".to_string()));
    }

    #[test]
    fn min_rating_rule_matches_only_rated_tracks() {
        let tracks = vec![
            track("/m/a.mp3", "A", "", LyricsStatus::Synced),
            track("/m/b.mp3", "B", "", LyricsStatus::Synced),
            track("/m/c.mp3", "C", "", LyricsStatus::Synced),
        ];
        // a: 5★, b: 2★, c: unrated.
        let ratings: HashMap<String, i32> =
            [("/m/a.mp3".to_string(), 5), ("/m/b.mp3".to_string(), 2)]
                .into_iter()
                .collect();
        let rules = SmartRules {
            min_rating: 4,
            ..Default::default()
        };
        let paths = evaluate_smart(
            &tracks,
            &HashMap::new(),
            &HashSet::new(),
            &HashMap::new(),
            &ratings,
            &rules,
        );
        assert_eq!(paths, vec!["/m/a.mp3".to_string()]);
        assert!(rules.describe().contains("rated >= 4★"));
        // min_rating 0 = any, including unrated.
        let any = SmartRules::default();
        assert_eq!(
            evaluate_smart(
                &tracks,
                &HashMap::new(),
                &HashSet::new(),
                &HashMap::new(),
                &ratings,
                &any,
            )
            .len(),
            3
        );
    }

    #[test]
    fn rules_round_trip_through_json() {
        let rules = SmartRules {
            genre_contains: "rock".into(),
            decade: 1980,
            max_plays: 0,
            ..Default::default()
        };
        let json = serde_json::to_string(&rules).unwrap();
        let back: SmartRules = serde_json::from_str(&json).unwrap();
        assert_eq!(back, rules);
        // Older stored JSON without newer fields still parses.
        let legacy: SmartRules = serde_json::from_str(r#"{"genre_contains":"jazz"}"#).unwrap();
        assert_eq!(legacy.genre_contains, "jazz");
        assert_eq!(legacy.max_plays, -1);
    }
}
