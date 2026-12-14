//! Tag & audio health: the metadata counterpart of the lyrics Health
//! dashboard. Where [`crate::health`] audits `.lrc` content, this module
//! audits the audio files' own tags and basic audio facts (bitrate,
//! loudness coverage, artwork) across the whole library, and proposes
//! previewable fixes — most of them local tag patches that the existing
//! snapshot/undo machinery can reverse.

use crate::db::TrackMetadata;
use crate::model::Track;
use crate::tags::{filename_tag_patch, AudioTags, CoverAction, ReplayGainValues, TagPatch};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TagHealthCategory {
    MissingField,
    InvalidField,
    InconsistentAlbum,
    DuplicateTrackNumber,
    MissingCover,
    InconsistentCover,
    OversizedCover,
    LowBitrate,
    MissingLoudness,
    UnreadableAudio,
}

impl TagHealthCategory {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::MissingField => "missing_field",
            Self::InvalidField => "invalid_field",
            Self::InconsistentAlbum => "inconsistent_album",
            Self::DuplicateTrackNumber => "duplicate_track_number",
            Self::MissingCover => "missing_cover",
            Self::InconsistentCover => "inconsistent_cover",
            Self::OversizedCover => "oversized_cover",
            Self::LowBitrate => "low_bitrate",
            Self::MissingLoudness => "missing_loudness",
            Self::UnreadableAudio => "unreadable_audio",
        }
    }

    pub fn display_label(&self) -> &'static str {
        match self {
            Self::MissingField => "Missing Tag",
            Self::InvalidField => "Invalid Tag",
            Self::InconsistentAlbum => "Inconsistent Album",
            Self::DuplicateTrackNumber => "Duplicate Track #",
            Self::MissingCover => "Missing Cover",
            Self::InconsistentCover => "Mixed Covers",
            Self::OversizedCover => "Huge Cover",
            Self::LowBitrate => "Low Bitrate",
            Self::MissingLoudness => "No Loudness",
            Self::UnreadableAudio => "Unreadable",
        }
    }
}

/// One tag/audio problem on one file, with an optional local fix.
#[derive(Debug, Clone, PartialEq)]
pub struct TagHealthIssue {
    pub audio_path: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub category: TagHealthCategory,
    /// The field involved (`album_artist`, `cover`, `bitrate`, …).
    pub field: String,
    pub reason: String,
    /// Local, previewable fix available (tag patch, cover optimize, or
    /// loudness measure) — network lookups are never marked safe.
    pub is_safe: bool,
    pub suggested_patch: Option<TagPatch>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagHealthStats {
    pub total_tracks: usize,
    pub tracks_with_issues: usize,
    pub missing_fields: usize,
    pub invalid_fields: usize,
    pub inconsistent_albums: usize,
    pub duplicate_track_numbers: usize,
    pub missing_covers: usize,
    pub inconsistent_covers: usize,
    pub oversized_covers: usize,
    pub low_bitrates: usize,
    pub missing_loudness: usize,
    pub unreadable_audio: usize,
    pub safe_fixes: usize,
}

/// Everything the audit needs about one file, gathered by
/// [`load_tag_health_inputs`] (or built by hand in tests).
#[derive(Debug, Clone, PartialEq)]
pub struct TagHealthInput {
    pub track: Track,
    pub tags: AudioTags,
    pub metadata: Option<TrackMetadata>,
    pub file_exists: bool,
    /// FNV-1a hash of the embedded cover bytes; distinguishes rows within
    /// an album without keeping image data around.
    pub cover_hash: Option<u64>,
    pub replay_gain: ReplayGainValues,
}

impl Default for TagHealthInput {
    fn default() -> Self {
        Self {
            track: Track {
                audio_path: String::new(),
                lrc_path: String::new(),
                artist: String::new(),
                title: String::new(),
                album: String::new(),
                duration_seconds: None,
                status: crate::model::LyricsStatus::Missing,
                mtime: None,
                last_checked: None,
                suspicious_reason: None,
                lyrics_offset_ms: 0,
                audit_approved: false,
            },
            tags: AudioTags::default(),
            metadata: None,
            file_exists: true,
            cover_hash: None,
            replay_gain: ReplayGainValues::default(),
        }
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Read tags, cover hashes, and ReplayGain tags for every track the audit
/// will judge. Unreadable files come back with default tags and are
/// flagged by the audit itself (missing duration / unreadable probe).
pub fn load_tag_health_inputs(
    tracks: &[Track],
    metadata: &HashMap<String, TrackMetadata>,
) -> Vec<TagHealthInput> {
    tracks
        .iter()
        .map(|track| {
            let tags = crate::tags::read_tags(&track.audio_path).unwrap_or_default();
            let cover_hash =
                crate::tags::read_cover_bytes(&track.audio_path).map(|bytes| fnv1a(&bytes));
            TagHealthInput {
                track: track.clone(),
                tags,
                metadata: metadata.get(&track.audio_path).cloned(),
                file_exists: Path::new(&track.audio_path).is_file(),
                cover_hash,
                replay_gain: crate::tags::read_replay_gain(&track.audio_path).unwrap_or_default(),
            }
        })
        .collect()
}

fn group_key(input: &TagHealthInput) -> String {
    let artist = if input.tags.album_artist.trim().is_empty() {
        input.tags.artist.trim()
    } else {
        input.tags.album_artist.trim()
    };
    format!(
        "{}\n{}",
        crate::matching::normalize_title(artist),
        crate::matching::normalize_title(input.tags.album.trim())
    )
}

fn majority(values: &[String]) -> Option<String> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for value in values {
        if !value.trim().is_empty() {
            *counts.entry(value.as_str()).or_default() += 1;
        }
    }
    counts
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(b.0)))
        .map(|(value, _)| value.to_string())
}

