//! Listening insights from the play-history rows the app already
//! records (one row per playback start — no skip/completion data
//! exists, so everything here is play counts and recency).

use crate::db::TrackMetadata;
use crate::model::Track;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct InsightRank {
    pub label: String,
    pub detail: String,
    pub plays: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ListeningInsights {
    pub total_tracks: usize,
    pub total_plays: i64,
    pub unique_tracks_played: usize,
    pub never_played: usize,
    pub plays_last_30_days: i64,
    pub active_days: usize,
    pub current_streak_days: usize,
    /// Rough total: sum(duration × plays). Plays are recorded at start,
    /// so this overstates short/skipped listens.
    pub estimated_minutes: f64,
    pub top_tracks: Vec<InsightRank>,
    pub top_artists: Vec<InsightRank>,
    pub top_albums: Vec<InsightRank>,
    pub top_genres: Vec<InsightRank>,
    pub top_decades: Vec<InsightRank>,
    /// Favorite paths with zero plays.
    pub forgotten_favorites: Vec<String>,
    /// `"Artist — Album"` groups with tracks but no plays at all.
    pub unplayed_albums: Vec<String>,
}

/// Per-day play counts for the last `days` days ending today (UTC),
/// zero-filled, oldest first. Each entry is `(day_number, plays)` where
/// `day_number = unix_ts / 86400` — the same bucketing insights use for
/// streaks. Powers the listening-activity sparkline/heatmap.
pub fn daily_play_counts(
    play_events: &[(String, i64)],
    now_unix: i64,
    days: usize,
) -> Vec<(i64, i32)> {
    if days == 0 {
        return Vec::new();
    }
    let today = now_unix.div_euclid(86_400);
    let start = today - days as i64 + 1;
    let mut counts: HashMap<i64, i32> = HashMap::new();
    for (_, played_at) in play_events {
        let day = played_at.div_euclid(86_400);
        if (start..=today).contains(&day) {
            *counts.entry(day).or_default() += 1;
        }
    }
    (start..=today)
        .map(|day| (day, counts.get(&day).copied().unwrap_or(0)))
        .collect()
}

/// Total plays on the busiest day in a `(day, count)` series (0 when empty).
pub fn busiest_day(series: &[(i64, i32)]) -> i32 {
    series.iter().map(|(_, count)| *count).max().unwrap_or(0)
}

fn top_ranked(
    counts: &HashMap<String, i64>,
    detail_of: &dyn Fn(&str) -> String,
    limit: usize,
) -> Vec<InsightRank> {
    let mut rows: Vec<InsightRank> = counts
        .iter()
        .map(|(label, plays)| InsightRank {
            label: label.clone(),
            detail: detail_of(label),
            plays: *plays,
        })
        .collect();
    rows.sort_by(|a, b| b.plays.cmp(&a.plays).then_with(|| a.label.cmp(&b.label)));
    rows.truncate(limit);
    rows
}

/// Aggregate insights from tracks, rich metadata, favorites, and
/// `(audio_path, played_at_unix)` rows from the history table.
pub fn compute_insights(
    tracks: &[Track],
    metadata: &HashMap<String, TrackMetadata>,
    favorites: &HashSet<String>,
    play_events: &[(String, i64)],
    now_unix: i64,
) -> ListeningInsights {
    let mut plays_by_path: HashMap<String, i64> = HashMap::new();
    let mut artists: HashMap<String, i64> = HashMap::new();
    let mut albums: HashMap<String, i64> = HashMap::new();
    let mut genres: HashMap<String, i64> = HashMap::new();
    let mut decades: HashMap<String, i64> = HashMap::new();
    let track_by_path: HashMap<&str, &Track> = tracks
        .iter()
        .map(|track| (track.audio_path.as_str(), track))
        .collect();
    let mut active_day_numbers: HashSet<i64> = HashSet::new();
    let mut plays_last_30_days: i64 = 0;
    let cutoff = now_unix - 30 * 86_400;

    for (path, played_at) in play_events {
        *plays_by_path.entry(path.clone()).or_default() += 1;
        if *played_at >= cutoff {
            plays_last_30_days += 1;
        }
        active_day_numbers.insert(played_at.div_euclid(86_400));
        let Some(track) = track_by_path.get(path.as_str()) else {
            continue;
        };
        *artists.entry(track.artist.clone()).or_default() += 1;
        let album_label = format!("{} — {}", track.artist, track.album);
        *albums.entry(album_label).or_default() += 1;
        if let Some(meta) = metadata.get(path) {
            if let Some(genre) = &meta.genre {
                if !genre.trim().is_empty() {
                    *genres.entry(genre.clone()).or_default() += 1;
                }
            }
            if let Some(year) = meta.year {
                if year > 0 {
                    let decade = format!("{}s", (year / 10) * 10);
                    *decades.entry(decade).or_default() += 1;
                }
            }
        }
    }

    let total_plays: i64 = plays_by_path.values().sum();
    let unique_tracks_played = plays_by_path
        .keys()
        .filter(|path| track_by_path.contains_key(path.as_str()))
        .count();
    let never_played = tracks
        .iter()
        .filter(|track| !plays_by_path.contains_key(&track.audio_path))
        .count();
    let estimated_minutes: f64 = tracks
        .iter()
        .map(|track| {
            let plays = plays_by_path.get(&track.audio_path).copied().unwrap_or(0) as f64;
            track.duration_seconds.unwrap_or(0.0) * plays / 60.0
        })
        .sum();

    let mut streak = 0usize;
    let today = now_unix.div_euclid(86_400);
    if let Some(latest) = active_day_numbers.iter().max().copied() {
        // A "current" streak only counts when the last play was today
        // or yesterday; older activity is history, not a streak.
        let mut day = latest;
        if latest < today - 1 {
            day = latest + 1; // first iteration misses -> streak stays 0
        }
        loop {
            if active_day_numbers.contains(&day) {
                streak += 1;
                day -= 1;
            } else {
                break;
            }
        }
    }

    let empty_detail = |_: &str| String::new();
    let top_tracks = {
        let mut counts: HashMap<String, i64> = HashMap::new();
        for (path, plays) in &plays_by_path {
            if let Some(track) = track_by_path.get(path.as_str()) {
                counts.insert(format!("{} — {}", track.artist, track.title), *plays);
            }
        }
        top_ranked(&counts, &empty_detail, 10)
    };

    let forgotten_favorites: Vec<String> = favorites
        .iter()
        .filter(|path| !plays_by_path.contains_key(path.as_str()))
        .filter(|path| track_by_path.contains_key(path.as_str()))
        .cloned()
        .collect();

    let mut album_groups: HashMap<String, usize> = HashMap::new();
    for track in tracks {
        *album_groups
            .entry(format!("{} — {}", track.artist, track.album))
            .or_default() += 1;
    }
    let mut unplayed_albums: Vec<String> = album_groups
        .into_iter()
        .filter(|(label, _)| !albums.contains_key(label))
        .map(|(label, _)| label)
        .collect();
    unplayed_albums.sort();

    ListeningInsights {
        total_tracks: tracks.len(),
        total_plays,
        unique_tracks_played,
        never_played,
        plays_last_30_days,
        active_days: active_day_numbers.len(),
        current_streak_days: streak,
        estimated_minutes,
        top_tracks,
        top_artists: top_ranked(&artists, &empty_detail, 10),
        top_albums: top_ranked(&albums, &empty_detail, 10),
        top_genres: top_ranked(&genres, &empty_detail, 10),
        top_decades: top_ranked(&decades, &empty_detail, 10),
        forgotten_favorites,
        unplayed_albums,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(path: &str, artist: &str, title: &str, album: &str) -> Track {
        Track {
            audio_path: path.to_string(),
            lrc_path: format!("{path}.lrc"),
            artist: artist.to_string(),
            title: title.to_string(),
            album: album.to_string(),
            duration_seconds: Some(180.0),
            status: crate::model::LyricsStatus::Synced,
            mtime: None,
            last_checked: None,
            suspicious_reason: None,
            lyrics_offset_ms: 0,
            audit_approved: false,
        }
    }

    #[test]
    fn aggregates_counts_and_forgotten_favorites() {
        let tracks = vec![
            track("/a.flac", "Band", "One", "Alb"),
            track("/b.flac", "Band", "Two", "Alb"),
        ];
        let now = 200 * 86_400;
        let events = vec![
            ("/a.flac".to_string(), now),
            ("/a.flac".to_string(), now - 86_400),
            ("/a.flac".to_string(), now - 2 * 86_400),
        ];
        let favorites: HashSet<String> = ["/b.flac".to_string()].into_iter().collect();
        let insights = compute_insights(&tracks, &HashMap::new(), &favorites, &events, now);
        assert_eq!(insights.total_plays, 3);
        assert_eq!(insights.unique_tracks_played, 1);
        assert_eq!(insights.never_played, 1);
        assert_eq!(insights.current_streak_days, 3);
        assert_eq!(insights.forgotten_favorites, vec!["/b.flac".to_string()]);
        assert_eq!(insights.top_artists[0].label, "Band");
        // duration 180s × 3 plays / 60 = 9 minutes.
        assert!((insights.estimated_minutes - 9.0).abs() < 1e-9);
    }

    #[test]
    fn daily_counts_are_zero_filled_and_windowed() {
        let now = 200 * 86_400 + 3600;
        let events = vec![
            ("/a.flac".to_string(), now),
            ("/a.flac".to_string(), now - 86_400),
            ("/b.flac".to_string(), now - 86_400),
            ("/c.flac".to_string(), now - 30 * 86_400), // outside a 7-day window
        ];
        let week = daily_play_counts(&events, now, 7);
        assert_eq!(week.len(), 7);
        assert_eq!(week.first().map(|d| d.0), Some(200 - 6));
        assert_eq!(week.last().map(|d| d.1), Some(1));
        assert_eq!(week[5].1, 2);
        assert_eq!(busiest_day(&week), 2);
        assert_eq!(busiest_day(&[]), 0);
        assert!(daily_play_counts(&events, now, 0).is_empty());
    }
}
