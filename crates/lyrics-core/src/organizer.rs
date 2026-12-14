//! Library organization and media-server readiness.
//!
//! [`plan_organize`] turns a folder template (`{album-artist}/{album}/
//! {track} - {title}`) into a collision-checked move plan for the whole
//! library without touching anything; [`apply_organize_plan`] executes a
//! reviewed plan (audio + same-stem `.lrc` together) and returns the
//! `(old, new)` pairs the rename-undo manifest needs.
//!
//! [`media_server_report`] answers "will Plex/Jellyfin/Navidrome and
//! friends present this library properly?" per track: complete tags,
//! embedded cover, synced lyrics (sidecar or embedded), and ReplayGain.

use crate::db::TrackMetadata;
use crate::model::Track;
use crate::tags::{render_filename_template, AudioTags, ReplayGainValues};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Render a path template segment by segment (the filename renderer
/// rejects separators inside a stem, so folders are rendered one by one).
pub fn render_path_template(template: &str, tags: &AudioTags) -> Result<String, String> {
    let mut parts: Vec<String> = Vec::new();
    for segment in template.split(['/', '\\']) {
        let segment = segment.trim();
        if segment.is_empty() {
            continue;
        }
        let rendered = render_filename_template(segment, tags)?;
        if rendered == "." || rendered == ".." {
            return Err(format!("invalid folder segment '{segment}'"));
        }
        parts.push(rendered);
    }
    if parts.is_empty() {
        return Err("the organize template produced an empty path".to_string());
    }
    Ok(parts.join("/"))
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrganizeItem {
    pub old_path: PathBuf,
    pub tags: AudioTags,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrganizePlanItem {
    pub old_path: PathBuf,
    pub new_path: PathBuf,
    pub error: Option<String>,
}

fn path_key(path: &Path) -> String {
    path.to_string_lossy().to_ascii_lowercase()
}

fn same_existing_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// Plan moving every item under `root` according to `template` (a path
/// template whose last segment is the file stem). Collisions with
/// existing files, with each other, and with `.lrc` companions are
/// reported per item before anything moves.
pub fn plan_organize(items: &[OrganizeItem], root: &Path, template: &str) -> Vec<OrganizePlanItem> {
    let mut planned: Vec<OrganizePlanItem> = Vec::with_capacity(items.len());
    let mut claimed: HashMap<String, usize> = HashMap::new();
    for item in items {
        let rendered = match render_path_template(template, &item.tags) {
            Ok(rendered) => rendered,
            Err(error) => {
                planned.push(OrganizePlanItem {
                    old_path: item.old_path.clone(),
                    new_path: item.old_path.clone(),
                    error: Some(error),
                });
                continue;
            }
        };
        let extension = item
            .old_path
            .extension()
            .map(|ext| ext.to_string_lossy().into_owned())
            .unwrap_or_default();
        let relative = PathBuf::from(&rendered);
        let file_name = match relative
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
        {
            Some(stem) if !stem.is_empty() => {
                if extension.is_empty() {
                    stem
                } else {
                    format!("{stem}.{extension}")
                }
            }
            _ => {
                planned.push(OrganizePlanItem {
                    old_path: item.old_path.clone(),
                    new_path: item.old_path.clone(),
                    error: Some(format!("template '{template}' produced no file name")),
                });
                continue;
            }
        };
        let parent = relative.parent().map(Path::to_path_buf).unwrap_or_default();
        let new_path = root.join(parent).join(file_name);
        let mut plan = OrganizePlanItem {
            old_path: item.old_path.clone(),
            new_path: new_path.clone(),
            error: None,
        };
        if new_path != item.old_path {
            let key = path_key(&new_path);
            if let Some(&other) = claimed.get(&key) {
                plan.error = Some(format!(
                    "same target as {}",
                    planned[other].old_path.display()
                ));
            } else if items
                .iter()
                .any(|other| other.old_path != item.old_path && path_key(&other.old_path) == key)
            {
                plan.error = Some("target is another file in this batch".to_string());
            } else if new_path.exists() && !same_existing_file(&new_path, &item.old_path) {
                plan.error = Some("target file already exists".to_string());
            } else {
                let old_lrc = item.old_path.with_extension("lrc");
                let target_lrc = new_path.with_extension("lrc");
                if old_lrc.is_file()
                    && target_lrc.exists()
                    && !same_existing_file(&target_lrc, &old_lrc)
                {
                    plan.error = Some("target lyrics file already exists".to_string());
                }
            }
            if plan.error.is_none() {
                claimed.insert(key, planned.len());
            }
        }
        planned.push(plan);
    }
    planned
}

fn move_one(src: &Path, dest: &Path) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    match std::fs::rename(src, dest) {
        Ok(()) => Ok(()),
        Err(_) => {
            std::fs::copy(src, dest)
                .map_err(|error| format!("could not copy {}: {error}", src.display()))?;
            std::fs::remove_file(src)
                .map_err(|error| format!("could not remove {} after copy: {error}", src.display()))
        }
    }
}

/// Execute a reviewed plan. Items with errors (or already at their
/// target) are skipped. Returns `(moved_pairs, failures)`; moved pairs
/// feed the rename-undo manifest so the whole organize can be reversed.
pub fn apply_organize_plan(plan: &[OrganizePlanItem]) -> (Vec<(String, String)>, Vec<String>) {
    let mut moved: Vec<(String, String)> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    for item in plan {
        if item.error.is_some() || item.old_path == item.new_path {
            continue;
        }
        let old_lrc = item.old_path.with_extension("lrc");
        let new_lrc = item.new_path.with_extension("lrc");
        let has_lrc = old_lrc.is_file();
        let attempt = move_one(&item.old_path, &item.new_path).and_then(|()| {
            if has_lrc {
                move_one(&old_lrc, &new_lrc).map_err(|error| {
                    let _ = move_one(&item.new_path, &item.old_path);
                    format!(
                        "moved the audio file but not its .lrc companion (rolled back): {error}"
                    )
                })
            } else {
                Ok(())
            }
        });
        match attempt {
            Ok(()) => moved.push((
                item.old_path.to_string_lossy().into_owned(),
                item.new_path.to_string_lossy().into_owned(),
            )),
            Err(error) => failures.push(format!("{}: {error}", item.old_path.display())),
        }
    }
    (moved, failures)
}

// ---------------------------------------------------------------------------
// Media-server readiness report
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct MediaServerInput {
    pub track: Track,
    pub tags: AudioTags,
    pub metadata: Option<TrackMetadata>,
    /// Synced lyrics available as sidecar or embedded in tags.
    pub has_synced_lyrics: bool,
    pub has_any_lyrics: bool,
    pub replay_gain: ReplayGainValues,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaServerIssue {
    pub audio_path: String,
    pub title: String,
    pub artist: String,
    pub problems: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaServerReport {
    pub total: usize,
    pub ready: usize,
    pub missing_tags: usize,
    pub missing_covers: usize,
    pub missing_lyrics: usize,
    pub plain_lyrics: usize,
    pub missing_replay_gain: usize,
    pub issues: Vec<MediaServerIssue>,
}

/// Gather readiness inputs for a whole library (reads tags, ReplayGain,
/// and sidecar/embedded lyrics per file).
pub fn load_media_server_inputs(
    tracks: &[Track],
    metadata: &HashMap<String, TrackMetadata>,
) -> Vec<MediaServerInput> {
    tracks
        .iter()
        .map(|track| {
            let sidecar_text = std::fs::read_to_string(&track.lrc_path).ok();
            let embedded_text = crate::scanner::embedded_lyrics(Path::new(&track.audio_path));
            let synced = sidecar_text
                .as_deref()
                .map(crate::lrc::is_synced)
                .unwrap_or(false)
                || embedded_text
                    .as_deref()
                    .map(crate::lrc::is_synced)
                    .unwrap_or(false);
            let any = sidecar_text
                .as_deref()
                .map(|t| !t.trim().is_empty())
                .unwrap_or(false)
                || embedded_text
                    .as_deref()
                    .map(|t| !t.trim().is_empty())
                    .unwrap_or(false);
            MediaServerInput {
                track: track.clone(),
                tags: crate::tags::read_tags(&track.audio_path).unwrap_or_default(),
                metadata: metadata.get(&track.audio_path).cloned(),
                has_synced_lyrics: synced,
                has_any_lyrics: any,
                replay_gain: crate::tags::read_replay_gain(&track.audio_path).unwrap_or_default(),
            }
        })
        .collect()
}

/// Judge every input against the usual media-server expectations.
pub fn media_server_report(inputs: &[MediaServerInput]) -> MediaServerReport {
    let mut report = MediaServerReport {
        total: inputs.len(),
        ..Default::default()
    };
    for input in inputs {
        let tags = &input.tags;
        let mut problems: Vec<String> = Vec::new();
        let tag_missing = tags.title.trim().is_empty()
            || tags.artist.trim().is_empty()
            || tags.album.trim().is_empty();
        if tag_missing {
            report.missing_tags += 1;
            problems.push("missing title/artist/album tags".to_string());
        }
        if tags.cover.is_none() {
            report.missing_covers += 1;
            problems.push("no embedded cover".to_string());
        }
        if !input.has_any_lyrics {
            report.missing_lyrics += 1;
            problems.push("no lyrics".to_string());
        } else if !input.has_synced_lyrics {
            report.plain_lyrics += 1;
            problems.push("lyrics are not time-synced".to_string());
        }
        let has_gain = input.replay_gain.track_gain_db.is_some()
            || input.replay_gain.album_gain_db.is_some()
            || input
                .metadata
                .as_ref()
                .and_then(|meta| meta.loudness_lufs)
                .is_some();
        if !has_gain {
            report.missing_replay_gain += 1;
            problems.push("no ReplayGain/loudness data".to_string());
        }
        if problems.is_empty() {
            report.ready += 1;
        } else {
            report.issues.push(MediaServerIssue {
                audio_path: input.track.audio_path.clone(),
                title: input.track.title.clone(),
                artist: input.track.artist.clone(),
                problems,
            });
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tags::AudioTags;

    fn tags(title: &str) -> AudioTags {
        AudioTags {
            title: title.to_string(),
            artist: "The Artist".to_string(),
            album: "The Album".to_string(),
            album_artist: "The Artist".to_string(),
            track_number: Some(1),
            year: Some(2020),
            ..Default::default()
        }
    }

    #[test]
    fn renders_folder_templates() {
        let rendered =
            render_path_template("{album-artist}/{album}/{track} - {title}", &tags("Song"))
                .expect("render");
        assert_eq!(rendered, "The Artist/The Album/01 - Song");
    }

    #[test]
    fn plan_flags_collisions_and_existing_targets() {
        let dir = std::env::temp_dir().join(format!(
            "synced-lyrics-organize-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.flac");
        let b = dir.join("b.flac");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let items = vec![
            OrganizeItem {
                old_path: a.clone(),
                tags: tags("Same"),
            },
            OrganizeItem {
                old_path: b.clone(),
                tags: tags("Same"),
            },
        ];
        let plan = plan_organize(
            &items,
            &dir.join("lib"),
            "{artist}/{album}/{track} - {title}",
        );
        assert!(plan[0].error.is_none(), "{plan:?}");
        assert!(plan[1].error.is_some());
        assert!(plan[0]
            .new_path
            .ends_with("The Artist/The Album/01 - Same.flac"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
