//! Library-wide tools: the Restore Center (tag snapshots, rename
//! undo, lyrics versions in one list), listening insights, online
//! playlist import with fuzzy matching, and the organizer launcher.
//!
//! The generic preview confirmations for organize / tag-health /
//! release-tag / ReplayGain live in `tag_editor.rs`; this module owns
//! the dialogs with their own callbacks (restore-center, insights,
//! playlist-import) plus opening the organizer dialog.

use crate::library_model::{load_library_into_ui, open_database, AppState};
use crate::MainWindow;
use slint::{ComponentHandle, ModelRc, VecModel};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

fn format_operation_date(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}",
        tod / 3600,
        (tod % 3600) / 60
    )
}

fn undo_roots() -> Option<(PathBuf, PathBuf)> {
    lyrics_core::app_data_dir()
        .ok()
        .map(|dir| (dir.join("tag-undo"), dir.join("rename-undo")))
}

fn restore_rows(operations: &[lyrics_core::OperationRecord]) -> Vec<crate::ActionListRow> {
    operations
        .iter()
        .map(|op| crate::ActionListRow {
            title: format!("[{}] {}", op.kind.display_label(), op.label).into(),
            subtitle: format!(
                "{} · {}",
                op.summary,
                format_operation_date(op.created_unix as i64)
            )
            .into(),
        })
        .collect()
}

fn set_restore_rows(window: &MainWindow, operations: &[lyrics_core::OperationRecord]) {
    window.set_restore_center_rows(ModelRc::new(VecModel::from(restore_rows(operations))));
}

fn set_action_status(window: &MainWindow, message: String, is_error: bool) {
    window.set_lyrics_action_is_busy(false);
    window.set_lyrics_action_is_error(is_error);
    window.set_lyrics_action_sticky(false);
    window.set_lyrics_action_status(message.into());
}

/// Rescan restored files into the database so rows match disk again.
fn rescan_paths(paths: &[String]) {
    if paths.is_empty() {
        return;
    }
    let Ok(db) = open_database() else { return };
    let existing = db.get_tracks_map().unwrap_or_default();
    let path_bufs: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
    let result = lyrics_core::scan_audio_paths_incremental(path_bufs, Some(&existing), |_, _| {});
    let _ = db.upsert_scan(&result.changed_tracks, &result.metadata);
}

/// Export the selected playlist (manual id > 0 / smart id < 0) — or, for
/// "All tracks" (−1), the currently filtered view — as an .m3u with
/// `#EXTINF` lines, paths relative to the chosen file when they share a
/// folder tree (the core writer handles that, like the CLI export).
fn export_selected_playlist(window: &MainWindow, state: &Arc<Mutex<AppState>>) {
    let selected = window.get_selected_playlist();
    let (suggested_name, paths): (String, Vec<String>) = {
        let Ok(guard) = state.lock() else {
            set_action_status(window, "Library is still loading.".into(), true);
            return;
        };
        let db = match open_database() {
            Ok(db) => db,
            Err(error) => {
                set_action_status(window, format!("Could not open library: {error}"), true);
                return;
            }
        };
        if selected > 0 {
            let name = db
                .list_playlists()
                .unwrap_or_default()
                .into_iter()
                .find(|p| p.id == i64::from(selected))
                .map(|p| p.name)
                .unwrap_or_else(|| "playlist".to_string());
            let paths = db.playlist_tracks(i64::from(selected)).unwrap_or_default();
            (name, paths)
        } else if selected < 0 {
            let smart_id = i64::from(-selected);
            let name = db
                .list_smart_playlists()
                .unwrap_or_default()
                .into_iter()
                .find(|p| p.id == smart_id)
                .map(|p| p.name)
                .unwrap_or_else(|| "smart-playlist".to_string());
            let paths = crate::library_model::smart_playlist_paths(&db, &guard, smart_id)
                .into_iter()
                .collect();
            (name, paths)
        } else {
            // "All tracks": export the view the user is looking at, in
            // filtered order.
            let paths = guard
                .filtered_tracks
                .iter()
                .filter_map(|&i| guard.all_tracks.get(i))
                .map(|t| t.audio_path.clone())
                .collect();
            ("library".to_string(), paths)
        }
    };
    if paths.is_empty() {
        set_action_status(
            window,
            "Nothing to export — the selection is empty.".into(),
            false,
        );
        return;
    }
    let file_name = suggested_name.replace(['/', '\\'], "-");
    let Some(destination) = rfd::FileDialog::new()
        .add_filter("M3U playlist", &["m3u"])
        .set_file_name(format!("{file_name}.m3u"))
        .save_file()
    else {
        return;
    };
    let by_path: std::collections::HashMap<String, (String, String)> = state
        .lock()
        .ok()
        .map(|guard| {
            guard
                .all_tracks
                .iter()
                .map(|t| (t.audio_path.clone(), (t.artist.clone(), t.title.clone())))
                .collect()
        })
        .unwrap_or_default();
    let rows: Vec<(String, String, PathBuf)> = paths
        .iter()
        .map(|path| {
            let (artist, title) = by_path.get(path).cloned().unwrap_or_else(|| {
                (
                    String::new(),
                    Path::new(path)
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                )
            });
            (artist, title, PathBuf::from(path))
        })
        .collect();
    let text = lyrics_core::write_m3u(&rows, &destination);
    match std::fs::write(&destination, text) {
        Ok(()) => set_action_status(
            window,
            format!(
                "Exported {} track(s) to {}",
                rows.len(),
                destination.display()
            ),
            false,
        ),
        Err(error) => set_action_status(
            window,
            format!("Could not write {}: {error}", destination.display()),
            true,
        ),
    }
}