fn is_lossy(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "mp3" | "aac" | "m4a" | "ogg" | "opus" | "wma"
            )
        })
        .unwrap_or(false)
}

/// Audit every input and return `(stats, issues)`. Album-level checks
/// (inconsistent fields/covers, duplicate track numbers) group by
/// normalized album-artist + album, mirroring how players group albums.
pub fn audit_tag_health(inputs: &[TagHealthInput]) -> (TagHealthStats, Vec<TagHealthIssue>) {
    let mut stats = TagHealthStats {
        total_tracks: inputs.len(),
        ..Default::default()
    };
    let mut issues: Vec<TagHealthIssue> = Vec::new();
    let mut push = |input: &TagHealthInput,
                    category: TagHealthCategory,
                    field: &str,
                    reason: String,
                    is_safe: bool,
                    suggested_patch: Option<TagPatch>| {
        if is_safe {
            stats.safe_fixes += 1;
        }
        issues.push(TagHealthIssue {
            audio_path: input.track.audio_path.clone(),
            title: input.track.title.clone(),
            artist: input.track.artist.clone(),
            album: input.track.album.clone(),
            category,
            field: field.to_string(),
            reason,
            is_safe,
            suggested_patch,
        });
    };

    // Album groups first: majority values become the suggested fixes for
    // per-track missing/inconsistent fields below.
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, input) in inputs.iter().enumerate() {
        if !input.tags.album.trim().is_empty() {
            groups.entry(group_key(input)).or_default().push(index);
        }
    }
    let mut majority_patch: HashMap<usize, TagPatch> = HashMap::new();
    let mut group_cover_hashes: HashMap<String, HashSet<u64>> = HashMap::new();
    let mut duplicate_positions: HashSet<usize> = HashSet::new();
    for (key, members) in &groups {
        let album_artists: Vec<String> = members
            .iter()
            .filter_map(|&i| {
                let value = inputs[i].tags.album_artist.trim();
                (!value.is_empty()).then(|| value.to_string())
            })
            .collect();
        let years: Vec<String> = members
            .iter()
            .filter_map(|&i| inputs[i].tags.year.map(|y| y.to_string()))
            .collect();
        let genres: Vec<String> = members
            .iter()
            .filter_map(|&i| {
                let value = inputs[i].tags.genre.trim();
                (!value.is_empty()).then(|| value.to_string())
            })
            .collect();
        let maj_artist = majority(&album_artists);
        let maj_year = majority(&years);
        let maj_genre = majority(&genres);
        let mut seen_positions: HashMap<(u32, u32), usize> = HashMap::new();
        for &i in members {
            let input = &inputs[i];
            let mut patch = TagPatch::default();
            if input.tags.album_artist.trim().is_empty() {
                if let Some(value) = &maj_artist {
                    patch.album_artist = Some(value.clone());
                } else if !input.tags.artist.trim().is_empty() {
                    patch.album_artist = Some(input.tags.artist.clone());
                }
            }
            if input.tags.year.is_none() {
                if let Some(value) = &maj_year {
                    patch.year = Some(value.parse::<u32>().ok());
                }
            }
            if input.tags.genre.trim().is_empty() {
                if let Some(value) = &maj_genre {
                    patch.genre = Some(value.clone());
                }
            }
            if !patch.is_empty() {
                majority_patch.insert(i, patch);
            }
            if let Some(hash) = input.cover_hash {
                group_cover_hashes
                    .entry(key.clone())
                    .or_default()
                    .insert(hash);
            }
            if let Some(track_number) = input.tags.track_number {
                let disc = input.tags.disc_number.unwrap_or(1);
                let position = (disc, track_number);
                match seen_positions.entry(position) {
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        slot.insert(i);
                    }
                    std::collections::hash_map::Entry::Occupied(_) => {
                        duplicate_positions.insert(i);
                    }
                }
            }
        }
    }

    for (index, input) in inputs.iter().enumerate() {
        let tags = &input.tags;
        let track = &input.track;

        if !input.file_exists
            || track
                .duration_seconds
                .map(|duration| duration <= 0.0)
                .unwrap_or(true)
        {
            stats.unreadable_audio += 1;
            push(
                input,
                TagHealthCategory::UnreadableAudio,
                "audio",
                if input.file_exists {
                    "No readable duration — the file may be corrupt or truncated".to_string()
                } else {
                    "Audio file is missing on disk".to_string()
                },
                false,
                None,
            );
        }

        let filename_patch = filename_tag_patch(Path::new(&track.audio_path));
        let mut missing_patch = majority_patch.get(&index).cloned().unwrap_or_default();
        if tags.track_number.is_none() {
            if let Some(number) = filename_patch.track_number {
                missing_patch.track_number = Some(number);
            }
        }
        let fields: [(&str, bool, &str, TagPatch); 7] = [
            (
                "title",
                tags.title.trim().is_empty(),
                "title",
                TagPatch::default(),
            ),
            (
                "artist",
                tags.artist.trim().is_empty(),
                "artist",
                TagPatch::default(),
            ),
            (
                "album",
                tags.album.trim().is_empty(),
                "album",
                TagPatch::default(),
            ),
            (
                "album_artist",
                tags.album_artist.trim().is_empty(),
                "album artist",
                TagPatch {
                    album_artist: missing_patch.album_artist.clone(),
                    ..Default::default()
                },
            ),
            (
                "year",
                tags.year.is_none(),
                "year",
                TagPatch {
                    year: missing_patch.year,
                    ..Default::default()
                },
            ),
            (
                "genre",
                tags.genre.trim().is_empty(),
                "genre",
                TagPatch {
                    genre: missing_patch.genre.clone(),
                    ..Default::default()
                },
            ),
            (
                "track",
                tags.track_number.is_none(),
                "track number",
                TagPatch {
                    track_number: missing_patch.track_number,
                    ..Default::default()
                },
            ),
        ];
        for (field, missing, label, patch) in fields {
            if missing {
                stats.missing_fields += 1;
                let safe = !patch.is_empty();
                push(
                    input,
                    TagHealthCategory::MissingField,
                    field,
                    format!("Missing {label} tag"),
                    safe,
                    safe.then_some(patch),
                );
            }
        }

        let mut invalid: Vec<(&str, String)> = Vec::new();
        if let Some(year) = tags.year {
            if !(1900..=2100).contains(&year) {
                invalid.push(("year", format!("Implausible year {year}")));
            }
        }
        if let (Some(number), Some(total)) = (tags.track_number, tags.track_total) {
            if number > total {
                invalid.push((
                    "track",
                    format!("Track {number} exceeds track total {total}"),
                ));
            }
        }
        if let (Some(number), Some(total)) = (tags.disc_number, tags.disc_total) {
            if number > total {
                invalid.push(("disc", format!("Disc {number} exceeds disc total {total}")));
            }
        }
        if let Some(bpm) = tags.bpm {
            if !(30.0..=300.0).contains(&bpm) {
                invalid.push(("bpm", format!("Implausible BPM {bpm}")));
            }
        }
        for (field, reason) in invalid {
            stats.invalid_fields += 1;
            push(
                input,
                TagHealthCategory::InvalidField,
                field,
                reason,
                false,
                None,
            );
        }

        if duplicate_positions.contains(&index) {
            stats.duplicate_track_numbers += 1;
            push(
                input,
                TagHealthCategory::DuplicateTrackNumber,
                "track",
                format!(
                    "Track number {} is used more than once on this album",
                    tags.track_number.map(|n| n.to_string()).unwrap_or_default()
                ),
                false,
                None,
            );
        }

        // Inconsistent album-level values: any exact variant that is not
        // the group majority.
        if !tags.album.trim().is_empty() {
            let key = group_key(input);
            if let Some(members) = groups.get(&key) {
                let mut patch = TagPatch::default();
                let mut reasons: Vec<String> = Vec::new();
                let artist_values: Vec<String> = members
                    .iter()
                    .filter_map(|&i| {
                        let value = inputs[i].tags.album_artist.trim();
                        (!value.is_empty()).then(|| value.to_string())
                    })
                    .collect();
                if let Some(maj) = majority(&artist_values) {
                    if !tags.album_artist.trim().is_empty() && tags.album_artist != maj {
                        let current_artist = tags.album_artist.as_str();
                        reasons.push(format!(
                            "album artist is '{current_artist}', most of the album uses '{maj}'"
                        ));
                        patch.album_artist = Some(maj);
                    }
                }
                let year_values: Vec<String> = members
                    .iter()
                    .filter_map(|&i| inputs[i].tags.year.map(|y| y.to_string()))
                    .collect();
                if let Some(maj) = majority(&year_values) {
                    if let Some(year) = tags.year {
                        if year.to_string() != maj {
                            reasons.push(format!("year is {year}, most of the album uses {maj}"));
                            patch.year = Some(maj.parse::<u32>().ok());
                        }
                    }
                }
                let genre_values: Vec<String> = members
                    .iter()
                    .filter_map(|&i| {
                        let value = inputs[i].tags.genre.trim();
                        (!value.is_empty()).then(|| value.to_string())
                    })
                    .collect();
                if let Some(maj) = majority(&genre_values) {
                    if !tags.genre.trim().is_empty() && tags.genre != maj {
                        reasons.push(format!(
                            "genre is '{}', most of the album uses '{maj}'",
                            tags.genre
                        ));
                        patch.genre = Some(maj);
                    }
                }
                if !reasons.is_empty() {
                    stats.inconsistent_albums += 1;
                    push(
                        input,
                        TagHealthCategory::InconsistentAlbum,
                        "album",
                        reasons.join("; "),
                        true,
                        Some(patch),
                    );
                }
                if let Some(hashes) = group_cover_hashes.get(&key) {
                    if hashes.len() > 1 && input.cover_hash.is_some() {
                        stats.inconsistent_covers += 1;
                        push(
                            input,
                            TagHealthCategory::InconsistentCover,
                            "cover",
                            "This track's cover differs from other tracks on the album".to_string(),
                            false,
                            None,
                        );
                    }
                }
            }
        }

        match &tags.cover {
            None => {
                stats.missing_covers += 1;
                push(
                    input,
                    TagHealthCategory::MissingCover,
                    "cover",
                    "No embedded cover art".to_string(),
                    false,
                    None,
                );
            }
            Some(cover) => {
                let oversized = cover.size_bytes > 1_500_000
                    || cover.width.map(|w| w > 2000).unwrap_or(false)
                    || cover.height.map(|h| h > 2000).unwrap_or(false);
                if oversized {
                    stats.oversized_covers += 1;
                    push(
                        input,
                        TagHealthCategory::OversizedCover,
                        "cover",
                        format!(
                            "Embedded cover is {} ({}), larger than players need",
                            cover.display_text(),
                            crate::tags::format_size(cover.size_bytes)
                        ),
                        true,
                        None,
                    );
                }
            }
        }

        if let Some(metadata) = &input.metadata {
            if is_lossy(&track.audio_path) {
                if let Some(bitrate) = metadata.bitrate_kbps {
                    if bitrate < 128 {
                        stats.low_bitrates += 1;
                        push(
                            input,
                            TagHealthCategory::LowBitrate,
                            "bitrate",
                            format!("Lossy bitrate is only {bitrate} kbps"),
                            false,
                            None,
                        );
                    }
                }
            }
            let has_loudness = metadata.loudness_lufs.is_some()
                || input.replay_gain.track_gain_db.is_some()
                || input.replay_gain.album_gain_db.is_some();
            if !has_loudness {
                stats.missing_loudness += 1;
                push(
                    input,
                    TagHealthCategory::MissingLoudness,
                    "loudness",
                    "No loudness measurement or ReplayGain tags — playback levels will jump"
                        .to_string(),
                    true,
                    None,
                );
            }
        }
    }

    let affected: HashSet<&str> = issues
        .iter()
        .map(|issue| issue.audio_path.as_str())
        .collect();
    stats.tracks_with_issues = affected.len();
    (stats, issues)
}

