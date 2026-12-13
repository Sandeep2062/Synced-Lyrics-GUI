//! Wiring for the Logs tab: library status lists (Missing/Suspicious), the
//! play/download history table, and rejected batch results, plus export.
//!
//! This used to be a dead screen — bound to a tab index nothing could reach,
//! fed only by snapshot fixtures. It now reads the same library database the
//! rest of the app uses and refreshes whenever it is shown or its
//! sub-tab/search changes.

use crate::library_model::open_database;
use crate::{LogEntry, MainWindow};
use lyrics_core::{BatchJobItemRecord, LibraryDb, LyricsStatus};
use slint::{ComponentHandle, ModelRc, VecModel};

const MAX_ENTRIES: usize = 500;

fn title_case(action: &str) -> String {
    let mut chars = action.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

fn is_rejected(item: &BatchJobItemRecord) -> bool {
    let status = item.status.to_ascii_lowercase();
    status.contains("reject")
        || status.contains("not_found")
        || status.contains("notfound")
        || status.contains("error")
        || status.contains("fail")
        || status.contains("limit")
        || item
            .error_message
            .as_deref()
            .is_some_and(|message| !message.trim().is_empty())
}

fn collect_log_entries(db: &LibraryDb, subtab: i32, query: &str) -> Vec<LogEntry> {
    let mut entries: Vec<LogEntry> = match subtab {
        1 => db
            .tracks()
            .unwrap_or_default()
            .into_iter()
            .filter(|track| track.status == LyricsStatus::Suspicious)
            .map(|track| LogEntry {
                status: "Suspicious".into(),
                track_info: format!("{} — {}", track.artist, track.title).into(),
                details: track
                    .suspicious_reason
                    .clone()
                    .unwrap_or_else(|| track.audio_path.clone())
                    .into(),
            })
            .collect(),
        2 => db
            .history_entries(1000)
            .unwrap_or_default()
            .into_iter()
            .map(|entry| {
                let mut details = entry.details.clone();
                if let Some(provider) = &entry.provider {
                    details = if details.is_empty() {
                        provider.clone()
                    } else {
                        format!("{provider} · {details}")
                    };
                }
                LogEntry {
                    status: title_case(&entry.action).into(),
                    track_info: if entry.artist.is_empty() && entry.title.is_empty() {
                        entry.audio_path.clone().into()
                    } else {
                        format!("{} — {}", entry.artist, entry.title).into()
                    },
                    details: details.into(),
                }
            })
            .collect(),
        3 => db
            .get_latest_batch_results(1000)
            .unwrap_or_default()
            .into_iter()
            .filter(is_rejected)
            .map(|item| {
                let details = item
                    .error_message
                    .clone()
                    .filter(|message| !message.trim().is_empty())
                    .or(item.selection_reason.clone())
                    .unwrap_or_else(|| item.status.clone());
                LogEntry {
                    status: title_case(&item.status).into(),
                    track_info: format!("{} — {}", item.artist, item.title).into(),
                    details: details.into(),
                }
            })
            .collect(),
        _ => db
            .tracks()
            .unwrap_or_default()
            .into_iter()
            .filter(|track| track.status == LyricsStatus::Missing)
            .map(|track| LogEntry {
                status: "Missing".into(),
                track_info: format!("{} — {}", track.artist, track.title).into(),
                details: track.audio_path.clone().into(),
            })
            .collect(),
    };

    let needle = lyrics_core::matching::normalize_title(query);
    if !needle.is_empty() {
        entries.retain(|entry| {
            let haystack = format!(
                "{} {} {}",
                entry.status.as_str(),
                entry.track_info.as_str(),
                entry.details.as_str()
            );
            lyrics_core::matching::normalize_title(&haystack).contains(&needle)
        });
    }
    entries.truncate(MAX_ENTRIES);
    entries
}

fn refresh_logs_view(window: &MainWindow) {
    let Ok(db) = open_database() else {
        return;
    };
    let tracks = db.tracks().unwrap_or_default();
    let count = |status: LyricsStatus| tracks.iter().filter(|t| t.status == status).count();
    window.set_logs_total_count(tracks.len() as i32);
    window.set_logs_missing_count(count(LyricsStatus::Missing) as i32);
    window.set_logs_suspicious_count(count(LyricsStatus::Suspicious) as i32);
    window.set_logs_synced_count(count(LyricsStatus::Synced) as i32);
    let entries = collect_log_entries(
        &db,
        window.get_logs_active_subtab(),
        window.get_logs_search_text().as_str(),
    );
    window.set_logs_entries(ModelRc::new(VecModel::from(entries)));
}

fn export_logs(window: &MainWindow) {
    let Ok(db) = open_database() else {
        return;
    };
    let entries = collect_log_entries(
        &db,
        window.get_logs_active_subtab(),
        window.get_logs_search_text().as_str(),
    );
    let mut text = String::from("Synced Lyrics GUI — log export\n");
    text.push_str(&format!(
        "Sub-tab: {} · Search: {:?} · Entries: {}\n\n",
        window.get_logs_active_subtab(),
        window.get_logs_search_text().as_str(),
        entries.len(),
    ));
    for entry in &entries {
        text.push_str(&format!(
            "[{}] {} — {}\n",
            entry.status.as_str(),
            entry.track_info.as_str(),
            entry.details.as_str()
        ));
    }
    if let Ok(dir) = lyrics_core::app_data_dir() {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        text.push_str("\n--- app.log (last 200 lines) ---\n");
        for line in crate::settings_wiring::tail_lines(&dir.join("app.log"), 200) {
            text.push_str(&line);
            text.push('\n');
        }
        let path = dir.join(format!("logs-export-{secs}.txt"));
        match std::fs::write(&path, &text) {
            Ok(()) => {
                crate::applog_info!("Log export written to {}", path.display());
                window.set_lyrics_action_is_busy(false);
                window.set_lyrics_action_is_error(false);
                window.set_lyrics_action_sticky(false);
                window.set_lyrics_action_status(
                    format!("Logs exported to {}", path.display()).into(),
                );
            }
            Err(error) => {
                crate::applog_error!("Could not export logs: {error}");
                window.set_lyrics_action_is_busy(false);
                window.set_lyrics_action_is_error(true);
                window.set_lyrics_action_sticky(false);
                window.set_lyrics_action_status("Could not export logs".into());
            }
        }
    }
}

pub(crate) fn wire_logs_view(window: &MainWindow) {
    {
        let weak = window.as_weak();
        window.on_logs_tab_shown(move || {
            if let Some(w) = weak.upgrade() {
                refresh_logs_view(&w);
            }
        });
    }
    {
        let weak = window.as_weak();
        window.on_logs_search_changed(move || {
            if let Some(w) = weak.upgrade() {
                refresh_logs_view(&w);
            }
        });
    }
    {
        let weak = window.as_weak();
        window.on_export_logs(move || {
            if let Some(w) = weak.upgrade() {
                export_logs(&w);
            }
        });
    }
    refresh_logs_view(window);
}