pub(crate) fn wire_library_tools(
    window: &MainWindow,
    state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<crate::ArtLoader>,
) {
    let operations_store: Arc<Mutex<Vec<lyrics_core::OperationRecord>>> =
        Arc::new(Mutex::new(Vec::new()));
    let playlist_store: Arc<Mutex<(String, Vec<lyrics_core::OnlinePlaylistMatch>)>> =
        Arc::new(Mutex::new((String::new(), Vec::new())));

    // ---- Restore Center -------------------------------------------------
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let store = Arc::clone(&operations_store);
        window.on_open_restore_center(move || {
            let Some(w) = weak.upgrade() else { return };
            let Some((tag_root, rename_root)) = undo_roots() else {
                return;
            };
            let tracks = state
                .lock()
                .ok()
                .map(|guard| guard.all_tracks.clone())
                .unwrap_or_default();
            let operations = lyrics_core::list_operations(&tag_root, &rename_root, &tracks);
            if let Ok(mut guard) = store.lock() {
                *guard = operations.clone();
            }
            set_restore_rows(&w, &operations);
            w.set_restore_center_open(true);
        });
    }
    {
        let weak = window.as_weak();
        window.on_restore_center_close(move || {
            if let Some(w) = weak.upgrade() {
                w.set_restore_center_open(false);
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let loader = Arc::clone(art_loader);
        let store = Arc::clone(&operations_store);
        window.on_restore_center_restore(move |idx| {
            let Some(w) = weak.upgrade() else { return };
            let record = store
                .lock()
                .ok()
                .and_then(|guard| guard.get(idx as usize).cloned());
            let Some(record) = record else { return };
            let Some((tag_root, rename_root)) = undo_roots() else {
                return;
            };
            // Keep a way back from the restore itself: snapshot tag
            // targets first, and re-save the rename manifest (the
            // restore consumes the original) so the move can be redone.
            let mut affected: Vec<String> = Vec::new();
            match record.kind {
                lyrics_core::OperationKind::TagSnapshot => {
                    if let Ok(snapshot) = lyrics_core::load_tag_snapshot(Path::new(&record.token)) {
                        affected = snapshot
                            .entries
                            .iter()
                            .map(|entry| entry.audio_path.clone())
                            .collect();
                        let _ = lyrics_core::create_tag_snapshot(
                            &tag_root,
                            "before-restore",
                            &affected,
                        );
                        lyrics_core::prune_tag_snapshots(&tag_root, 10);
                    }
                }
                lyrics_core::OperationKind::RenameUndo => {
                    if let Ok(entries) = lyrics_core::load_rename_undo(Path::new(&record.token)) {
                        affected = entries.iter().map(|entry| entry.old_path.clone()).collect();
                        let pairs: Vec<(String, String)> = entries
                            .iter()
                            .map(|entry| (entry.old_path.clone(), entry.new_path.clone()))
                            .collect();
                        let _ = lyrics_core::save_rename_undo(&rename_root, &pairs);
                    }
                }
                lyrics_core::OperationKind::LyricsVersion => {
                    let lrc_path = record
                        .token
                        .split_once('\n')
                        .map(|x| x.1)
                        .unwrap_or_default();
                    if let Ok(guard) = state.lock() {
                        if let Some(track) =
                            guard.all_tracks.iter().find(|t| t.lrc_path == lrc_path)
                        {
                            affected.push(track.audio_path.clone());
                        }
                    }
                }
            }
            match lyrics_core::restore_operation(&record) {
                Ok(summary) => {
                    rescan_paths(&affected);
                    if let Ok(mut guard) = store.lock() {
                        if (idx as usize) < guard.len() {
                            guard.remove(idx as usize);
                        }
                        set_restore_rows(&w, &guard.clone());
                    }
                    lyrics_core::clear_folder_art_cache();
                    load_library_into_ui(&w, &state, &loader);
                    set_action_status(&w, summary, false);
                }
                Err(error) => {
                    set_action_status(&w, format!("Restore failed: {error}"), true);
                }
            }
        });
    }

    // ---- Listening insights ---------------------------------------------
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        window.on_open_insights(move || {
            let Some(w) = weak.upgrade() else { return };
            let (tracks, metadata, favorites) = match state.lock() {
                Ok(guard) => (
                    guard.all_tracks.clone(),
                    guard.metadata.clone(),
                    guard.favorite_paths.clone(),
                ),
                Err(_) => return,
            };
            let events = open_database()
                .and_then(|db| db.play_events().map_err(|e| e.to_string()))
                .unwrap_or_default();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|age| age.as_secs() as i64)
                .unwrap_or(0);
            let insights =
                lyrics_core::compute_insights(&tracks, &metadata, &favorites, &events, now);
            let track_by_path: std::collections::HashMap<&str, &lyrics_core::Track> = tracks
                .iter()
                .map(|t| (t.audio_path.as_str(), t))
                .collect();
            let mut rows: Vec<crate::ActionListRow> = Vec::new();
            fn push_row(
                rows: &mut Vec<crate::ActionListRow>,
                title: String,
                subtitle: String,
            ) {
                rows.push(crate::ActionListRow {
                    title: title.into(),
                    subtitle: subtitle.into(),
                });
            }
            push_row(
                &mut rows,
                format!(
                    "{} plays · {} of {} tracks played",
                    insights.total_plays, insights.unique_tracks_played, insights.total_tracks
                ),
                format!(
                    "{} plays in the last 30 days · {} active days · {} day streak · ≈{:.0} min of audio",
                    insights.plays_last_30_days,
                    insights.active_days,
                    insights.current_streak_days,
                    insights.estimated_minutes
                ),
            );
            // Listening-activity heatmap: one row per week (last 26
            // weeks), each day a block scaled to the busiest day.
            {
                const BLOCKS: [char; 9] = ['·', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
                let daily = lyrics_core::daily_play_counts(&events, now, 26 * 7);
                let peak = lyrics_core::busiest_day(&daily).max(1);
                let day_label = |day_number: i64| -> String {
                    // civil-from-days (Howard Hinnant's algorithm)
                    let z = day_number + 719_468;
                    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
                    let doe = (z - era * 146_097) as u64;
                    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
                    let y = yoe as i64 + era * 400;
                    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
                    let mp = (5 * doy + 2) / 153;
                    let d = doy - (153 * mp + 2) / 5 + 1;
                    let m = if mp < 10 { mp + 3 } else { mp - 9 };
                    let year = if m <= 2 { y + 1 } else { y };
                    const MONTHS: [&str; 12] = [
                        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct",
                        "Nov", "Dec",
                    ];
                    format!("{} {} {}", MONTHS[(m - 1) as usize], d, year)
                };
                if daily.iter().any(|(_, count)| *count > 0) {
                    for week in daily.chunks(7) {
                        let spark: String = week
                            .iter()
                            .map(|(_, count)| {
                                let level = ((*count as f32 / peak as f32) * 8.0).round() as usize;
                                BLOCKS[level.min(8)]
                            })
                            .collect();
                        let plays: i32 = week.iter().map(|(_, c)| *c).sum();
                        push_row(
                            &mut rows,
                            format!(
                                "{}  {}",
                                day_label(week[0].0),
                                if week.len() > 1 {
                                    format!("– {}", day_label(week[week.len() - 1].0))
                                } else {
                                    String::new()
                                }
                            ),
                            format!("{spark}  ·  {plays} play(s)"),
                        );
                    }
                }
            }
            let section = |label: &str,
                           items: &[lyrics_core::InsightRank],
                           rows: &mut Vec<crate::ActionListRow>| {
                for item in items {
                    rows.push(crate::ActionListRow {
                        title: format!("{}: {}", label, item.label).into(),
                        subtitle: format!("{} play(s)", item.plays).into(),
                    });
                }
            };
            section("Top track", &insights.top_tracks, &mut rows);
            section("Top artist", &insights.top_artists, &mut rows);
            section("Top album", &insights.top_albums, &mut rows);
            section("Top genre", &insights.top_genres, &mut rows);
            section("Top decade", &insights.top_decades, &mut rows);
            for path in &insights.forgotten_favorites {
                let label = track_by_path
                    .get(path.as_str())
                    .map(|t| format!("{} — {}", t.artist, t.title))
                    .unwrap_or_else(|| path.clone());
                push_row(&mut rows, format!("Forgotten favorite: {label}"), "Favorited but never played".into());
            }
            for album in insights.unplayed_albums.iter().take(20) {
                push_row(&mut rows, format!("Unplayed album: {album}"), "No plays recorded".into());
            }
            if insights.never_played > 0 {
                push_row(
                    &mut rows,
                    format!("{} track(s) never played", insights.never_played),
                    "Across the whole library".into(),
                );
            }
            w.set_insights_rows(ModelRc::new(VecModel::from(rows)));
            w.set_insights_open(true);
        });
    }
    {
        let weak = window.as_weak();
        window.on_insights_close(move || {
            if let Some(w) = weak.upgrade() {
                w.set_insights_open(false);
            }
        });
    }

    // ---- Playlist .m3u export -------------------------------------------
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        window.on_export_playlist(move || {
            if let Some(w) = weak.upgrade() {
                export_selected_playlist(&w, &state);
            }
        });
    }

    // ---- Online playlist import ------------------------------------------
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let store = Arc::clone(&playlist_store);
        window.on_import_playlist_file(move || {
            let Some(w) = weak.upgrade() else { return };
            let Some(file) = rfd::FileDialog::new()
                .add_filter("Playlists", &["m3u", "m3u8", "csv", "json", "txt"])
                .pick_file()
            else {
                return;
            };
            let Ok(text) = std::fs::read_to_string(&file) else {
                set_action_status(&w, format!("Could not read {}", file.display()), true);
                return;
            };
            let name = file
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "Imported playlist".to_string());
            let extension = file
                .extension()
                .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            let is_m3u = text.trim_start().starts_with("#EXTM3U")
                || extension == "m3u"
                || extension == "m3u8";
            let tracks = state
                .lock()
                .ok()
                .map(|guard| guard.all_tracks.clone())
                .unwrap_or_default();
            let matches: Vec<lyrics_core::OnlinePlaylistMatch> = if is_m3u {
                let base = file
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from("."));
                let candidates = lyrics_core::parse_m3u(&text, &base);
                let mut rows: Vec<lyrics_core::OnlinePlaylistMatch> = Vec::new();
                let mut unresolved: Vec<lyrics_core::OnlinePlaylistEntry> = Vec::new();
                for candidate in &candidates {
                    let candidate_text = candidate.to_string_lossy().into_owned();
                    if let Some(track) = tracks.iter().find(|t| t.audio_path == candidate_text) {
                        rows.push(lyrics_core::OnlinePlaylistMatch {
                            entry: lyrics_core::OnlinePlaylistEntry {
                                title: track.title.clone(),
                                artist: track.artist.clone(),
                                album: track.album.clone(),
                                duration_secs: track.duration_seconds,
                                raw: candidate_text.clone(),
                            },
                            matched_path: Some(track.audio_path.clone()),
                            matched_title: track.title.clone(),
                            matched_artist: track.artist.clone(),
                            score: 1.0,
                            runner_up_score: 0.0,
                            ambiguous: false,
                        });
                    } else if let Some(parsed) = lyrics_core::parse_filename(&candidate_text) {
                        unresolved.push(lyrics_core::OnlinePlaylistEntry {
                            title: parsed.title,
                            artist: parsed.artist.unwrap_or_default(),
                            album: parsed.album.unwrap_or_default(),
                            duration_secs: None,
                            raw: candidate_text,
                        });
                    } else {
                        unresolved.push(lyrics_core::OnlinePlaylistEntry {
                            title: candidate_text.clone(),
                            artist: String::new(),
                            album: String::new(),
                            duration_secs: None,
                            raw: candidate_text,
                        });
                    }
                }
                rows.extend(lyrics_core::match_online_playlist(&unresolved, &tracks));
                rows
            } else {
                match lyrics_core::parse_online_playlist(&text) {
                    Ok(entries) => lyrics_core::match_online_playlist(&entries, &tracks),
                    Err(error) => {
                        set_action_status(&w, format!("Could not parse playlist: {error}"), true);
                        return;
                    }
                }
            };
            let matched = matches.iter().filter(|m| m.matched_path.is_some()).count();
            let rows: Vec<crate::ActionListRow> = matches
                .iter()
                .map(|m| {
                    let title = if m.entry.artist.trim().is_empty() {
                        m.entry.title.clone()
                    } else {
                        format!("{} — {}", m.entry.artist, m.entry.title)
                    };
                    let subtitle = match &m.matched_path {
                        Some(path) => format!(
                            "Matched {:.0}%{} → {}",
                            m.score * 100.0,
                            if m.matched_title.is_empty() {
                                String::new()
                            } else {
                                format!(" ({})", m.matched_title)
                            },
                            path
                        ),
                        None if m.ambiguous => format!(
                            "Ambiguous — several library tracks score ~{:.0}%",
                            m.score * 100.0
                        ),
                        None => {
                            format!("No confident library match (best {:.0}%)", m.score * 100.0)
                        }
                    };
                    crate::ActionListRow {
                        title: title.into(),
                        subtitle: subtitle.into(),
                    }
                })
                .collect();
            if let Ok(mut guard) = store.lock() {
                *guard = (name.clone(), matches);
            }
            w.set_playlist_import_title(
                format!("Import playlist: {name} ({matched} matched)").into(),
            );
            w.set_playlist_import_rows(ModelRc::new(VecModel::from(rows)));
            w.set_playlist_import_open(true);
        });
    }
    {
        let weak = window.as_weak();
        window.on_playlist_import_close(move || {
            if let Some(w) = weak.upgrade() {
                w.set_playlist_import_open(false);
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let loader = Arc::clone(art_loader);
        let store = Arc::clone(&playlist_store);
        window.on_playlist_import_confirm(move || {
            let Some(w) = weak.upgrade() else { return };
            let (name, matches) = store.lock().map(|guard| guard.clone()).unwrap_or_default();
            let playlist_name = if name.trim().is_empty() {
                "Imported playlist".to_string()
            } else {
                name
            };
            let matched_paths: Vec<String> = {
                let mut seen: HashSet<String> = HashSet::new();
                matches
                    .iter()
                    .filter_map(|m| m.matched_path.clone())
                    .filter(|path| seen.insert(path.clone()))
                    .collect()
            };
            match open_database().and_then(|db| {
                let id = db
                    .create_playlist(&playlist_name)
                    .map_err(|e| e.to_string())?;
                for path in &matched_paths {
                    let _ = db.playlist_add_track(id, path);
                }
                Ok(id)
            }) {
                Ok(id) => {
                    w.set_playlist_import_open(false);
                    load_library_into_ui(&w, &state, &loader);
                    set_action_status(
                        &w,
                        format!(
                            "Created playlist {id} ({playlist_name}) with {} matched track(s).",
                            matched_paths.len()
                        ),
                        false,
                    );
                }
                Err(error) => {
                    set_action_status(&w, format!("Could not create playlist: {error}"), true)
                }
            }
        });
    }

    // ---- Organize launcher ------------------------------------------------
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        window.on_open_organize(move || {
            let Some(w) = weak.upgrade() else { return };
            let tracks = state
                .lock()
                .ok()
                .map(|guard| guard.all_tracks.clone())
                .unwrap_or_default();
            if tracks.is_empty() {
                set_action_status(
                    &w,
                    "The library is empty — nothing to organize.".into(),
                    true,
                );
                return;
            }
            let root = crate::tag_editor::organize_root_for(&tracks);
            w.set_organize_root_label(
                format!(
                    "{} · {} track(s) will be planned under this root",
                    root.display(),
                    tracks.len()
                )
                .into(),
            );
            w.set_organize_open(true);
        });
    }
}