/// Apply one suggested tag patch through the ordinary patch writer
/// (cover untouched). Callers snapshot first when they want undo.
pub fn apply_tag_health_patch(path: &Path, patch: &TagPatch) -> Result<(), String> {
    crate::tags::write_tags_patch(path, patch, &CoverAction::Keep)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(path: &str, mutate: impl Fn(&mut TagHealthInput)) -> TagHealthInput {
        let mut value = TagHealthInput {
            track: Track {
                audio_path: path.to_string(),
                lrc_path: path.replace(".flac", ".lrc"),
                artist: "Artist".to_string(),
                title: "Song".to_string(),
                album: "Album".to_string(),
                duration_seconds: Some(180.0),
                status: crate::model::LyricsStatus::Synced,
                mtime: None,
                last_checked: None,
                suspicious_reason: None,
                lyrics_offset_ms: 0,
                audit_approved: false,
            },
            tags: AudioTags {
                title: "Song".into(),
                artist: "Artist".into(),
                album: "Album".into(),
                album_artist: "Artist".into(),
                genre: "Rock".into(),
                year: Some(2000),
                track_number: Some(1),
                ..Default::default()
            },
            metadata: Some(TrackMetadata {
                loudness_lufs: Some(-14.0),
                ..Default::default()
            }),
            ..Default::default()
        };
        value.tags.cover = Some(crate::tags::CoverInfo {
            mime_type: "image/jpeg".into(),
            size_bytes: 10_000,
            width: Some(500),
            height: Some(500),
            picture_type: "CoverFront".into(),
        });
        value.cover_hash = Some(42);
        mutate(&mut value);
        value
    }

    #[test]
    fn clean_library_has_no_issues() {
        let inputs = vec![input("/music/a.flac", |_| {})];
        let (stats, issues) = audit_tag_health(&inputs);
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(stats.total_tracks, 1);
    }

    #[test]
    fn missing_album_artist_gets_safe_fill_from_artist() {
        let inputs = vec![input("/music/a.flac", |value| {
            value.tags.album_artist.clear();
        })];
        let (_, issues) = audit_tag_health(&inputs);
        let issue = issues
            .iter()
            .find(|issue| issue.field == "album_artist")
            .expect("album artist issue");
        assert!(issue.is_safe);
        assert_eq!(
            issue
                .suggested_patch
                .as_ref()
                .and_then(|p| p.album_artist.as_deref()),
            Some("Artist")
        );
    }

    #[test]
    fn minority_album_values_are_flagged_with_majority_fix() {
        let inputs = vec![
            input("/music/a.flac", |value| {
                value.tags.track_number = Some(1);
            }),
            input("/music/b.flac", |value| {
                value.tags.track_number = Some(2);
                value.tags.year = Some(1999);
            }),
            input("/music/c.flac", |value| {
                value.tags.track_number = Some(3);
            }),
        ];
        let (_, issues) = audit_tag_health(&inputs);
        let issue = issues
            .iter()
            .find(|issue| {
                issue.audio_path.ends_with("b.flac")
                    && issue.category == TagHealthCategory::InconsistentAlbum
            })
            .expect("inconsistent year issue");
        assert_eq!(issue.category, TagHealthCategory::InconsistentAlbum);
        assert_eq!(
            issue.suggested_patch.as_ref().and_then(|p| p.year),
            Some(Some(2000))
        );
    }
}
