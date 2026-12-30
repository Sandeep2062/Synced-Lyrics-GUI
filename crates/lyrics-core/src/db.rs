use crate::model::{LyricsStatus, Track};
use crate::providers::{ProviderLyrics, ProviderName};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum RepositoryError {
    #[error("database operation failed: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid rating {0} (expected 0..=5)")]
    InvalidRating(i32),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatchJobRecord {
    pub id: i64,
    pub job_type: String,
    pub mode: String,
    pub total_tracks: usize,
    pub completed_tracks: usize,
    pub status: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatchJobItemRecord {
    pub id: i64,
    pub job_id: i64,
    pub audio_path: String,
    pub lrc_path: String,
    pub artist: String,
    pub title: String,
    pub album: String,
    pub issue_reason: Option<String>,
    pub status: String,
    pub provider: Option<String>,
    pub score: Option<f64>,
    pub selection_reason: Option<String>,
    pub diff_preview: Option<String>,
    pub error_message: Option<String>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BatchJobItemDraft {
    pub audio_path: String,
    pub lrc_path: String,
    pub artist: String,
    pub title: String,
    pub album: String,
    pub issue_reason: Option<String>,
    pub diff_preview: Option<String>,
}

/// One row of the `history` table joined with its track metadata, for the
/// Logs view and diagnostics export.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub audio_path: String,
    pub artist: String,
    pub title: String,
    pub action: String,
    pub provider: Option<String>,
    pub details: String,
    pub created_at: f64,
    #[serde(default)]
    pub job_id: Option<i64>,
    #[serde(default)]
    pub undo_ref: Option<String>,
}

/// Richer per-track metadata captured at scan time (tags the core `Track`
/// row intentionally does not carry). Lives in its own table so rescans can
/// refresh word-timing/file facts without churning the tracks table, and so
/// ReplayGain loudness survives rescans (scanner rows carry `None` there).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct TrackMetadata {
    pub audio_path: String,
    pub genre: Option<String>,
    pub year: Option<i32>,
    pub bitrate_kbps: Option<u32>,
    pub file_size_bytes: Option<u64>,
    pub has_word_timings: bool,
    pub loudness_lufs: Option<f64>,
}

/// One saved playlist with its track count.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaylistInfo {
    pub id: i64,
    pub name: String,
    pub track_count: usize,
}

/// One saved smart playlist: a name plus its rule set (see
/// `crate::smart::SmartRules`, stored as JSON).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SmartPlaylistInfo {
    pub id: i64,
    pub name: String,
    pub rules: crate::smart::SmartRules,
}

/// One duplicate group: same normalized artist+title in multiple copies.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DuplicateGroup {
    pub key: String,
    pub artist: String,
    pub title: String,
    pub keeper: String,
    pub extras: Vec<String>,
}

/// One cached Chromaprint fingerprint + AcoustID identification result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FingerprintRecord {
    pub audio_path: String,
    pub fingerprint: String,
    pub duration_secs: u32,
    pub acoustid_id: String,
    pub recording_id: String,
    pub match_title: String,
    pub match_artist: String,
    pub score: f64,
    pub checked_at: i64,
}

impl FingerprintRecord {
    /// Why this fingerprint disagrees with the track's tags, if it does:
    /// a confident AcoustID match (score ≥ 0.8) whose title or artist
    /// doesn't normalize to the tagged values.
    pub fn mismatch_reason(&self, track: &Track) -> Option<String> {
        if self.score < 0.8 || self.match_title.trim().is_empty() {
            return None;
        }
        let title_differs = crate::matching::normalize_title(&self.match_title)
            != crate::matching::normalize_title(&track.title);
        let artist_differs = !self.match_artist.trim().is_empty()
            && crate::matching::normalize_title(&self.match_artist)
                != crate::matching::normalize_title(&track.artist);
        if title_differs || artist_differs {
            Some(format!(
                "Fingerprint matches '{} — {}' (AcoustID {}%) but tags say '{} — {}'",
                self.match_artist,
                self.match_title,
                (self.score * 100.0).round() as i32,
                track.artist,
                track.title
            ))
        } else {
            None
        }
    }
}

/// Result for one resolved (or planned, in dry-run) duplicate group.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DuplicateResolution {
    pub keeper: String,
    /// `(from, to)` pairs for every extra copy moved (or planned).
    pub moved: Vec<(String, String)>,
}

fn move_file(src: &Path, dest: &Path) -> Result<(), RepositoryError> {
    match std::fs::rename(src, dest) {
        Ok(()) => Ok(()),
        Err(_) => {
            // Cross-device fallback: copy, then remove the source.
            std::fs::copy(src, dest)?;
            std::fs::remove_file(src)?;
            Ok(())
        }
    }
}

pub struct LibraryDb {
    connection: Connection,
}

impl LibraryDb {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, RepositoryError> {
        let connection = Connection::open(path)?;
        let database = Self { connection };
        database.initialize()?;
        let _ = database.migrate_legacy_db_if_needed();
        Ok(database)
    }

    pub fn open_in_memory() -> Result<Self, RepositoryError> {
        let connection = Connection::open_in_memory()?;
        let database = Self { connection };
        database.initialize()?;
        Ok(database)
    }

    pub fn add_directory(&self, path: &str) -> Result<(), RepositoryError> {
        self.connection.execute(
            "INSERT OR IGNORE INTO directories (path, added_at) VALUES (?1, unixepoch())",
            params![path],
        )?;
        Ok(())
    }

    pub fn directories(&self) -> Result<Vec<String>, RepositoryError> {
        let mut statement = self
            .connection
            .prepare("SELECT path FROM directories ORDER BY path COLLATE NOCASE")?;
        let paths = statement
            .query_map([], |row| row.get(0))?
            .collect::<Result<Vec<String>, _>>()?;
        Ok(paths)
    }

