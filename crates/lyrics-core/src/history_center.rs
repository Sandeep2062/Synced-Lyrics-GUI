//! The unified Restore Center: one chronological list over the undo
//! mechanisms the app already had — tag snapshots, rename-undo
//! manifests, and timestamped lyrics versions — each with a one-call
//! restore. Tag and rename restores consume their manifest on success
//! (exactly like the toolbar Undo buttons); lyrics restores archive the
//! current file first, so they stay reversible too.

use crate::model::Track;
use crate::organizer::{apply_organize_plan, OrganizePlanItem};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OperationKind {
    TagSnapshot,
    RenameUndo,
    LyricsVersion,
}

impl OperationKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::TagSnapshot => "tag-snapshot",
            Self::RenameUndo => "rename-undo",
            Self::LyricsVersion => "lyrics-version",
        }
    }

    pub fn display_label(&self) -> &'static str {
        match self {
            Self::TagSnapshot => "Tag snapshot",
            Self::RenameUndo => "File rename",
            Self::LyricsVersion => "Lyrics version",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationRecord {
    pub kind: OperationKind,
    pub label: String,
    pub created_unix: u64,
    pub summary: String,
    /// Restore token: snapshot/rename directory for tag & rename
    /// operations, or `<version_path>\n<lrc_path>` for lyrics versions.
    pub token: String,
    pub restorable: bool,
}

fn dir_created_unix(dir: &Path) -> u64 {
    dir.file_name()
        .and_then(|name| {
            name.to_string_lossy()
                .split('-')
                .next()
                .and_then(|head| head.parse::<u64>().ok())
        })
        .unwrap_or(0)
}

/// List every restorable operation under the given undo roots plus every
/// archived lyrics version for `tracks`, newest first.
pub fn list_operations(
    tag_undo_root: &Path,
    rename_undo_root: &Path,
    tracks: &[Track],
) -> Vec<OperationRecord> {
    let mut operations: Vec<OperationRecord> = Vec::new();
    for dir in crate::tags::snapshot_dirs(tag_undo_root) {
        let (label, summary) = match crate::tags::load_tag_snapshot(&dir) {
            Ok(snapshot) => (
                if snapshot.label.trim().is_empty() {
                    "Tag changes".to_string()
                } else {
                    snapshot.label.clone()
                },
                format!("{} file(s)", snapshot.entries.len()),
            ),
            Err(_) => (
                "Tag snapshot (unreadable)".to_string(),
                "manifest unreadable".to_string(),
            ),
        };
        operations.push(OperationRecord {
            kind: OperationKind::TagSnapshot,
            label,
            created_unix: dir_created_unix(&dir),
            summary,
            token: dir.to_string_lossy().into_owned(),
            restorable: true,
        });
    }
    for dir in crate::tags::snapshot_dirs(rename_undo_root) {
        let summary = match crate::tags::load_rename_undo(&dir) {
            Ok(entries) => format!("{} file(s) renamed", entries.len()),
            Err(_) => "manifest unreadable".to_string(),
        };
        operations.push(OperationRecord {
            kind: OperationKind::RenameUndo,
            label: "File rename".to_string(),
            created_unix: dir_created_unix(&dir),
            summary,
            token: dir.to_string_lossy().into_owned(),
            restorable: true,
        });
    }
    for track in tracks {
        if track.lrc_path.trim().is_empty() {
            continue;
        }
        for version in crate::fs::list_lyrics_versions(&track.lrc_path) {
            operations.push(OperationRecord {
                kind: OperationKind::LyricsVersion,
                label: format!("{} — {}", track.artist, track.title),
                created_unix: version.created_unix,
                summary: format!(
                    "{} · {}",
                    if version.source.is_empty() {
                        "backup".to_string()
                    } else {
                        version.source.clone()
                    },
                    crate::tags::format_size(version.size_bytes)
                ),
                token: format!(
                    "{}\n{}",
                    version.path.to_string_lossy(),
                    version.lrc_path.to_string_lossy()
                ),
                restorable: true,
            });
        }
    }
    operations.sort_by(|a, b| {
        b.created_unix
            .cmp(&a.created_unix)
            .then_with(|| b.token.cmp(&a.token))
    });
    operations
}

/// Restore one operation. Returns a human summary of what happened.
pub fn restore_operation(record: &OperationRecord) -> Result<String, String> {
    match record.kind {
        OperationKind::TagSnapshot => {
            let dir = PathBuf::from(&record.token);
            let restored = crate::tags::restore_tag_snapshot(&dir)?;
            crate::tags::delete_tag_snapshot(&dir);
            Ok(format!("Restored tags + covers for {restored} file(s)"))
        }
        OperationKind::RenameUndo => {
            let dir = PathBuf::from(&record.token);
            let entries = crate::tags::load_rename_undo(&dir)?;
            let plan: Vec<OrganizePlanItem> = entries
                .iter()
                .rev()
                .map(|entry| OrganizePlanItem {
                    old_path: PathBuf::from(&entry.new_path),
                    new_path: PathBuf::from(&entry.old_path),
                    error: None,
                })
                .collect();
            let (moved, failures) = apply_organize_plan(&plan);
            if failures.is_empty() {
                crate::tags::delete_rename_undo(&dir);
                Ok(format!("Moved {} file(s) back", moved.len()))
            } else {
                Err(format!(
                    "moved {} file(s) back; failures: {}",
                    moved.len(),
                    failures.join("; ")
                ))
            }
        }
        OperationKind::LyricsVersion => {
            let mut parts = record.token.splitn(2, '\n');
            let version_path = parts.next().unwrap_or_default();
            let lrc_path = parts.next().unwrap_or_default();
            if version_path.is_empty() || lrc_path.is_empty() {
                return Err("that lyrics version is missing its restore target".to_string());
            }
            crate::fs::restore_lyrics_version(lrc_path, version_path)
                .map_err(|error| error.to_string())?;
            Ok(format!("Restored lyrics version for {lrc_path}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_tag_snapshots_newest_first() {
        let root = std::env::temp_dir().join(format!(
            "synced-lyrics-history-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let snapshot = crate::tags::create_tag_snapshot(&root, "batch save", &[]).unwrap();
        assert!(snapshot.is_dir());
        let operations = list_operations(&root, &root.join("renames"), &[]);
        assert_eq!(operations.len(), 1);
        assert_eq!(operations[0].kind, OperationKind::TagSnapshot);
        assert_eq!(operations[0].label, "batch save");
        let _ = std::fs::remove_dir_all(&root);
    }
}