    pub fn upsert_tracks(&self, tracks: &[Track]) -> Result<(), RepositoryError> {
        let transaction = self.connection.unchecked_transaction()?;
        for track in tracks {
            transaction.execute(
                r#"
                INSERT INTO tracks
                    (audio_path, artist, title, album, duration, lrc_path, lrc_status, mtime, last_checked, suspicious_reason, offset_ms, audit_approved)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                ON CONFLICT(audio_path) DO UPDATE SET
                    artist = excluded.artist,
                    title = excluded.title,
                    album = excluded.album,
                    duration = excluded.duration,
                    lrc_path = excluded.lrc_path,
                    lrc_status = excluded.lrc_status,
                    mtime = excluded.mtime,
                    suspicious_reason = excluded.suspicious_reason,
                    offset_ms = CASE WHEN excluded.offset_ms != 0 THEN excluded.offset_ms ELSE tracks.offset_ms END,
                    audit_approved = CASE WHEN excluded.audit_approved != 0 OR tracks.audit_approved != 0 THEN 1 ELSE 0 END,
                    updated_at = unixepoch()
                "#,
                params![
                    track.audio_path,
                    track.artist,
                    track.title,
                    track.album,
                    track.duration_seconds,
                    track.lrc_path,
                    status_name(track.status),
                    track.mtime,
                    track.last_checked,
                    track.suspicious_reason,
                    track.lyrics_offset_ms,
                    track.audit_approved as i64,
                ],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn tracks(&self) -> Result<Vec<Track>, RepositoryError> {
        let mut statement = self.connection.prepare(
            "SELECT audio_path, lrc_path, artist, title, album, duration, lrc_status, mtime, last_checked, suspicious_reason, COALESCE(offset_ms, 0), COALESCE(audit_approved, 0) != 0
             FROM tracks ORDER BY album COLLATE NOCASE, title COLLATE NOCASE",
        )?;
        let tracks = statement
            .query_map([], |row| {
                Ok(Track {
                    audio_path: row.get(0)?,
                    lrc_path: row.get(1)?,
                    artist: row.get(2)?,
                    title: row.get(3)?,
                    album: row.get(4)?,
                    duration_seconds: row.get(5)?,
                    status: parse_status(&row.get::<_, String>(6)?),
                    mtime: row.get(7)?,
                    last_checked: row.get(8)?,
                    suspicious_reason: row.get(9)?,
                    lyrics_offset_ms: row.get(10).unwrap_or(0),
                    audit_approved: row.get(11).unwrap_or(false),
                })
            })?
            .collect::<Result<Vec<Track>, _>>()?;
        Ok(tracks)
    }

    pub fn track(&self, audio_path: &str) -> Result<Option<Track>, RepositoryError> {
        let mut statement = self.connection.prepare(
            "SELECT audio_path, lrc_path, artist, title, album, duration, lrc_status, mtime, last_checked, suspicious_reason, COALESCE(offset_ms, 0), COALESCE(audit_approved, 0) != 0
             FROM tracks WHERE audio_path = ?1",
        )?;
        statement
            .query_row(params![audio_path], |row| {
                Ok(Track {
                    audio_path: row.get(0)?,
                    lrc_path: row.get(1)?,
                    artist: row.get(2)?,
                    title: row.get(3)?,
                    album: row.get(4)?,
                    duration_seconds: row.get(5)?,
                    status: parse_status(&row.get::<_, String>(6)?),
                    mtime: row.get(7)?,
                    last_checked: row.get(8)?,
                    suspicious_reason: row.get(9)?,
                    lyrics_offset_ms: row.get(10).unwrap_or(0),
                    audit_approved: row.get(11).unwrap_or(false),
                })
            })
            .optional()
            .map_err(RepositoryError::from)
    }

    pub fn get_tracks_mtime_map(
        &self,
    ) -> Result<std::collections::HashMap<String, (f64, LyricsStatus)>, RepositoryError> {
        let mut statement = self
            .connection
            .prepare("SELECT audio_path, COALESCE(mtime, 0.0), lrc_status FROM tracks")?;
        let map = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    (
                        row.get::<_, f64>(1)?,
                        parse_status(&row.get::<_, String>(2)?),
                    ),
                ))
            })?
            .filter_map(|result| result.ok())
            .collect();
        Ok(map)
    }

    pub fn get_tracks_map(
        &self,
    ) -> Result<std::collections::HashMap<String, Track>, RepositoryError> {
        let tracks = self.tracks()?;
        let map = tracks
            .into_iter()
            .map(|t| (t.audio_path.clone(), t))
            .collect();
        Ok(map)
    }

    pub fn delete_tracks(&self, paths: &[String]) -> Result<(), RepositoryError> {
        if paths.is_empty() {
            return Ok(());
        }
        let mut statement = self
            .connection
            .prepare("DELETE FROM tracks WHERE audio_path = ?1")?;
        for path in paths {
            statement.execute(params![path])?;
            let _ = self.connection.execute(
                "DELETE FROM track_metadata WHERE audio_path = ?1",
                params![path],
            );
            let _ = self.connection.execute(
                "DELETE FROM playlist_tracks WHERE audio_path = ?1",
                params![path],
            );
            let _ = self.connection.execute(
                "DELETE FROM queue_items WHERE audio_path = ?1",
                params![path],
            );
            let _ = self
                .connection
                .execute("DELETE FROM favorites WHERE audio_path = ?1", params![path]);
            let _ = self.connection.execute(
                "DELETE FROM fingerprints WHERE audio_path = ?1",
                params![path],
            );
        }
        Ok(())
    }

    /// Delete stored tracks under `root` that a just-completed scan did not
    /// find (`present` holds every audio path the scan saw). Files deleted
    /// or moved on disk otherwise linger as ghost rows forever: they show
    /// in the library, fail to play ("No such file or directory"), and stall
    /// auto-advance. Only called after a *successful* scan of `root`, so an
    /// unmounted drive (scan error) never prunes its tracks. Returns how
    /// many tracks were removed.
    pub fn prune_missing_tracks_under(
        &self,
        root: &Path,
        present: &std::collections::HashSet<String>,
    ) -> Result<usize, RepositoryError> {
        let stored: Vec<String> = {
            let mut statement = self.connection.prepare("SELECT audio_path FROM tracks")?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            let mut paths = Vec::new();
            for row in rows {
                paths.push(row?);
            }
            paths
        };
        let missing: Vec<String> = stored
            .into_iter()
            .filter(|path| Path::new(path).starts_with(root) && !present.contains(path))
            .collect();
        let count = missing.len();
        self.delete_tracks(&missing)?;
        Ok(count)
    }

    pub fn update_last_checked(&self, audio_path: &str) -> Result<(), RepositoryError> {
        self.connection.execute(
            "UPDATE tracks SET last_checked = unixepoch() WHERE audio_path = ?1",
            params![audio_path],
        )?;
        Ok(())
    }

    pub fn remove_directory(&self, path: &str) -> Result<(), RepositoryError> {
        self.connection
            .execute("DELETE FROM directories WHERE path = ?1", params![path])?;
        Ok(())
    }

    pub fn add_history(
        &self,
        audio_path: &str,
        action: &str,
        provider: Option<&str>,
        details: &str,
    ) -> Result<(), RepositoryError> {
        self.add_history_detailed(audio_path, action, provider, details, None, None)
    }

    /// Like [`Self::add_history`], with the batch job and undo manifest a
    /// Restore-Center-capable action should point back at.
    pub fn add_history_detailed(
        &self,
        audio_path: &str,
        action: &str,
        provider: Option<&str>,
        details: &str,
        job_id: Option<i64>,
        undo_ref: Option<&str>,
    ) -> Result<(), RepositoryError> {
        self.connection.execute(
            "INSERT INTO history (audio_path, action, provider, details, job_id, undo_ref)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![audio_path, action, provider, details, job_id, undo_ref],
        )?;
        Ok(())
    }

    pub fn update_lyrics_status(
        &self,
        audio_path: &str,
        status: LyricsStatus,
        source: Option<&str>,
    ) -> Result<(), RepositoryError> {
        self.connection.execute(
            "UPDATE tracks SET lrc_status = ?1, lyrics_source = ?2, suspicious_reason = NULL, audit_approved = 0, updated_at = unixepoch()
             WHERE audio_path = ?3",
            params![status_name(status), source, audio_path],
        )?;
        Ok(())
    }

    /// Accept the current lyrics as good despite the audit warning. Clears the
    /// suspicion and keeps the flag so later scans do not flag the same song.
    pub fn approve_track_audit(&self, audio_path: &str) -> Result<(), RepositoryError> {
        self.connection.execute(
            "UPDATE tracks SET audit_approved = 1, lrc_status = 'synced', suspicious_reason = NULL, updated_at = unixepoch()
             WHERE audio_path = ?1",
            params![audio_path],
        )?;
        Ok(())
    }

    pub fn update_track_metadata(
        &self,
        audio_path: &str,
        artist: &str,
        title: &str,
        album: &str,
    ) -> Result<(), RepositoryError> {
        self.connection.execute(
            "UPDATE tracks SET artist = ?1, title = ?2, album = ?3, updated_at = unixepoch()
             WHERE audio_path = ?4",
            params![artist, title, album, audio_path],
        )?;
        Ok(())
    }

    /// Point every row that references a track at its new audio path (the
    /// tag editor's rename-from-tags): the track row and lyrics path, its
    /// metadata, favorites, playlist membership, queue entries,
    /// fingerprints, lyrics cache, and history follow the file, so play
    /// counts and insights survive renames and library organization.
    pub fn rename_track_path(
        &self,
        old_audio_path: &str,
        new_audio_path: &str,
        new_lrc_path: &str,
    ) -> Result<(), RepositoryError> {
        let transaction = self.connection.unchecked_transaction()?;
        transaction.execute(
            "UPDATE tracks SET audio_path = ?1, lrc_path = ?2, updated_at = unixepoch()
             WHERE audio_path = ?3",
            params![new_audio_path, new_lrc_path, old_audio_path],
        )?;
        for table in [
            "track_metadata",
            "favorites",
            "playlist_tracks",
            "queue_items",
            "fingerprints",
            "lyrics_cache",
            "history",
        ] {
            transaction.execute(
                &format!("UPDATE {table} SET audio_path = ?1 WHERE audio_path = ?2"),
                params![new_audio_path, old_audio_path],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn update_lyrics_status_with_reason(
        &self,
        audio_path: &str,
        status: LyricsStatus,
        source: Option<&str>,
        reason: Option<&str>,
    ) -> Result<(), RepositoryError> {
        self.connection.execute(
            "UPDATE tracks SET lrc_status = ?1, lyrics_source = ?2, suspicious_reason = ?3, audit_approved = 0, updated_at = unixepoch()
             WHERE audio_path = ?4",
            params![status_name(status), source, reason, audio_path],
        )?;
        Ok(())
    }

    pub fn update_track_offset(
        &self,
        audio_path: &str,
        offset_ms: i64,
    ) -> Result<(), RepositoryError> {
        self.connection.execute(
            "UPDATE tracks SET offset_ms = ?1, updated_at = unixepoch()
             WHERE audio_path = ?2",
            params![offset_ms, audio_path],
        )?;
        Ok(())
    }

    pub fn get_track_offset(&self, audio_path: &str) -> Result<i64, RepositoryError> {
        let mut statement = self
            .connection
            .prepare("SELECT COALESCE(offset_ms, 0) FROM tracks WHERE audio_path = ?1")?;
        let offset = statement
            .query_row(params![audio_path], |row| row.get(0))
            .optional()?
            .unwrap_or(0);
        Ok(offset)
    }

    pub fn history(&self, limit: usize) -> Result<Vec<String>, RepositoryError> {
        let mut statement = self.connection.prepare(
            "SELECT action || ' | ' || COALESCE(provider, 'none') || ' | ' || details
             FROM history ORDER BY created_at DESC, id DESC LIMIT ?1",
        )?;
        let entries = statement
            .query_map(params![limit as i64], |row| row.get(0))?
            .collect::<Result<Vec<String>, _>>()?;
        Ok(entries)
    }

    /// History rows (newest first) with the track's current artist/title, so
    /// log views never have to re-derive display strings from raw paths.
    pub fn history_entries(&self, limit: usize) -> Result<Vec<HistoryEntry>, RepositoryError> {
        let mut statement = self.connection.prepare(
            "SELECT h.audio_path, COALESCE(t.artist, ''), COALESCE(t.title, ''),
                    h.action, h.provider, h.details, h.created_at, h.job_id, h.undo_ref
             FROM history h LEFT JOIN tracks t ON t.audio_path = h.audio_path
             ORDER BY h.created_at DESC, h.id DESC LIMIT ?1",
        )?;
        let entries = statement
            .query_map(params![limit as i64], |row| {
                Ok(HistoryEntry {
                    audio_path: row.get(0)?,
                    artist: row.get(1)?,
                    title: row.get(2)?,
                    action: row.get(3)?,
                    provider: row.get(4)?,
                    details: row.get(5)?,
                    created_at: row.get(6)?,
                    job_id: row.get(7)?,
                    undo_ref: row.get(8)?,
                })
            })?
            .collect::<Result<Vec<HistoryEntry>, _>>()?;
        Ok(entries)
    }

    /// Newest-first history for one track (Restore Center per-file view).
    pub fn history_for_path(
        &self,
        audio_path: &str,
        limit: usize,
    ) -> Result<Vec<HistoryEntry>, RepositoryError> {
        let mut statement = self.connection.prepare(
            "SELECT h.audio_path, COALESCE(t.artist, ''), COALESCE(t.title, ''),
                    h.action, h.provider, h.details, h.created_at, h.job_id, h.undo_ref
             FROM history h LEFT JOIN tracks t ON t.audio_path = h.audio_path
             WHERE h.audio_path = ?1
             ORDER BY h.created_at DESC, h.id DESC LIMIT ?2",
        )?;
        let entries = statement
            .query_map(params![audio_path, limit as i64], |row| {
                Ok(HistoryEntry {
                    audio_path: row.get(0)?,
                    artist: row.get(1)?,
                    title: row.get(2)?,
                    action: row.get(3)?,
                    provider: row.get(4)?,
                    details: row.get(5)?,
                    created_at: row.get(6)?,
                    job_id: row.get(7)?,
                    undo_ref: row.get(8)?,
                })
            })?
            .collect::<Result<Vec<HistoryEntry>, _>>()?;
        Ok(entries)
    }

    /// Every play event as `(audio_path, played_at_unix)` — the raw rows
    /// behind play counts, recency, and listening insights.
    pub fn play_events(&self) -> Result<Vec<(String, i64)>, RepositoryError> {
        let mut statement = self.connection.prepare(
            "SELECT audio_path, created_at FROM history WHERE action = 'play'
             ORDER BY created_at, id",
        )?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// `PRAGMA integrity_check` result ("ok" for a healthy database).
    pub fn integrity_check(&self) -> Result<String, RepositoryError> {
        let mut statement = self.connection.prepare("PRAGMA integrity_check")?;
        let result: String = statement.query_row([], |row| row.get(0))?;
        Ok(result)
    }

    /// Consistent single-file backup of the whole database via `VACUUM INTO`.
    /// Safe while the app is running (unlike copying the WAL files by hand).
    /// The destination's parent directory is created; an existing file there
    /// is replaced by SQLite.
    pub fn backup_to(&self, destination: &Path) -> Result<(), RepositoryError> {
        if let Some(parent) = destination.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let literal = destination.to_string_lossy().replace('\'', "''");
        self.connection
            .execute_batch(&format!("VACUUM INTO '{literal}'"))?;
        Ok(())
    }

    /// Mark or unmark a track as a favorite. The row is the user's explicit
    /// choice, so it is keyed by path and survives rescans untouched.
    pub fn set_favorite(&self, audio_path: &str, favorite: bool) -> Result<(), RepositoryError> {
        if favorite {
            self.connection.execute(
                "INSERT OR IGNORE INTO favorites (audio_path) VALUES (?1)",
                params![audio_path],
            )?;
        } else {
            self.connection.execute(
                "DELETE FROM favorites WHERE audio_path = ?1",
                params![audio_path],
            )?;
        }
        Ok(())
    }

    /// Set (1..=5) or clear (0, like clicking the current star) a track's
    /// star rating. Keyed by path like favorites, so it survives rescans.
    /// Ratings outside 0..=5 are rejected.
    pub fn set_rating(&self, audio_path: &str, rating: i32) -> Result<(), RepositoryError> {
        if !(0..=5).contains(&rating) {
            return Err(RepositoryError::InvalidRating(rating));
        }
        if rating == 0 {
            self.connection.execute(
                "DELETE FROM ratings WHERE audio_path = ?1",
                params![audio_path],
            )?;
        } else {
            self.connection.execute(
                "INSERT INTO ratings (audio_path, rating) VALUES (?1, ?2)
                 ON CONFLICT(audio_path) DO UPDATE SET
                    rating = excluded.rating, updated_at = unixepoch()",
                params![audio_path, rating],
            )?;
        }
        Ok(())
    }

    /// The track's rating, or 0 when unrated.
    pub fn rating_of(&self, audio_path: &str) -> Result<i32, RepositoryError> {
        let mut statement = self
            .connection
            .prepare("SELECT rating FROM ratings WHERE audio_path = ?1")?;
        let rating = statement
            .query_row(params![audio_path], |row| row.get(0))
            .optional()?
            .unwrap_or(0);
        Ok(rating)
    }

    /// Merge one copy's user markings into its keeper during duplicate
    /// resolution: favorite wins (any favorited copy favorites the
    /// keeper); rating takes the maximum so a 5-star copy never silently
    /// downgrades. Sources are left in place (callers delete moved rows).
    pub fn transfer_user_state(
        &self,
        keeper: &str,
        extras: &[String],
    ) -> Result<(), RepositoryError> {
        if extras.iter().any(|extra| {
            self.connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM favorites WHERE audio_path = ?1)",
                    params![extra],
                    |row| row.get::<_, bool>(0),
                )
                .unwrap_or(false)
        }) {
            self.set_favorite(keeper, true)?;
        }
        let keeper_rating = self.rating_of(keeper)?;
        let best_extra = extras
            .iter()
            .map(|extra| self.rating_of(extra).unwrap_or(0))
            .max()
            .unwrap_or(0);
        if best_extra > keeper_rating {
            self.set_rating(keeper, best_extra)?;
        }
        Ok(())
    }

    /// Every rated path → stars, for the UI row models and smart rules.
    pub fn ratings_map(&self) -> Result<std::collections::HashMap<String, i32>, RepositoryError> {
        let mut statement = self
            .connection
            .prepare("SELECT audio_path, rating FROM ratings")?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i32>(1)?))
            })?
            .collect::<Result<std::collections::HashMap<_, _>, _>>()?;
        Ok(rows)
    }

    /// Every favorited audio path, in the order they were favorited.
    pub fn favorite_paths(&self) -> Result<Vec<String>, RepositoryError> {
        let mut statement = self
            .connection
            .prepare("SELECT audio_path FROM favorites ORDER BY created_at, audio_path")?;
        let paths = statement
            .query_map([], |row| row.get(0))?
            .collect::<Result<Vec<String>, _>>()?;
        Ok(paths)
    }

    /// Record that a track was played, for the Recently Played filter.
    pub fn record_play(&self, audio_path: &str) -> Result<(), RepositoryError> {
        self.add_history(audio_path, "play", None, "")
    }

    /// Distinct recently played paths, most recent first. The same song
    /// played ten times in a row appears once, at its latest position.
    pub fn recent_played_paths(&self, limit: usize) -> Result<Vec<String>, RepositoryError> {
        let mut statement = self.connection.prepare(
            "SELECT audio_path, MAX(created_at) AS last_played, MAX(id) AS last_id
             FROM history WHERE action = 'play'
             GROUP BY audio_path
             ORDER BY last_played DESC, last_id DESC
             LIMIT ?1",
        )?;
        let paths = statement
            .query_map(params![limit as i64], |row| row.get(0))?
            .collect::<Result<Vec<String>, _>>()?;
        Ok(paths)
    }

    /// Play counts per audio path from the `play` history rows.
    pub fn play_counts(&self) -> Result<std::collections::HashMap<String, i64>, RepositoryError> {
        let mut statement = self.connection.prepare(
            "SELECT audio_path, COUNT(*) FROM history WHERE action = 'play'
             GROUP BY audio_path",
        )?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<Result<std::collections::HashMap<_, _>, _>>()?;
        Ok(rows)
    }

    /// Upsert scanner-captured metadata. Tag-derived fields use COALESCE so
    /// an incremental rescan that skipped tag probing (mtime match) cannot
    /// erase genre/year/bitrate; loudness is likewise preserved until a
    /// ReplayGain scan overwrites it. Word timings and file size always
    /// reflect the latest scan.
    /// Audio paths whose tag metadata (genre/year/bitrate) was never
    /// captured — libraries scanned before metadata capture existed carry
    /// rows with NULL bitrate (or no row at all). Bitrate doubles as the
    /// "was probed" marker: virtually every audio file yields one when
    /// probed, so probed tracks stop showing up here.
    pub fn paths_missing_tag_metadata(
        &self,
    ) -> Result<std::collections::HashSet<String>, RepositoryError> {
        let mut statement = self.connection.prepare(
            "SELECT t.audio_path FROM tracks t
             LEFT JOIN track_metadata m ON m.audio_path = t.audio_path
             WHERE m.audio_path IS NULL OR m.bitrate_kbps IS NULL",
        )?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows.into_iter().collect())
    }

    pub fn upsert_track_metadata(&self, metadata: &[TrackMetadata]) -> Result<(), RepositoryError> {
        let transaction = self.connection.unchecked_transaction()?;
        for row in metadata {
            transaction.execute(
                r#"
                INSERT INTO track_metadata
                    (audio_path, genre, year, bitrate_kbps, file_size_bytes, has_word_timings, loudness_lufs)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                ON CONFLICT(audio_path) DO UPDATE SET
                    genre = COALESCE(excluded.genre, track_metadata.genre),
                    year = COALESCE(excluded.year, track_metadata.year),
                    bitrate_kbps = COALESCE(excluded.bitrate_kbps, track_metadata.bitrate_kbps),
                    file_size_bytes = COALESCE(excluded.file_size_bytes, track_metadata.file_size_bytes),
                    has_word_timings = excluded.has_word_timings,
                    loudness_lufs = COALESCE(excluded.loudness_lufs, track_metadata.loudness_lufs)
                "#,
                params![
                    row.audio_path,
                    row.genre,
                    row.year,
                    row.bitrate_kbps,
                    row.file_size_bytes,
                    row.has_word_timings as i64,
                    row.loudness_lufs,
                ],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    /// Replace a track's genre/year exactly, including clearing them when
    /// the edited tags no longer carry a value (unlike the COALESCE upsert
    /// used by scans, which keeps prior metadata for partial rows).
    pub fn set_track_genre_year(
        &self,
        audio_path: &str,
        genre: Option<&str>,
        year: Option<i32>,
    ) -> Result<(), RepositoryError> {
        self.connection.execute(
            r#"
            INSERT INTO track_metadata (audio_path, genre, year)
            VALUES (?1, ?2, ?3)
            ON CONFLICT(audio_path) DO UPDATE SET
                genre = excluded.genre,
                year = excluded.year
            "#,
            params![audio_path, genre, year],
        )?;
        Ok(())
    }

    /// Convenience: upsert tracks and their scanner metadata together.
    pub fn upsert_scan(
        &self,
        tracks: &[Track],
        metadata: &[TrackMetadata],
    ) -> Result<(), RepositoryError> {
        self.upsert_tracks(tracks)?;
        self.upsert_track_metadata(metadata)
    }

    pub fn track_metadata_map(
        &self,
    ) -> Result<std::collections::HashMap<String, TrackMetadata>, RepositoryError> {
        let mut statement = self.connection.prepare(
            "SELECT audio_path, genre, year, bitrate_kbps, file_size_bytes,
                    COALESCE(has_word_timings, 0) != 0, loudness_lufs
             FROM track_metadata",
        )?;
        let rows = statement
            .query_map([], |row| {
                Ok(TrackMetadata {
                    audio_path: row.get(0)?,
                    genre: row.get(1)?,
                    year: row.get(2)?,
                    bitrate_kbps: row.get(3)?,
                    file_size_bytes: row.get(4)?,
                    has_word_timings: row.get(5).unwrap_or(false),
                    loudness_lufs: row.get(6)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows
            .into_iter()
            .map(|row| (row.audio_path.clone(), row))
            .collect())
    }

    /// Store a measured integrated loudness for one track (ReplayGain scan).
    pub fn set_track_loudness(
        &self,
        audio_path: &str,
        loudness_lufs: f64,
    ) -> Result<(), RepositoryError> {
        self.connection.execute(
            r#"
            INSERT INTO track_metadata (audio_path, loudness_lufs) VALUES (?1, ?2)
            ON CONFLICT(audio_path) DO UPDATE SET loudness_lufs = excluded.loudness_lufs
            "#,
            params![audio_path, loudness_lufs],
        )?;
        Ok(())
    }

    /// Completed batch downloads attributed per provider label — the
    /// "chosen N times" provider insight shown in Settings/doctor.
    pub fn provider_download_counts(
        &self,
    ) -> Result<std::collections::HashMap<String, i64>, RepositoryError> {
        let mut statement = self.connection.prepare(
            "SELECT provider, COUNT(*) FROM batch_job_items
             WHERE provider IS NOT NULL AND status = 'completed'
             GROUP BY provider",
        )?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<Result<std::collections::HashMap<_, _>, _>>()?;
        Ok(rows)
    }

    // -- Playlists -------------------------------------------------------

    pub fn create_playlist(&self, name: &str) -> Result<i64, RepositoryError> {
        self.connection.execute(
            "INSERT INTO playlists (name) VALUES (?1)
             ON CONFLICT(name) DO NOTHING",
            params![name],
        )?;
        let id: i64 = self.connection.query_row(
            "SELECT id FROM playlists WHERE name = ?1",
            params![name],
            |row| row.get(0),
        )?;
        Ok(id)
    }

    pub fn list_playlists(&self) -> Result<Vec<PlaylistInfo>, RepositoryError> {
        let mut statement = self.connection.prepare(
            "SELECT p.id, p.name, COUNT(t.audio_path)
             FROM playlists p LEFT JOIN playlist_tracks t ON t.playlist_id = p.id
             GROUP BY p.id ORDER BY p.name COLLATE NOCASE",
        )?;
        let rows = statement
            .query_map([], |row| {
                Ok(PlaylistInfo {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    track_count: row.get::<_, i64>(2)? as usize,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn playlist_id_by_name(&self, name: &str) -> Result<Option<i64>, RepositoryError> {
        let mut statement = self
            .connection
            .prepare("SELECT id FROM playlists WHERE name = ?1 COLLATE NOCASE")?;
        let id = statement
            .query_row(params![name], |row| row.get::<_, i64>(0))
            .optional()?;
        Ok(id)
    }

    pub fn playlist_tracks(&self, playlist_id: i64) -> Result<Vec<String>, RepositoryError> {
        let mut statement = self.connection.prepare(
            "SELECT audio_path FROM playlist_tracks
             WHERE playlist_id = ?1 ORDER BY position",
        )?;
        let rows = statement
            .query_map(params![playlist_id], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn playlist_add_track(
        &self,
        playlist_id: i64,
        audio_path: &str,
    ) -> Result<(), RepositoryError> {
        let next: i64 = self.connection.query_row(
            "SELECT COALESCE(MAX(position), -1) + 1 FROM playlist_tracks WHERE playlist_id = ?1",
            params![playlist_id],
            |row| row.get(0),
        )?;
        self.connection.execute(
            "INSERT INTO playlist_tracks (playlist_id, position, audio_path) VALUES (?1, ?2, ?3)",
            params![playlist_id, next, audio_path],
        )?;
        Ok(())
    }

    pub fn playlist_remove_track(
        &self,
        playlist_id: i64,
        audio_path: &str,
    ) -> Result<(), RepositoryError> {
        self.connection.execute(
            "DELETE FROM playlist_tracks WHERE playlist_id = ?1 AND audio_path = ?2",
            params![playlist_id, audio_path],
        )?;
        Ok(())
    }

    pub fn delete_playlist(&self, playlist_id: i64) -> Result<(), RepositoryError> {
        self.connection.execute(
            "DELETE FROM playlist_tracks WHERE playlist_id = ?1",
            params![playlist_id],
        )?;
        self.connection
            .execute("DELETE FROM playlists WHERE id = ?1", params![playlist_id])?;
        Ok(())
    }

    // -- Smart playlists --------------------------------------------------

    pub fn create_smart_playlist(
        &self,
        name: &str,
        rules: &crate::smart::SmartRules,
    ) -> Result<i64, RepositoryError> {
        let json = serde_json::to_string(rules).map_err(|e| {
            RepositoryError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e))
        })?;
        self.connection.execute(
            "INSERT INTO smart_playlists (name, rules_json) VALUES (?1, ?2)
             ON CONFLICT(name) DO NOTHING",
            params![name, json],
        )?;
        let id: i64 = self.connection.query_row(
            "SELECT id FROM smart_playlists WHERE name = ?1",
            params![name],
            |row| row.get(0),
        )?;
        Ok(id)
    }

    pub fn list_smart_playlists(&self) -> Result<Vec<SmartPlaylistInfo>, RepositoryError> {
        let mut statement = self.connection.prepare(
            "SELECT id, name, rules_json FROM smart_playlists ORDER BY name COLLATE NOCASE",
        )?;
        let rows = statement
            .query_map([], |row| {
                let rules_json: String = row.get(2)?;
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, rules_json))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows
            .into_iter()
            .map(|(id, name, rules_json)| SmartPlaylistInfo {
                id,
                name,
                rules: serde_json::from_str(&rules_json).unwrap_or_default(),
            })
            .collect())
    }

    pub fn smart_playlist_by_name(
        &self,
        name: &str,
    ) -> Result<Option<SmartPlaylistInfo>, RepositoryError> {
        Ok(self
            .list_smart_playlists()?
            .into_iter()
            .find(|p| p.name.eq_ignore_ascii_case(name)))
    }

    pub fn delete_smart_playlist(&self, playlist_id: i64) -> Result<(), RepositoryError> {
        self.connection.execute(
            "DELETE FROM smart_playlists WHERE id = ?1",
            params![playlist_id],
        )?;
        Ok(())
    }

    // -- Manual play queue ------------------------------------------------

    pub fn queue_paths(&self) -> Result<Vec<String>, RepositoryError> {
        let mut statement = self
            .connection
            .prepare("SELECT audio_path FROM queue_items ORDER BY position")?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Append (moving an already-queued track to the tail), so the queue
    /// never holds the same path twice.
    pub fn queue_push(&self, audio_path: &str) -> Result<(), RepositoryError> {
        self.connection.execute(
            "DELETE FROM queue_items WHERE audio_path = ?1",
            params![audio_path],
        )?;
        let next: i64 = self.connection.query_row(
            "SELECT COALESCE(MAX(position), -1) + 1 FROM queue_items",
            [],
            |row| row.get(0),
        )?;
        self.connection.execute(
            "INSERT INTO queue_items (position, audio_path) VALUES (?1, ?2)",
            params![next, audio_path],
        )?;
        Ok(())
    }

    /// Cache one fingerprint identification (or a bare fingerprint with
    /// no AcoustID match yet — empty match fields).
    pub fn upsert_fingerprint(&self, record: &FingerprintRecord) -> Result<(), RepositoryError> {
        self.connection.execute(
            "INSERT INTO fingerprints (audio_path, fingerprint, duration_secs, acoustid_id, recording_id, match_title, match_artist, score, checked_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(audio_path) DO UPDATE SET
                 fingerprint = excluded.fingerprint,
                 duration_secs = excluded.duration_secs,
                 acoustid_id = excluded.acoustid_id,
                 recording_id = excluded.recording_id,
                 match_title = excluded.match_title,
                 match_artist = excluded.match_artist,
                 score = excluded.score,
                 checked_at = excluded.checked_at",
            params![
                record.audio_path,
                record.fingerprint,
                record.duration_secs,
                record.acoustid_id,
                record.recording_id,
                record.match_title,
                record.match_artist,
                record.score,
                record.checked_at,
            ],
        )?;
        Ok(())
    }

    /// Every cached fingerprint record, keyed by audio path.
    pub fn fingerprint_map(
        &self,
    ) -> Result<std::collections::HashMap<String, FingerprintRecord>, RepositoryError> {
        let mut statement = self.connection.prepare(
            "SELECT audio_path, fingerprint, duration_secs, acoustid_id, recording_id, match_title, match_artist, score, checked_at FROM fingerprints",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(FingerprintRecord {
                audio_path: row.get(0)?,
                fingerprint: row.get(1)?,
                duration_secs: row.get(2)?,
                acoustid_id: row.get(3)?,
                recording_id: row.get(4)?,
                match_title: row.get(5)?,
                match_artist: row.get(6)?,
                score: row.get(7)?,
                checked_at: row.get(8)?,
            })
        })?;
        let mut map = std::collections::HashMap::new();
        for row in rows {
            let record = row?;
            map.insert(record.audio_path.clone(), record);
        }
        Ok(map)
    }

    pub fn queue_remove(&self, audio_path: &str) -> Result<(), RepositoryError> {
        self.connection.execute(
            "DELETE FROM queue_items WHERE audio_path = ?1",
            params![audio_path],
        )?;
        Ok(())
    }

    pub fn queue_clear(&self) -> Result<(), RepositoryError> {
        self.connection.execute("DELETE FROM queue_items", [])?;
        Ok(())
    }

    /// Remove and return the head of the manual queue, if any.
    pub fn queue_pop_front(&self) -> Result<Option<String>, RepositoryError> {
        let mut statement = self
            .connection
            .prepare("SELECT audio_path FROM queue_items ORDER BY position LIMIT 1")?;
        let head = statement
            .query_row([], |row| row.get::<_, String>(0))
            .optional()?;
        if let Some(path) = &head {
            self.connection.execute(
                "DELETE FROM queue_items WHERE audio_path = ?1",
                params![path],
            )?;
        }
        Ok(head)
    }

    /// Groups of tracks sharing normalized artist+title (the same recording
    /// in multiple copies/formats), with the recommended keeper first.
    pub fn duplicate_groups(&self) -> Result<Vec<DuplicateGroup>, RepositoryError> {
        let tracks = self.tracks()?;
        let metadata = self.track_metadata_map()?;
        let mut groups: std::collections::HashMap<String, Vec<Track>> =
            std::collections::HashMap::new();
        for track in tracks {
            let key = format!(
                "{}|{}",
                crate::matching::normalize_title(&track.artist),
                crate::matching::normalize_title(&track.title)
            );
            groups.entry(key).or_default().push(track);
        }
        let ext_rank = |path: &str| -> i64 {
            let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
            match ext.as_str() {
                "flac" | "wav" | "wave" | "ape" | "wv" | "aiff" | "aif" | "alac" => 4,
                "m4a" | "aac" | "ogg" | "oga" | "opus" => 3,
                "mp3" | "wma" => 2,
                _ => 1,
            }
        };
        let status_rank = |status: LyricsStatus| match status {
            LyricsStatus::Synced => 2,
            LyricsStatus::Plain | LyricsStatus::Suspicious => 1,
            LyricsStatus::Missing => 0,
        };
        let mut result = Vec::new();
        for (key, mut copies) in groups {
            if copies.len() < 2 {
                continue;
            }
            // Keeper first: highest bitrate wins (then largest file, best
            // container, lyrics present) — the duplicates cleanup promise.
            copies.sort_by(|a, b| {
                let score = |t: &Track| {
                    let meta = metadata.get(&t.audio_path);
                    (
                        meta.and_then(|m| m.bitrate_kbps).unwrap_or(0),
                        meta.and_then(|m| m.file_size_bytes).unwrap_or(0),
                        ext_rank(&t.audio_path),
                        status_rank(t.status),
                    )
                };
                score(b).cmp(&score(a))
            });
            let keeper = copies[0].clone();
            result.push(DuplicateGroup {
                key,
                artist: keeper.artist.clone(),
                title: keeper.title.clone(),
                keeper: keeper.audio_path.clone(),
                extras: copies[1..].iter().map(|t| t.audio_path.clone()).collect(),
            });
        }
        result.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(result)
    }

    /// Move duplicate extras out of the library into `_Duplicates` folders
    /// (sidecar lyrics travel with their audio; nothing is deleted that
    /// can't be moved back by hand), then fix the DB rows by deleting the
    /// old paths and rescanning the affected roots. With `dry_run`, only
    /// the plan is computed.
    pub fn resolve_duplicates(
        &self,
        dry_run: bool,
        dest_root: Option<&Path>,
    ) -> Result<Vec<DuplicateResolution>, RepositoryError> {
        let groups = self.duplicate_groups()?;
        let registered = self.directories()?;
        let mut resolutions = Vec::new();
        let mut moved_old_paths: Vec<String> = Vec::new();
        let mut affected_roots: Vec<PathBuf> = Vec::new();
        for group in &groups {
            let mut moved = Vec::new();
            for extra in &group.extras {
                let src = PathBuf::from(extra);
                // Destination: <root>/_Duplicates/<path relative to root>,
                // or <dest_root>/<relative> when a root was given.
                let (root_dir, rel) = match registered
                    .iter()
                    .filter_map(|dir| {
                        src.strip_prefix(dir)
                            .ok()
                            .map(|rel| (PathBuf::from(dir), rel.to_path_buf()))
                    })
                    .max_by_key(|(dir, _)| dir.as_os_str().len())
                {
                    Some(pair) => pair,
                    None => (
                        src.parent()
                            .and_then(|p| p.parent())
                            .map(Path::to_path_buf)
                            .unwrap_or_else(|| PathBuf::from(".")),
                        PathBuf::from(src.file_name().unwrap_or_default()),
                    ),
                };
                let base = dest_root
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| root_dir.join("_Duplicates"));
                let dest = base.join(&rel);
                if !dry_run {
                    if let Some(parent) = dest.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    move_file(&src, &dest)?;
                    // Sidecar lyrics travel with the audio.
                    if let Ok(Some(track)) = self.track(&src.to_string_lossy()) {
                        let sidecar = PathBuf::from(&track.lrc_path);
                        if sidecar.is_file() {
                            let sidecar_dest =
                                dest.with_extension(sidecar.extension().unwrap_or_default());
                            let _ = move_file(&sidecar, &sidecar_dest);
                        }
                    }
                    moved_old_paths.push(extra.clone());
                    if !affected_roots.contains(&root_dir) {
                        affected_roots.push(root_dir);
                    }
                }
                moved.push((extra.clone(), dest.to_string_lossy().into_owned()));
            }
            resolutions.push(DuplicateResolution {
                keeper: group.keeper.clone(),
                moved,
            });
        }
        if !dry_run && !moved_old_paths.is_empty() {
            // Carry the user's own markings over to each keeper before
            // the extras' rows go: a favorited or 5-starred copy should
            // not lose that just because the file moved. Play counts
            // stay with their history rows (undo manifests key by path).
            for resolution in &resolutions {
                let extras: Vec<String> = resolution
                    .moved
                    .iter()
                    .map(|(from, _)| from.clone())
                    .collect();
                self.transfer_user_state(&resolution.keeper, &extras)?;
            }
            self.delete_tracks(&moved_old_paths)?;
            let existing = self.get_tracks_map()?;
            for root in &affected_roots {
                if let Ok(result) =
                    crate::scanner::scan_directory_incremental(root, Some(&existing))
                {
                    self.upsert_scan(&result.changed_tracks, &result.metadata)?;
                }
            }
        }
        Ok(resolutions)
    }

    /// Move fingerprint-duplicate extras into `_Duplicates` folders (same
    /// rules as `resolve_duplicates`: sidecars travel, DB rows are fixed
    /// by deleting the old paths and rescanning the affected roots).
    /// With `dry_run`, only the `(from, to)` plan is returned.
    pub fn resolve_content_duplicates(
        &self,
        extras: &[String],
        dry_run: bool,
    ) -> Result<Vec<(String, String)>, RepositoryError> {
        let registered = self.directories()?;
        let mut moved: Vec<(String, String)> = Vec::new();
        let mut moved_old_paths: Vec<String> = Vec::new();
        let mut affected_roots: Vec<PathBuf> = Vec::new();
        for extra in extras {
            let src = PathBuf::from(extra);
            let (root_dir, rel) = match registered
                .iter()
                .filter_map(|dir| {
                    src.strip_prefix(dir)
                        .ok()
                        .map(|rel| (PathBuf::from(dir), rel.to_path_buf()))
                })
                .max_by_key(|(dir, _)| dir.as_os_str().len())
            {
                Some(pair) => pair,
                None => (
                    src.parent()
                        .and_then(|p| p.parent())
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| PathBuf::from(".")),
                    PathBuf::from(src.file_name().unwrap_or_default()),
                ),
            };
            let dest = root_dir.join("_Duplicates").join(&rel);
            if !dry_run {
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                move_file(&src, &dest)?;
                if let Ok(Some(track)) = self.track(&src.to_string_lossy()) {
                    let sidecar = PathBuf::from(&track.lrc_path);
                    if sidecar.is_file() {
                        let sidecar_dest =
                            dest.with_extension(sidecar.extension().unwrap_or_default());
                        let _ = move_file(&sidecar, &sidecar_dest);
                    }
                }
                moved_old_paths.push(extra.clone());
                if !affected_roots.contains(&root_dir) {
                    affected_roots.push(root_dir);
                }
            }
            moved.push((extra.clone(), dest.to_string_lossy().into_owned()));
        }
        if !dry_run && !moved_old_paths.is_empty() {
            self.delete_tracks(&moved_old_paths)?;
            let existing = self.get_tracks_map()?;
            for root in &affected_roots {
                if let Ok(result) =
                    crate::scanner::scan_directory_incremental(root, Some(&existing))
                {
                    self.upsert_scan(&result.changed_tracks, &result.metadata)?;
                }
            }
        }
        Ok(moved)
    }

    pub fn cached_lyrics(
        &self,
        audio_path: &str,
        provider: ProviderName,
    ) -> Result<Option<ProviderLyrics>, RepositoryError> {
        let mut statement = self.connection.prepare(
            "SELECT synced, plain, confidence FROM lyrics_cache
             WHERE audio_path = ?1 AND provider = ?2 AND expires_at > unixepoch()",
        )?;
        statement
            .query_row(params![audio_path, provider.label()], |row| {
                Ok(ProviderLyrics {
                    provider,
                    synced: row.get(0)?,
                    plain: row.get(1)?,
                    confidence: row.get(2)?,
                })
            })
            .optional()
            .map_err(RepositoryError::from)
    }

    pub fn cache_lyrics(
        &self,
        audio_path: &str,
        lyrics: &ProviderLyrics,
        ttl_seconds: u64,
    ) -> Result<(), RepositoryError> {
        self.connection.execute(
            "INSERT INTO lyrics_cache
                (audio_path, provider, synced, plain, confidence, cached_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, unixepoch(), unixepoch() + ?6)
             ON CONFLICT(audio_path, provider) DO UPDATE SET
                synced = excluded.synced,
                plain = excluded.plain,
                confidence = excluded.confidence,
                cached_at = excluded.cached_at,
                expires_at = excluded.expires_at",
            params![
                audio_path,
                lyrics.provider.label(),
                lyrics.synced,
                lyrics.plain,
                lyrics.confidence,
                ttl_seconds as i64,
            ],
        )?;
        Ok(())
    }

    /// Delete expired `lyrics_cache` rows (and any row whose `expires_at` is
    /// in the past). Returns the number of rows removed. The cache is a
    /// convenience store, so sweeping it never touches the library itself.
    pub fn purge_expired_lyrics_cache(&self) -> Result<usize, RepositoryError> {
        let removed = self.connection.execute(
            "DELETE FROM lyrics_cache WHERE expires_at <= unixepoch()",
            [],
        )?;
        Ok(removed)
    }

    pub fn create_batch_job(
        &self,
        job_type: &str,
        mode: &str,
        items: &[BatchJobItemDraft],
    ) -> Result<i64, RepositoryError> {
        let transaction = self.connection.unchecked_transaction()?;
        transaction.execute(
            "INSERT INTO batch_jobs (job_type, mode, total_tracks, completed_tracks, status)
             VALUES (?1, ?2, ?3, 0, 'running')",
            params![job_type, mode, items.len() as i64],
        )?;
        let job_id = transaction.last_insert_rowid();

        for item in items {
            transaction.execute(
                "INSERT INTO batch_job_items
                    (job_id, audio_path, lrc_path, artist, title, album, issue_reason, status, diff_preview)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8)",
                params![
                    job_id,
                    item.audio_path,
                    item.lrc_path,
                    item.artist,
                    item.title,
                    item.album,
                    item.issue_reason,
                    item.diff_preview,
                ],
            )?;
        }
        transaction.commit()?;
        Ok(job_id)
    }

    pub fn update_batch_job_status(
        &self,
        job_id: i64,
        status: &str,
    ) -> Result<(), RepositoryError> {
        self.connection.execute(
            "UPDATE batch_jobs SET status = ?1, updated_at = unixepoch() WHERE id = ?2",
            params![status, job_id],
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_batch_job_item_progress(
        &self,
        job_id: i64,
        audio_path: &str,
        status: &str,
        provider: Option<&str>,
        score: Option<f64>,
        selection_reason: Option<&str>,
        diff_preview: Option<&str>,
        error: Option<&str>,
    ) -> Result<(), RepositoryError> {
        let transaction = self.connection.unchecked_transaction()?;
        transaction.execute(
            "UPDATE batch_job_items SET
                status = ?1,
                provider = ?2,
                score = ?3,
                selection_reason = ?4,
                diff_preview = COALESCE(?5, diff_preview),
                error_message = ?6,
                updated_at = unixepoch()
             WHERE job_id = ?7 AND audio_path = ?8",
            params![
                status,
                provider,
                score,
                selection_reason,
                diff_preview,
                error,
                job_id,
                audio_path
            ],
        )?;

        transaction.execute(
            "UPDATE batch_jobs SET
                completed_tracks = (
                    SELECT COUNT(*) FROM batch_job_items
                    WHERE job_id = ?1 AND status != 'pending'
                ),
                updated_at = unixepoch()
             WHERE id = ?1",
            params![job_id],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn get_resumable_batch_job(&self) -> Result<Option<BatchJobRecord>, RepositoryError> {
        let mut statement = self.connection.prepare(
            "SELECT id, job_type, mode, total_tracks, completed_tracks, status, created_at, updated_at
             FROM batch_jobs
             WHERE status IN ('running', 'paused')
             ORDER BY id DESC LIMIT 1",
        )?;
        let job = statement
            .query_row([], |row| {
                Ok(BatchJobRecord {
                    id: row.get(0)?,
                    job_type: row.get(1)?,
                    mode: row.get(2)?,
                    total_tracks: row.get::<_, i64>(3)? as usize,
                    completed_tracks: row.get::<_, i64>(4)? as usize,
                    status: row.get(5)?,
                    created_at: row.get(6)?,
                    updated_at: row.get(7)?,
                })
            })
            .optional()?;
        Ok(job)
    }

    pub fn get_batch_job_items(
        &self,
        job_id: i64,
    ) -> Result<Vec<BatchJobItemRecord>, RepositoryError> {
        let mut statement = self.connection.prepare(
            "SELECT id, job_id, audio_path, lrc_path, artist, title, album, issue_reason, status, provider, score, selection_reason, diff_preview, error_message, updated_at
             FROM batch_job_items
             WHERE job_id = ?1
             ORDER BY id ASC",
        )?;
        let items = statement
            .query_map(params![job_id], |row| {
                Ok(BatchJobItemRecord {
                    id: row.get(0)?,
                    job_id: row.get(1)?,
                    audio_path: row.get(2)?,
                    lrc_path: row.get(3)?,
                    artist: row.get(4)?,
                    title: row.get(5)?,
                    album: row.get(6)?,
                    issue_reason: row.get(7)?,
                    status: row.get(8)?,
                    provider: row.get(9)?,
                    score: row.get(10)?,
                    selection_reason: row.get(11)?,
                    diff_preview: row.get(12)?,
                    error_message: row.get(13)?,
                    updated_at: row.get(14)?,
                })
            })?
            .collect::<Result<Vec<BatchJobItemRecord>, _>>()?;
        Ok(items)
    }

    pub fn get_pending_batch_job_items(
        &self,
        job_id: i64,
    ) -> Result<Vec<BatchJobItemRecord>, RepositoryError> {
        let mut statement = self.connection.prepare(
            "SELECT id, job_id, audio_path, lrc_path, artist, title, album, issue_reason, status, provider, score, selection_reason, diff_preview, error_message, updated_at
             FROM batch_job_items
             WHERE job_id = ?1 AND status = 'pending'
             ORDER BY id ASC",
        )?;
        let items = statement
            .query_map(params![job_id], |row| {
                Ok(BatchJobItemRecord {
                    id: row.get(0)?,
                    job_id: row.get(1)?,
                    audio_path: row.get(2)?,
                    lrc_path: row.get(3)?,
                    artist: row.get(4)?,
                    title: row.get(5)?,
                    album: row.get(6)?,
                    issue_reason: row.get(7)?,
                    status: row.get(8)?,
                    provider: row.get(9)?,
                    score: row.get(10)?,
                    selection_reason: row.get(11)?,
                    diff_preview: row.get(12)?,
                    error_message: row.get(13)?,
                    updated_at: row.get(14)?,
                })
            })?
            .collect::<Result<Vec<BatchJobItemRecord>, _>>()?;
        Ok(items)
    }

    pub fn get_latest_batch_results(
        &self,
        limit: usize,
    ) -> Result<Vec<BatchJobItemRecord>, RepositoryError> {
        let mut statement = self.connection.prepare(
            "SELECT id, job_id, audio_path, lrc_path, artist, title, album, issue_reason, status, provider, score, selection_reason, diff_preview, error_message, updated_at
             FROM batch_job_items
             WHERE status != 'pending'
             ORDER BY updated_at DESC, id DESC
             LIMIT ?1",
        )?;
        let items = statement
            .query_map(params![limit as i64], |row| {
                Ok(BatchJobItemRecord {
                    id: row.get(0)?,
                    job_id: row.get(1)?,
                    audio_path: row.get(2)?,
                    lrc_path: row.get(3)?,
                    artist: row.get(4)?,
                    title: row.get(5)?,
                    album: row.get(6)?,
                    issue_reason: row.get(7)?,
                    status: row.get(8)?,
                    provider: row.get(9)?,
                    score: row.get(10)?,
                    selection_reason: row.get(11)?,
                    diff_preview: row.get(12)?,
                    error_message: row.get(13)?,
                    updated_at: row.get(14)?,
                })
            })?
            .collect::<Result<Vec<BatchJobItemRecord>, _>>()?;
        Ok(items)
    }

    pub fn dismiss_batch_job(&self, job_id: i64) -> Result<(), RepositoryError> {
        self.connection.execute(
            "UPDATE batch_jobs SET status = 'cancelled', updated_at = unixepoch() WHERE id = ?1",
            params![job_id],
        )?;
        Ok(())
    }

    fn initialize(&self) -> Result<(), RepositoryError> {
        self.connection.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA journal_mode = WAL;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS directories (
                 path TEXT PRIMARY KEY,
                 added_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS tracks (
                 id INTEGER PRIMARY KEY,
                 audio_path TEXT NOT NULL UNIQUE,
                 artist TEXT NOT NULL,
                 title TEXT NOT NULL,
                 album TEXT NOT NULL,
                 duration REAL,
                 lrc_path TEXT NOT NULL,
                 lrc_status TEXT NOT NULL,
                 lyrics_source TEXT,
                 mtime REAL,
                 last_checked REAL,
                 suspicious_reason TEXT,
                 offset_ms INTEGER NOT NULL DEFAULT 0,
                 audit_approved INTEGER NOT NULL DEFAULT 0,
                 created_at INTEGER NOT NULL DEFAULT (unixepoch()),
                 updated_at INTEGER NOT NULL DEFAULT (unixepoch())
             );
             CREATE INDEX IF NOT EXISTS idx_tracks_status ON tracks(lrc_status);
             CREATE INDEX IF NOT EXISTS idx_tracks_artist ON tracks(artist);
             CREATE INDEX IF NOT EXISTS idx_tracks_album ON tracks(album);
             CREATE TABLE IF NOT EXISTS history (
                 id INTEGER PRIMARY KEY,
                 audio_path TEXT NOT NULL,
                 action TEXT NOT NULL,
                 provider TEXT,
                 details TEXT,
                 created_at INTEGER NOT NULL DEFAULT (unixepoch())
             );
             CREATE TABLE IF NOT EXISTS favorites (
                audio_path TEXT PRIMARY KEY,
                created_at INTEGER NOT NULL DEFAULT (unixepoch())
            );
             CREATE TABLE IF NOT EXISTS ratings (
                audio_path TEXT PRIMARY KEY,
                rating INTEGER NOT NULL CHECK (rating BETWEEN 1 AND 5),
                created_at INTEGER NOT NULL DEFAULT (unixepoch()),
                updated_at INTEGER NOT NULL DEFAULT (unixepoch())
            );
            CREATE TABLE IF NOT EXISTS lyrics_cache (
                 audio_path TEXT NOT NULL,
                 provider TEXT NOT NULL,
                 synced TEXT,
                 plain TEXT,
                 confidence REAL NOT NULL,
                 cached_at INTEGER NOT NULL,
                 expires_at INTEGER NOT NULL,
                 PRIMARY KEY (audio_path, provider)
             );
             CREATE TABLE IF NOT EXISTS track_metadata (
                 audio_path TEXT PRIMARY KEY,
                 genre TEXT,
                 year INTEGER,
                 bitrate_kbps INTEGER,
                 file_size_bytes INTEGER,
                 has_word_timings INTEGER NOT NULL DEFAULT 0,
                 loudness_lufs REAL
             );
             CREATE TABLE IF NOT EXISTS playlists (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 name TEXT NOT NULL UNIQUE,
                 created_at INTEGER NOT NULL DEFAULT (unixepoch())
             );
             CREATE TABLE IF NOT EXISTS playlist_tracks (
                 playlist_id INTEGER NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
                 position INTEGER NOT NULL,
                 audio_path TEXT NOT NULL,
                 PRIMARY KEY (playlist_id, position)
             );
             CREATE INDEX IF NOT EXISTS idx_playlist_tracks_playlist ON playlist_tracks(playlist_id, position);
             CREATE TABLE IF NOT EXISTS queue_items (
                 position INTEGER PRIMARY KEY,
                 audio_path TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS batch_jobs (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 job_type TEXT NOT NULL,
                 mode TEXT NOT NULL,
                 total_tracks INTEGER NOT NULL,
                 completed_tracks INTEGER NOT NULL DEFAULT 0,
                 status TEXT NOT NULL,
                 created_at INTEGER NOT NULL DEFAULT (unixepoch()),
                 updated_at INTEGER NOT NULL DEFAULT (unixepoch())
             );
             CREATE TABLE IF NOT EXISTS batch_job_items (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 job_id INTEGER NOT NULL REFERENCES batch_jobs(id) ON DELETE CASCADE,
                 audio_path TEXT NOT NULL,
                 lrc_path TEXT NOT NULL,
                 artist TEXT NOT NULL,
                 title TEXT NOT NULL,
                 album TEXT NOT NULL,
                 issue_reason TEXT,
                 status TEXT NOT NULL DEFAULT 'pending',
                 provider TEXT,
                 score REAL,
                 selection_reason TEXT,
                 diff_preview TEXT,
                 error_message TEXT,
                 created_at INTEGER NOT NULL DEFAULT (unixepoch()),
                 updated_at INTEGER NOT NULL DEFAULT (unixepoch()),
                 UNIQUE(job_id, audio_path)
             );
             CREATE INDEX IF NOT EXISTS idx_batch_job_items_job_status ON batch_job_items(job_id, status);
             CREATE TABLE IF NOT EXISTS fingerprints (
                 audio_path TEXT PRIMARY KEY,
                 fingerprint TEXT NOT NULL,
                 duration_secs INTEGER NOT NULL DEFAULT 0,
                 acoustid_id TEXT NOT NULL DEFAULT '',
                 recording_id TEXT NOT NULL DEFAULT '',
                 match_title TEXT NOT NULL DEFAULT '',
                 match_artist TEXT NOT NULL DEFAULT '',
                 score REAL NOT NULL DEFAULT 0,
                 checked_at INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS smart_playlists (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 name TEXT NOT NULL UNIQUE,
                 rules_json TEXT NOT NULL,
                 created_at INTEGER NOT NULL DEFAULT (unixepoch())
             );",
        )?;

        // Migration: add columns if they don't exist (safe for existing DBs)
        let _ = self
            .connection
            .execute("ALTER TABLE tracks ADD COLUMN mtime REAL", []);
        let _ = self
            .connection
            .execute("ALTER TABLE tracks ADD COLUMN last_checked REAL", []);
        let _ = self
            .connection
            .execute("ALTER TABLE tracks ADD COLUMN suspicious_reason TEXT", []);
        let _ = self.connection.execute(
            "ALTER TABLE tracks ADD COLUMN offset_ms INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = self.connection.execute(
            "ALTER TABLE tracks ADD COLUMN audit_approved INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = self
            .connection
            .execute("ALTER TABLE history ADD COLUMN job_id INTEGER", []);
        let _ = self
            .connection
            .execute("ALTER TABLE history ADD COLUMN undo_ref TEXT", []);

        // Create indexes for migrated columns after ensuring columns exist
        let _ = self.connection.execute(
            "CREATE INDEX IF NOT EXISTS idx_tracks_mtime ON tracks(mtime)",
            [],
        );
        let _ = self.connection.execute(
            "CREATE INDEX IF NOT EXISTS idx_tracks_last_checked ON tracks(last_checked)",
            [],
        );

        Ok(())
    }

    pub fn migrate_legacy_db_if_needed(&self) -> Result<(), RepositoryError> {
        let dir_count: i64 = self
            .connection
            .query_row("SELECT COUNT(*) FROM directories", [], |r| r.get(0))
            .unwrap_or(0);

        if dir_count > 0 {
            return Ok(());
        }

        if let Some(legacy_dir) = crate::config::legacy_app_data_dir() {
            let legacy_db_path = legacy_dir.join("library.db");
            if legacy_db_path.is_file() {
                self.import_from_legacy_db(&legacy_db_path)?;
            }
        }
        Ok(())
    }

    pub fn import_from_legacy_db(&self, legacy_db_path: &Path) -> Result<(), RepositoryError> {
        let legacy_conn = match Connection::open_with_flags(
            legacy_db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        ) {
            Ok(c) => c,
            Err(_) => return Ok(()),
        };

        // Migrate directories
        if let Ok(mut stmt) = legacy_conn.prepare("SELECT path, added_at FROM directories") {
            if let Ok(rows) = stmt.query_map([], |row| {
                let path: String = row.get(0)?;
                let added_at: f64 = row.get(1).unwrap_or(0.0);
                Ok((path, added_at as i64))
            }) {
                for entry in rows.flatten() {
                    let _ = self.connection.execute(
                        "INSERT OR IGNORE INTO directories (path, added_at) VALUES (?1, ?2)",
                        params![entry.0, entry.1],
                    );
                }
            }
        }

        // Migrate tracks
        if let Ok(mut stmt) = legacy_conn.prepare(
            "SELECT audio_path, artist, title, album, duration, lrc_path, lrc_status, lyrics_source, mtime, last_checked FROM tracks"
        ) {
            if let Ok(mut insert_stmt) = self.connection.prepare(
                "INSERT OR IGNORE INTO tracks (audio_path, artist, title, album, duration, lrc_path, lrc_status, lyrics_source, mtime, last_checked)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)"
            ) {
                if let Ok(rows) = stmt.query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<f64>>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, Option<String>>(7)?,
                        row.get::<_, Option<f64>>(8)?,
                        row.get::<_, Option<f64>>(9)?,
                    ))
                }) {
                    for track in rows.flatten() {
                        let _ = insert_stmt.execute(params![
                            track.0,
                            track.1,
                            track.2,
                            track.3,
                            track.4,
                            track.5,
                            track.6,
                            track.7,
                            track.8,
                            track.9,
                        ]);
                    }
                }
            }
        }

        Ok(())
    }
}

fn status_name(status: LyricsStatus) -> &'static str {
    match status {
        LyricsStatus::Missing => "missing",
        LyricsStatus::Plain => "plain",
        LyricsStatus::Synced => "synced",
        LyricsStatus::Suspicious => "suspicious",
    }
}

fn parse_status(status: &str) -> LyricsStatus {
    match status {
        "plain" => LyricsStatus::Plain,
        "synced" => LyricsStatus::Synced,
        "suspicious" => LyricsStatus::Suspicious,
        _ => LyricsStatus::Missing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_missing_tag_metadata_flags_unprobed_tracks_only() {
        let database = LibraryDb::open_in_memory().unwrap();
        let mk = |audio_path: &str| Track {
            audio_path: audio_path.to_string(),
            lrc_path: Path::new(audio_path)
                .with_extension("lrc")
                .to_string_lossy()
                .into_owned(),
            artist: "Artist".to_string(),
            title: "Song".to_string(),
            album: "Album".to_string(),
            duration_seconds: Some(180.0),
            status: LyricsStatus::Synced,
            mtime: None,
            last_checked: None,
            suspicious_reason: None,
            lyrics_offset_ms: 0,
            audit_approved: false,
        };
        database
            .upsert_tracks(&[
                mk("/music/NoRow.mp3"),
                mk("/music/Unprobed.mp3"),
                mk("/music/Probed.mp3"),
            ])
            .unwrap();
        // Unprobed: a metadata row from the mtime fast path (size only).
        database
            .upsert_track_metadata(&[TrackMetadata {
                audio_path: "/music/Unprobed.mp3".to_string(),
                file_size_bytes: Some(1234),
                ..Default::default()
            }])
            .unwrap();
        // Probed: bitrate captured.
        database
            .upsert_track_metadata(&[TrackMetadata {
                audio_path: "/music/Probed.mp3".to_string(),
                genre: Some("Rock".to_string()),
                bitrate_kbps: Some(320),
                ..Default::default()
            }])
            .unwrap();

        let missing = database.paths_missing_tag_metadata().unwrap();
        assert!(
            missing.contains("/music/NoRow.mp3"),
            "no metadata row at all"
        );
        assert!(
            missing.contains("/music/Unprobed.mp3"),
            "row without bitrate = never probed"
        );
        assert!(
            !missing.contains("/music/Probed.mp3"),
            "probed tracks are not re-probed"
        );
    }

    #[test]
    fn prune_missing_tracks_under_removes_only_vanished_paths() {
        let database = LibraryDb::open_in_memory().unwrap();
        let mk = |audio_path: &str| Track {
            audio_path: audio_path.to_string(),
            lrc_path: Path::new(audio_path)
                .with_extension("lrc")
                .to_string_lossy()
                .into_owned(),
            artist: "Artist".to_string(),
            title: "Song".to_string(),
            album: "Album".to_string(),
            duration_seconds: Some(180.0),
            status: LyricsStatus::Synced,
            mtime: None,
            last_checked: None,
            suspicious_reason: None,
            lyrics_offset_ms: 0,
            audit_approved: false,
        };
        database
            .upsert_tracks(&[mk("/music/A.mp3"), mk("/music/B.mp3"), mk("/other/C.mp3")])
            .unwrap();
        database.set_favorite("/music/B.mp3", true).unwrap();

        let present: std::collections::HashSet<String> =
            ["/music/A.mp3".to_string()].into_iter().collect();
        let pruned = database
            .prune_missing_tracks_under(Path::new("/music"), &present)
            .unwrap();

        assert_eq!(pruned, 1);
        assert!(database.track("/music/A.mp3").unwrap().is_some());
        assert!(database.track("/music/B.mp3").unwrap().is_none());
        assert!(
            database.track("/other/C.mp3").unwrap().is_some(),
            "tracks under other roots are untouched"
        );
        assert!(
            !database
                .favorite_paths()
                .unwrap()
                .contains(&"/music/B.mp3".to_string()),
            "favorites of pruned tracks are removed too"
        );
    }

    #[test]
    fn persists_directories_and_track_status() {
        let database = LibraryDb::open_in_memory().unwrap();
        database.add_directory("/music").unwrap();
        database
            .upsert_tracks(&[Track {
                audio_path: "/music/Artist - Song.mp3".to_string(),
                lrc_path: "/music/Artist - Song.lrc".to_string(),
                artist: "Artist".to_string(),
                title: "Song".to_string(),
                album: "Album".to_string(),
                duration_seconds: Some(180.0),
                status: LyricsStatus::Synced,
                mtime: None,
                last_checked: None,
                suspicious_reason: None,
                lyrics_offset_ms: 0,
                audit_approved: false,
            }])
            .unwrap();

        assert_eq!(database.directories().unwrap(), vec!["/music"]);
        assert_eq!(database.tracks().unwrap()[0].status, LyricsStatus::Synced);
        assert_eq!(database.tracks().unwrap().len(), 1);
        database
            .update_lyrics_status(
                "/music/Artist - Song.mp3",
                LyricsStatus::Plain,
                Some("Genius"),
            )
            .unwrap();
        assert_eq!(database.tracks().unwrap()[0].status, LyricsStatus::Plain);
        let lyrics = ProviderLyrics {
            provider: ProviderName::Lrclib,
            synced: Some("[00:01]cached".to_string()),
            plain: None,
            confidence: 0.9,
        };
        database
            .cache_lyrics("/music/Artist - Song.mp3", &lyrics, 3600)
            .unwrap();
        assert_eq!(
            database
                .cached_lyrics("/music/Artist - Song.mp3", ProviderName::Lrclib)
                .unwrap()
                .unwrap()
                .synced,
            lyrics.synced
        );
    }

    #[test]
    fn purge_expired_lyrics_cache_removes_only_expired_rows() {
        let database = LibraryDb::open_in_memory().unwrap();
        let lyrics = ProviderLyrics {
            provider: ProviderName::Lrclib,
            synced: Some("[00:01]cached".to_string()),
            plain: None,
            confidence: 0.9,
        };
        database
            .cache_lyrics("/music/expired.mp3", &lyrics, 0)
            .unwrap();
        database
            .cache_lyrics("/music/fresh.mp3", &lyrics, 3600)
            .unwrap();
        let removed = database.purge_expired_lyrics_cache().unwrap();
        assert_eq!(removed, 1, "only the expired row is purged");
        assert!(database
            .cached_lyrics("/music/expired.mp3", ProviderName::Lrclib)
            .unwrap()
            .is_none());
        assert!(database
            .cached_lyrics("/music/fresh.mp3", ProviderName::Lrclib)
            .unwrap()
            .is_some());
    }

    #[test]
    fn imports_legacy_database_records() {
        let legacy_db_path = std::env::temp_dir().join(format!(
            "legacy_lib_{}.db",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let legacy_conn = Connection::open(&legacy_db_path).unwrap();
        legacy_conn
            .execute_batch(
                "CREATE TABLE directories (path TEXT PRIMARY KEY, added_at REAL);
                 CREATE TABLE tracks (
                     id INTEGER PRIMARY KEY,
                     audio_path TEXT UNIQUE,
                     artist TEXT,
                     title TEXT,
                     album TEXT,
                     duration REAL,
                     lrc_path TEXT,
                     lrc_status TEXT,
                     lyrics_source TEXT,
                     mtime REAL,
                     last_checked REAL,
                     created_at REAL
                 );
                 INSERT INTO directories VALUES ('/legacy/music', 1700000000.0);
                 INSERT INTO tracks (audio_path, artist, title, album, duration, lrc_path, lrc_status)
                 VALUES ('/legacy/music/song.mp3', 'Legacy Artist', 'Legacy Song', 'Legacy Album', 210.0, '/legacy/music/song.lrc', 'synced');",
            )
            .unwrap();
        drop(legacy_conn);

        let new_db = LibraryDb::open_in_memory().unwrap();
        new_db.import_from_legacy_db(&legacy_db_path).unwrap();
        let _ = std::fs::remove_file(&legacy_db_path);

        let dirs = new_db.directories().unwrap();
        assert_eq!(dirs, vec!["/legacy/music".to_string()]);

        let tracks = new_db.tracks().unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].audio_path, "/legacy/music/song.mp3");
        assert_eq!(tracks[0].artist, "Legacy Artist");
        assert_eq!(tracks[0].status, LyricsStatus::Synced);
        assert_eq!(tracks[0].suspicious_reason, None);
    }

    #[test]
    fn test_suspicious_reason_persisted_and_migrated() {
        let db = LibraryDb::open_in_memory().unwrap();
        let track = Track {
            audio_path: "/music/test.mp3".to_string(),
            lrc_path: "/music/test.lrc".to_string(),
            artist: "Artist".to_string(),
            title: "Title".to_string(),
            album: "Album".to_string(),
            duration_seconds: Some(180.0),
            status: LyricsStatus::Suspicious,
            mtime: Some(100.0),
            last_checked: None,
            suspicious_reason: Some("Offset: +2.00s".to_string()),
            lyrics_offset_ms: 200,
            audit_approved: false,
        };
        db.upsert_tracks(std::slice::from_ref(&track)).unwrap();

        let loaded = db.track("/music/test.mp3").unwrap().unwrap();
        assert_eq!(loaded.status, LyricsStatus::Suspicious);
        assert_eq!(loaded.suspicious_reason.as_deref(), Some("Offset: +2.00s"));

        assert_eq!(loaded.lyrics_offset_ms, 200);

        db.update_track_offset("/music/test.mp3", -500).unwrap();
        assert_eq!(db.get_track_offset("/music/test.mp3").unwrap(), -500);
        let updated_offset = db.track("/music/test.mp3").unwrap().unwrap();
        assert_eq!(updated_offset.lyrics_offset_ms, -500);

        db.update_lyrics_status_with_reason(
            "/music/test.mp3",
            LyricsStatus::Suspicious,
            None,
            Some("Wrong song detected"),
        )
        .unwrap();
        let updated = db.track("/music/test.mp3").unwrap().unwrap();
        assert_eq!(
            updated.suspicious_reason.as_deref(),
            Some("Wrong song detected")
        );

        db.update_lyrics_status("/music/test.mp3", LyricsStatus::Synced, Some("lrclib"))
            .unwrap();
        let synced = db.track("/music/test.mp3").unwrap().unwrap();
        assert_eq!(synced.status, LyricsStatus::Synced);
        assert_eq!(synced.suspicious_reason, None);
        assert_eq!(synced.lyrics_offset_ms, -500);
    }

    #[test]
    fn approve_track_audit_clears_suspicion_and_survives_rescans() {
        let db = LibraryDb::open_in_memory().unwrap();
        let track = Track {
            audio_path: "/music/approved.mp3".to_string(),
            lrc_path: "/music/approved.lrc".to_string(),
            artist: "Artist".to_string(),
            title: "Approved".to_string(),
            album: "Album".to_string(),
            duration_seconds: Some(180.0),
            status: LyricsStatus::Suspicious,
            mtime: Some(100.0),
            last_checked: None,
            suspicious_reason: Some("Wrong song detected".to_string()),
            lyrics_offset_ms: 0,
            audit_approved: false,
        };
        db.upsert_tracks(std::slice::from_ref(&track)).unwrap();

        db.approve_track_audit("/music/approved.mp3").unwrap();
        let approved = db.track("/music/approved.mp3").unwrap().unwrap();
        assert!(approved.audit_approved);
        assert_eq!(approved.status, LyricsStatus::Synced);
        assert_eq!(approved.suspicious_reason, None);

        // A later scan may still report the song as suspicious; the upsert has to
        // keep the approval instead of clearing it again.
        let rescan = Track {
            status: LyricsStatus::Suspicious,
            suspicious_reason: Some("Wrong song detected".to_string()),
            ..track.clone()
        };
        db.upsert_tracks(std::slice::from_ref(&rescan)).unwrap();
        assert!(
            db.track("/music/approved.mp3")
                .unwrap()
                .unwrap()
                .audit_approved
        );

        // Freshly downloaded/edited lyrics must be audited again.
        db.update_lyrics_status("/music/approved.mp3", LyricsStatus::Synced, Some("Lrclib"))
            .unwrap();
        assert!(
            !db.track("/music/approved.mp3")
                .unwrap()
                .unwrap()
                .audit_approved
        );
        assert!(db.tracks().unwrap().iter().all(|t| !t.audit_approved));
    }

    #[test]
    fn test_batch_job_lifecycle_and_crash_resumption() {
        let db = LibraryDb::open_in_memory().unwrap();
        let items = vec![
            BatchJobItemDraft {
                audio_path: "/music/track1.mp3".into(),
                lrc_path: "/music/track1.lrc".into(),
                artist: "Artist 1".into(),
                title: "Track 1".into(),
                album: "Album 1".into(),
                issue_reason: Some("Missing".into()),
                diff_preview: None,
            },
            BatchJobItemDraft {
                audio_path: "/music/track2.mp3".into(),
                lrc_path: "/music/track2.lrc".into(),
                artist: "Artist 2".into(),
                title: "Track 2".into(),
                album: "Album 2".into(),
                issue_reason: Some("Offset: +1.20s".into()),
                diff_preview: None,
            },
        ];

        let job_id = db
            .create_batch_job("fix_safe_issues", "safe_issues", &items)
            .unwrap();

        // 1 item finishes
        db.update_batch_job_item_progress(
            job_id,
            "/music/track1.mp3",
            "completed",
            Some("LRCLIB"),
            Some(0.98),
            Some("Exact title & artist match"),
            Some("+ [00:01]line"),
            None,
        )
        .unwrap();

        // Check resumable job before simulated crash
        let resumable = db
            .get_resumable_batch_job()
            .unwrap()
            .expect("job should be resumable");
        assert_eq!(resumable.id, job_id);
        assert_eq!(resumable.total_tracks, 2);
        assert_eq!(resumable.completed_tracks, 1);
        assert_eq!(resumable.status, "running");

        // Pending items to resume
        let pending = db.get_pending_batch_job_items(job_id).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].audio_path, "/music/track2.mp3");

        // Complete item 2
        db.update_batch_job_item_progress(
            job_id,
            "/music/track2.mp3",
            "completed",
            Some("Internal"),
            Some(1.0),
            Some("Offset adjusted"),
            Some("- [00:01]\n+ [00:02]"),
            None,
        )
        .unwrap();

        db.update_batch_job_status(job_id, "completed").unwrap();

        // No more resumable jobs
        assert!(db.get_resumable_batch_job().unwrap().is_none());

        // Latest result logs
        let logs = db.get_latest_batch_results(10).unwrap();
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[0].provider.as_deref(), Some("Internal"));
        assert_eq!(logs[1].provider.as_deref(), Some("LRCLIB"));
    }

    #[test]
    fn favorites_round_trip_and_unfavorite_removes_row() {
        let db = LibraryDb::open_in_memory().unwrap();
        assert!(db.favorite_paths().unwrap().is_empty());

        db.set_favorite("/music/a.mp3", true).unwrap();
        db.set_favorite("/music/b.mp3", true).unwrap();
        // Favoriting twice is idempotent, not an error or a duplicate.
        db.set_favorite("/music/a.mp3", true).unwrap();
        assert_eq!(
            db.favorite_paths().unwrap(),
            vec!["/music/a.mp3".to_string(), "/music/b.mp3".to_string()]
        );

        db.set_favorite("/music/a.mp3", false).unwrap();
        assert_eq!(
            db.favorite_paths().unwrap(),
            vec!["/music/b.mp3".to_string()]
        );

        // Unfavoriting a track that is not favorited is a no-op.
        db.set_favorite("/music/missing.mp3", false).unwrap();
        assert_eq!(
            db.favorite_paths().unwrap(),
            vec!["/music/b.mp3".to_string()]
        );
    }

    #[test]
    fn recent_played_paths_are_distinct_and_newest_first() {
        let db = LibraryDb::open_in_memory().unwrap();
        assert!(db.recent_played_paths(10).unwrap().is_empty());

        db.record_play("/music/a.mp3").unwrap();
        db.record_play("/music/b.mp3").unwrap();
        // Replaying A moves it ahead of B without duplicating it.
        db.record_play("/music/a.mp3").unwrap();
        assert_eq!(
            db.recent_played_paths(10).unwrap(),
            vec!["/music/a.mp3".to_string(), "/music/b.mp3".to_string()]
        );

        // Non-play history (downloads etc.) never leaks into Recently Played.
        db.add_history("/music/c.mp3", "download", Some("lrclib"), "synced")
            .unwrap();
        assert_eq!(
            db.recent_played_paths(10).unwrap(),
            vec!["/music/a.mp3".to_string(), "/music/b.mp3".to_string()]
        );

        assert_eq!(
            db.recent_played_paths(1).unwrap(),
            vec!["/music/a.mp3".to_string()]
        );
    }

    #[test]
    fn ratings_set_clear_and_map_round_trip() {
        let db = LibraryDb::open_in_memory().unwrap();
        assert_eq!(db.rating_of("/music/a.mp3").unwrap(), 0, "unrated reads 0");

        db.set_rating("/music/a.mp3", 5).unwrap();
        db.set_rating("/music/b.mp3", 2).unwrap();
        assert_eq!(db.rating_of("/music/a.mp3").unwrap(), 5);
        let map = db.ratings_map().unwrap();
        assert_eq!(map.len(), 2);
        assert_eq!(map.get("/music/b.mp3"), Some(&2));

        // Re-rating updates in place; 0 clears (cancels out of the map).
        db.set_rating("/music/a.mp3", 3).unwrap();
        assert_eq!(db.rating_of("/music/a.mp3").unwrap(), 3);
        db.set_rating("/music/a.mp3", 0).unwrap();
        assert_eq!(db.rating_of("/music/a.mp3").unwrap(), 0);
        assert!(!db.ratings_map().unwrap().contains_key("/music/a.mp3"));

        // Out-of-range ratings are rejected and leave state untouched.
        assert!(matches!(
            db.set_rating("/music/b.mp3", 6),
            Err(RepositoryError::InvalidRating(6))
        ));
        assert_eq!(db.rating_of("/music/b.mp3").unwrap(), 2);
    }
}
