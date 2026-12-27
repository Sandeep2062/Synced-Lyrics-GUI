use crate::art_loader::{
    album_cover_image, album_cover_image_now, art_stamp, cover_for, index_library_art,
    track_art_key, track_cover, track_cover_now, ArtLoader,
};
use crate::{
    format_duration_hms, format_eta_text, AlbumData, ArtistData, BrowseGroupData, MainWindow,
    MissingTracksStats, SmartPlaylistRow, TrackData,
};
use lyrics_core::{app_data_dir, LibraryDb, LyricsStatus, Track, TrackMetadata};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::sync::{Arc, Mutex};

// ---------------------------------------------------------------------------
// Shared application state
// ---------------------------------------------------------------------------

/// What a batch download is allowed to touch. The Download button in the header
/// works on the whole library; the buttons on an album card and an artist page
/// only make sense if the batch is limited to that album or artist.
///
/// The concrete set of audio paths covered by the scope is captured when the
/// dialog opens, because the batch worker rescans the library before it filters
/// and that rescan can rewrite album/artist tags (especially for files without
/// embedded tags). Matching on the path set first means the run still downloads
/// exactly the songs the user asked for instead of silently matching nothing.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum BatchScope {
    #[default]
    Library,
    Album {
        name: String,
        paths: std::collections::HashSet<String>,
    },
    Artist {
        name: String,
        paths: std::collections::HashSet<String>,
    },
}

impl BatchScope {
    /// Build a scope for an album, capturing the audio paths of the tracks that
    /// belong to it so the run survives a later rescan.
    pub(crate) fn for_album(name: impl Into<String>, tracks: &[Track]) -> Self {
        let name = name.into();
        let paths = tracks
            .iter()
            .filter(|t| t.album.eq_ignore_ascii_case(&name))
            .map(|t| t.audio_path.clone())
            .collect();
        Self::Album { name, paths }
    }

    /// Build a scope for an artist, capturing the audio paths of the tracks that
    /// belong to it so the run survives a later rescan.
    pub(crate) fn for_artist(name: impl Into<String>, tracks: &[Track]) -> Self {
        let name = name.into();
        let paths = tracks
            .iter()
            .filter(|t| t.artist.eq_ignore_ascii_case(&name))
            .map(|t| t.audio_path.clone())
            .collect();
        Self::Artist { name, paths }
    }

    pub(crate) fn matches(&self, track: &Track) -> bool {
        match self {
            BatchScope::Library => true,
            BatchScope::Album { name, paths } => {
                if paths.contains(&track.audio_path) {
                    return true;
                }
                // Fallback for tracks that appeared (or whose tags changed) after
                // the dialog opened: tolerate case/whitespace drift in the name.
                track.album.trim().eq_ignore_ascii_case(name.trim())
            }
            BatchScope::Artist { name, paths } => {
                if paths.contains(&track.audio_path) {
                    return true;
                }
                track.artist.trim().eq_ignore_ascii_case(name.trim())
            }
        }
    }

    /// Suffix for the batch dialog title, e.g. ` — anxious`.
    #[allow(dead_code)]
    pub(crate) fn label(&self) -> Option<(&'static str, &str)> {
        match self {
            BatchScope::Library => None,
            BatchScope::Album { name, .. } => Some(("Album", name.as_str())),
            BatchScope::Artist { name, .. } => Some(("Artist", name.as_str())),
        }
    }
}

pub(crate) struct AppState {
    pub(crate) all_tracks: Vec<Track>,
    /// Album / artist the next batch is limited to, set by the card buttons and
    /// cleared as soon as a batch starts.
    pub(crate) batch_scope: BatchScope,
    pub(crate) filtered_tracks: Vec<usize>, // indices into all_tracks
    pub(crate) current_filtered_row: Option<usize>,
    pub(crate) was_playing: bool,
    /// 0 = library order, 1 = title, 2 = artist, 3 = album, 4 = duration,
    /// 5 = lyrics status.
    pub(crate) sort_mode: i32,
    pub(crate) sort_ascending: bool,
    /// Track indices of the open album / artist, in the order the detail lists
    /// show them, so a click on row N can find its track.
    pub(crate) album_detail_tracks: Vec<usize>,
    pub(crate) artist_detail_tracks: Vec<usize>,
    /// Audio paths the user has hearted. Mirrors the `favorites` table and is
    /// reloaded from it on every library load.
    pub(crate) favorite_paths: HashSet<String>,
    /// Recently played audio paths, most recent first, each at most once.
    /// Mirrors the `play` rows of the history table.
    pub(crate) recent_paths: Vec<String>,
    /// Queue row whose audio is already preloaded in the engine for gapless
    /// playback. Resolved once (shuffle included) when preloading starts, so
    /// the auto-advance lands on exactly the track that was prepared.
    pub(crate) prepared_next_row: Option<usize>,
    /// Audio path handed over on the command line, waiting for the playback
    /// timer to start it after the launch import scan finishes. The timer
    /// owns the (non-Send) audio engine, so the request travels through
    /// shared state instead of an event-loop closure.
    pub(crate) pending_play_path: Option<String>,
    /// Audio path handed over with `--edit-tags`, waiting for the tag
    /// editor's poll timer to open it once the launch import has run.
    pub(crate) pending_tag_path: Option<String>,
    /// Sleep-timer wall-clock deadline while a timed sleep is armed.
    /// `None` when off (or when `sleep_end_of_track` is armed instead).
    pub(crate) sleep_deadline: Option<std::time::Instant>,
    /// Sleep timer armed to stop at the end of the current track.
    pub(crate) sleep_end_of_track: bool,
    /// Rich per-track metadata (genre/year/bitrate/size/word-timings/loudness),
    /// mirrors the `track_metadata` table, reloaded on every library load.
    pub(crate) metadata: HashMap<String, TrackMetadata>,
    /// Play counts per audio path from the history table.
    pub(crate) play_counts: HashMap<String, i64>,
    /// Star ratings (1..=5) per audio path; unrated tracks are absent.
    /// Mirrors the `ratings` table, reloaded on every library load.
    pub(crate) ratings: HashMap<String, i32>,
    /// Active playlist filter (playlist id) from the Tracks playlist menu.
    pub(crate) playlist_filter: Option<i64>,
    /// Audio paths in the active playlist filter.
    pub(crate) playlist_paths: HashSet<String>,
    /// Manual play queue (paths in order), mirrored from `queue_items`.
    /// Consumed before the filtered-list advance by next-track logic.
    pub(crate) manual_queue: Vec<String>,
    /// Tracks the user multi-selected with Ctrl/Cmd/Shift+click, for batch
    /// tag editing. Holds audio paths; a plain click resets it to one track.
    pub(crate) selected_paths: HashSet<String>,
    /// Path of the last plain/Ctrl-clicked track: the fixed end of a
    /// Shift+click range selection.
    pub(crate) selection_anchor_path: Option<String>,
    /// Track indices of the open Browse (genre/year/decade) group, in the
    /// order the detail list shows them.
    pub(crate) browse_detail_tracks: Vec<usize>,
    /// Active browse mode: 0 genres, 1 years, 2 decades.
    pub(crate) browse_mode: i32,
    /// Groups for the active browse mode, rebuilt on every library load.
    pub(crate) browse_groups: Vec<BrowseGroup>,
    /// Ghost tracks pruned by the most recent scan (shown in the Tracks
    /// library-health strip).
    pub(crate) last_pruned_count: usize,
    /// Queue loudness normalization: apply stored per-track loudness gain
    /// to −14 LUFS for queued playback (mirrors the queue drawer toggle).
    pub(crate) queue_normalize: bool,
    /// Auto-continue radio: at the end of the list/queue, keep playing
    /// similar tracks instead of stopping (mirrors the persisted
    /// `radio_mode` setting and the player-bar pill).
    pub(crate) radio_mode: bool,
    /// Tag & Audio Health issues waiting for safe-fix preview confirmation
    /// (the generic preview dialog's "tag-health" kind consumes this).
    pub(crate) pending_tag_health: Vec<lyrics_core::TagHealthIssue>,
    /// Cancel and pause flags for the whole-library missing-tracks scan while
    /// it runs.
    pub(crate) missing_tracks_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    pub(crate) missing_tracks_paused: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Ranked MusicBrainz release candidates for the album in the
    /// missing-tracks dialog, which one is shown, and the album name so
    /// "Next edition" can recompute the list against another release.
    pub(crate) missing_tracks_editions: Vec<lyrics_core::MusicBrainzReleaseSummary>,
    pub(crate) missing_tracks_edition_index: usize,
    pub(crate) missing_tracks_album: Option<String>,
    /// Missing tracks from the latest scan or single-album lookup, kept so
    /// the dialog can export them as CSV / TXT / HTML / JSON.
    pub(crate) missing_tracks_entries: Vec<MissingTrackEntry>,
}

/// One missing track captured for export (CSV / TXT / HTML / JSON).
#[derive(Debug, Clone)]
pub(crate) struct MissingTrackEntry {
    pub(crate) album: String,
    pub(crate) album_artist: String,
    pub(crate) title: String,
    pub(crate) display_title: String,
    pub(crate) detail: String,
    pub(crate) catalog: String,
    pub(crate) search_query: String,
}

/// One Genre/Year/Decade browse group: display name, counts, and the
/// library indices of its tracks (artist/title order for the detail list).
#[derive(Debug, Clone)]
pub(crate) struct BrowseGroup {
    pub(crate) name: String,
    pub(crate) sublabel: String,
    pub(crate) track_indices: Vec<usize>,
    pub(crate) synced_count: usize,
}

impl AppState {
    pub(crate) fn new() -> Self {
        Self {
            all_tracks: Vec::new(),
            batch_scope: BatchScope::Library,
            filtered_tracks: Vec::new(),
            current_filtered_row: None,
            was_playing: false,
            sort_mode: 0,
            sort_ascending: true,
            album_detail_tracks: Vec::new(),
            artist_detail_tracks: Vec::new(),
            favorite_paths: HashSet::new(),
            recent_paths: Vec::new(),
            prepared_next_row: None,
            pending_play_path: None,
            pending_tag_path: None,
            sleep_deadline: None,
            sleep_end_of_track: false,
            metadata: HashMap::new(),
            play_counts: HashMap::new(),
            ratings: HashMap::new(),
            playlist_filter: None,
            playlist_paths: HashSet::new(),
            manual_queue: Vec::new(),
            selected_paths: HashSet::new(),
            selection_anchor_path: None,
            browse_detail_tracks: Vec::new(),
            browse_mode: 0,
            browse_groups: Vec::new(),
            last_pruned_count: 0,
            queue_normalize: false,
            radio_mode: false,
            pending_tag_health: Vec::new(),
            missing_tracks_cancel: None,
            missing_tracks_paused: None,
            missing_tracks_editions: Vec::new(),
            missing_tracks_edition_index: 0,
            missing_tracks_album: None,
            missing_tracks_entries: Vec::new(),
        }
    }

    pub(crate) fn rebuild_filter(
        &mut self,
        search: &str,
        status_filter: i32,
        sort_mode: i32,
        sort_ascending: bool,
    ) {
        let query = lyrics_core::matching::normalize_title(search);
        let query_tokens: Vec<String> = query.split_whitespace().map(str::to_string).collect();
        // Duplicates filter (7): same normalized artist+title appearing more
        // than once — usually the same song copied into two folders or two
        // releases. Computed only when that filter is active.
        let duplicate_paths: HashSet<String> = if status_filter == 7 {
            let mut counts: HashMap<String, usize> = HashMap::new();
            for track in &self.all_tracks {
                let key = format!(
                    "{}|{}",
                    lyrics_core::matching::normalize_title(&track.artist),
                    lyrics_core::matching::normalize_title(&track.title)
                );
                *counts.entry(key).or_insert(0) += 1;
            }
            self.all_tracks
                .iter()
                .filter(|track| {
                    let key = format!(
                        "{}|{}",
                        lyrics_core::matching::normalize_title(&track.artist),
                        lyrics_core::matching::normalize_title(&track.title)
                    );
                    counts.get(&key).copied().unwrap_or(0) > 1
                })
                .map(|track| track.audio_path.clone())
                .collect()
        } else {
            HashSet::new()
        };
        let mut filtered: Vec<usize> = self
            .all_tracks
            .iter()
            .enumerate()
            .filter(|(_, track)| {
                if !query_tokens.is_empty() {
                    let haystack = lyrics_core::matching::normalize_title(&format!(
                        "{} {} {}",
                        track.title, track.artist, track.album
                    ));
                    if !track_matches_search(&query, &query_tokens, &haystack) {
                        return false;
                    }
                }
                if self.playlist_filter.is_some()
                    && !self.playlist_paths.contains(&track.audio_path)
                {
                    return false;
                }
                match status_filter {
                    1 => track.status == LyricsStatus::Missing,
                    2 => track.status == LyricsStatus::Plain,
                    3 => track.status == LyricsStatus::Synced,
                    4 => track.status == LyricsStatus::Suspicious,
                    // 5 = Favorites, 6 = Recently Played, 7 = Duplicates,
                    // 8 = Word-Synced, 9 = Lossless
                    // (see the filter chips in tracks_view.slint).
                    5 => self.favorite_paths.contains(&track.audio_path),
                    6 => self.recent_paths.contains(&track.audio_path),
                    7 => duplicate_paths.contains(&track.audio_path),
                    8 => self
                        .metadata
                        .get(&track.audio_path)
                        .is_some_and(|m| m.has_word_timings),
                    9 => {
                        let lossless_ext = track.audio_path.rsplit('.').next().is_some_and(|ext| {
                            matches!(
                                ext.to_ascii_lowercase().as_str(),
                                "flac" | "wav" | "wave" | "ape" | "wv" | "aiff" | "aif"
                            )
                        });
                        lossless_ext
                            || self
                                .metadata
                                .get(&track.audio_path)
                                .and_then(|m| m.bitrate_kbps)
                                .is_some_and(|kbps| kbps >= 800)
                    }
                    // 10 = ★ Rated (any star rating).
                    10 => self.ratings.get(&track.audio_path).copied().unwrap_or(0) > 0,
                    _ => true,
                }
            })
            .map(|(i, _)| i)
            .collect();

        if status_filter == 6 && sort_mode == 0 {
            // Recently Played reads most-recent-first; an explicit sort mode
            // still wins when the user picks one.
            let rank: HashMap<&str, usize> = self
                .recent_paths
                .iter()
                .enumerate()
                .map(|(pos, path)| (path.as_str(), pos))
                .collect();
            filtered.sort_by_key(|&i| {
                rank.get(self.all_tracks[i].audio_path.as_str())
                    .copied()
                    .unwrap_or(usize::MAX)
            });
            self.filtered_tracks = filtered;
            return;
        }

        match sort_mode {
            1..=3 | 7 => {
                let mut keyed: Vec<(usize, String)> = filtered
                    .iter()
                    .map(|&i| {
                        let track = &self.all_tracks[i];
                        let key = match sort_mode {
                            2 => track.artist.to_lowercase(),
                            3 => track.album.to_lowercase(),
                            7 => self
                                .metadata
                                .get(&track.audio_path)
                                .and_then(|m| m.genre.clone())
                                .unwrap_or_default()
                                .to_lowercase(),
                            _ => track.title.to_lowercase(),
                        };
                        (i, key)
                    })
                    .collect();
                keyed.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
                filtered = keyed.into_iter().map(|(i, _)| i).collect();
            }
            4 => filtered.sort_by(|&a, &b| {
                let da = self.all_tracks[a].duration_seconds.unwrap_or(0.0);
                let db = self.all_tracks[b].duration_seconds.unwrap_or(0.0);
                da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
            }),
            5 => filtered.sort_by_key(|&i| match self.all_tracks[i].status {
                LyricsStatus::Missing => 0,
                LyricsStatus::Plain => 1,
                LyricsStatus::Synced => 2,
                LyricsStatus::Suspicious => 3,
            }),
            // 6 = Year, 8 = Bitrate, 9 = File size, 10 = Play count.
            6 => filtered.sort_by_key(|&i| {
                self.metadata
                    .get(&self.all_tracks[i].audio_path)
                    .and_then(|m| m.year)
                    .unwrap_or(0)
            }),
            8 => filtered.sort_by_key(|&i| {
                self.metadata
                    .get(&self.all_tracks[i].audio_path)
                    .and_then(|m| m.bitrate_kbps)
                    .unwrap_or(0)
            }),
            9 => filtered.sort_by_key(|&i| {
                self.metadata
                    .get(&self.all_tracks[i].audio_path)
                    .and_then(|m| m.file_size_bytes)
                    .unwrap_or(0)
            }),
            10 => filtered.sort_by_key(|&i| {
                self.play_counts
                    .get(&self.all_tracks[i].audio_path)
                    .copied()
                    .unwrap_or(0)
            }),
            // 11 = Loudness (quietest first ascending; unmeasured = 0.0
            // sorts first ascending, which reads as "unknown" group).
            11 => filtered.sort_by(|&a, &b| {
                let la = self
                    .metadata
                    .get(&self.all_tracks[a].audio_path)
                    .and_then(|m| m.loudness_lufs)
                    .unwrap_or(0.0);
                let lb = self
                    .metadata
                    .get(&self.all_tracks[b].audio_path)
                    .and_then(|m| m.loudness_lufs)
                    .unwrap_or(0.0);
                la.partial_cmp(&lb).unwrap_or(std::cmp::Ordering::Equal)
            }),
            _ => {}
        }
        if sort_mode != 0 && !sort_ascending {
            filtered.reverse();
        }
        self.filtered_tracks = filtered;
    }
}

/// True when every query token matches some token of the (already
/// normalized) haystack: exact substring first, then — for tokens of 3+
/// chars — an in-order subsequence match, then a close spelling via
/// normalized Levenshtein similarity ≥ 0.8 for tokens of 4+ chars. The
/// substring path keeps plain searches behaving exactly as before; the
/// fuzzy paths only *add* matches (a typo'd name, "Beyonce" for Beyoncé).
pub(crate) fn track_matches_search(query: &str, query_tokens: &[String], haystack: &str) -> bool {
    if haystack.contains(query) {
        return true;
    }
    let hay_tokens: Vec<&str> = haystack.split_whitespace().collect();
    query_tokens.iter().all(|token| {
        hay_tokens.iter().any(|hay| {
            hay.contains(token.as_str())
                || (token.chars().count() >= 3 && is_subsequence(token, hay))
                || (token.chars().count() >= 4
                    && lyrics_core::matching::normalized_levenshtein(token, hay) >= 0.8)
        })
    })
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut chars = haystack.chars();
    needle.chars().all(|want| chars.by_ref().any(|c| c == want))
}

/// Path equality that also matches through symlinks/relative forms, for
/// paths that arrive from the OS (command line) rather than the scanner.
pub(crate) fn same_audio_path(stored: &str, wanted: &str) -> bool {
    if stored == wanted {
        return true;
    }
    match (std::fs::canonicalize(stored), std::fs::canonicalize(wanted)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// Move `path` to the front of the in-memory recents list (once per path).
pub(crate) fn note_track_played(state: &mut AppState, path: &str) {
    state.recent_paths.retain(|p| p != path);
    state.recent_paths.insert(0, path.to_string());
    state.recent_paths.truncate(500);
}

// ---------------------------------------------------------------------------
// UI Library caching
// ---------------------------------------------------------------------------

#[derive(Default)]
pub(crate) struct UiLibrary {
    pub(crate) tracks: Vec<TrackData>,
    pub(crate) path_to_index: HashMap<String, usize>,
    pub(crate) album_to_indices: HashMap<String, Vec<usize>>,
}

impl UiLibrary {
    pub(crate) fn set_tracks(&mut self, tracks: Vec<TrackData>) {
        let mut path_to_index = HashMap::with_capacity(tracks.len());
        let mut album_to_indices: HashMap<String, Vec<usize>> = HashMap::new();
        for (idx, t) in tracks.iter().enumerate() {
            path_to_index.insert(t.path.to_string(), idx);
            album_to_indices
                .entry(t.album.to_string())
                .or_default()
                .push(idx);
        }
        self.tracks = tracks;
        self.path_to_index = path_to_index;
        self.album_to_indices = album_to_indices;
    }

    pub(crate) fn patch_covers(&mut self, paths: &[String], albums: &[String]) {
        for path in paths {
            if let Some(&idx) = self.path_to_index.get(path) {
                if let Some(Some(img)) = crate::art_loader::cached_cover_image(path) {
                    if let Some(track) = self.tracks.get_mut(idx) {
                        track.cover = img;
                        track.has_cover = true;
                    }
                }
            }
        }
        for album in albums {
            if let Some(indices) = self.album_to_indices.get(album) {
                if let Some(Some(img)) = crate::art_loader::cached_cover_image(
                    &crate::art_loader::album_image_key(album),
                ) {
                    for &idx in indices {
                        if let Some(track) = self.tracks.get_mut(idx) {
                            if !track.has_cover {
                                track.cover = img.clone();
                                track.has_cover = true;
                            }
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn patch_favorite(&mut self, path: &str, favorite: bool) {
        if let Some(&idx) = self.path_to_index.get(path) {
            if let Some(track) = self.tracks.get_mut(idx) {
                track.is_favorite = favorite;
            }
        }
    }

    pub(crate) fn patch_rating(&mut self, path: &str, rating: i32) {
        if let Some(&idx) = self.path_to_index.get(path) {
            if let Some(track) = self.tracks.get_mut(idx) {
                track.rating = rating;
            }
        }
    }

    /// Stamp every cached row with whether its path is in the current
    /// multi-selection (batch tag editing).
    pub(crate) fn patch_selection(&mut self, selected: &HashSet<String>) {
        for track in &mut self.tracks {
            track.is_selected = selected.contains(track.path.as_str());
        }
    }

    pub(crate) fn get_filtered(&self, indices: &[usize]) -> Vec<TrackData> {
        indices
            .iter()
            .filter_map(|&i| self.tracks.get(i).cloned())
            .collect()
    }
}

thread_local! {
    pub(crate) static UI_LIBRARY: std::cell::RefCell<UiLibrary> =
        std::cell::RefCell::new(UiLibrary::default());
}

/// Drop one track's cached row cover. `load_library_into_ui` reuses covers
/// by path, so after the embedded artwork changes on disk the stale tile
/// would otherwise survive the reload that is supposed to replace it.
pub(crate) fn invalidate_track_cover(path: &str) {
    UI_LIBRARY.with(|lib| {
        let index = lib.borrow().path_to_index.get(path).copied();
        if let Some(index) = index {
            if let Some(track) = lib.borrow_mut().tracks.get_mut(index) {
                track.cover = slint::Image::default();
                track.has_cover = false;
            }
        }
    });
}

/// Re-stamp the cached rows' selection flags from the AppState set.
pub(crate) fn patch_ui_library_selection(selected: &HashSet<String>) {
    UI_LIBRARY.with(|lib| {
        lib.borrow_mut().patch_selection(selected);
    });
}

pub(crate) fn patch_ui_library_covers(paths: &[String], albums: &[String]) {
    UI_LIBRARY.with(|lib| {
        lib.borrow_mut().patch_covers(paths, albums);
    });
}

// ---------------------------------------------------------------------------
// Data conversion helpers
// ---------------------------------------------------------------------------

// Used by tests; production paths go through `track_to_ui_with_metadata`.
#[allow(dead_code)]
pub(crate) fn track_to_ui(track: &Track, cover_opt: Option<slint::Image>) -> TrackData {
    track_to_ui_with_metadata(track, None, cover_opt)
}

pub(crate) fn track_to_ui_with_metadata(
    track: &Track,
    metadata: Option<&TrackMetadata>,
    cover_opt: Option<slint::Image>,
) -> TrackData {
    let duration_str = track
        .duration_seconds
        .map(|d| format!("{}:{:02}", d as u64 / 60, d as u64 % 60))
        .unwrap_or_else(|| "--:--".to_string());
    let has_cover = cover_opt.is_some();
    TrackData {
        path: track.audio_path.clone().into(),
        artist: track.artist.clone().into(),
        title: track.title.clone().into(),
        album: track.album.clone().into(),
        duration: duration_str.into(),
        status: SharedString::from(match track.status {
            LyricsStatus::Synced => "synced",
            LyricsStatus::Plain => "plain",
            LyricsStatus::Missing => "missing",
            LyricsStatus::Suspicious => "suspicious",
        }),
        has_lyrics: matches!(track.status, LyricsStatus::Synced | LyricsStatus::Plain),
        cover: cover_opt.unwrap_or_default(),
        has_cover,
        // Patched from the favorites set by the library loader.
        is_favorite: false,
        genre: metadata
            .and_then(|m| m.genre.clone())
            .map(SharedString::from)
            .unwrap_or_default(),
        year: metadata.and_then(|m| m.year).unwrap_or(0),
        bitrate_kbps: metadata.and_then(|m| m.bitrate_kbps).unwrap_or(0) as i32,
        has_word_timings: metadata.is_some_and(|m| m.has_word_timings),
        // Patched from the multi-selection set by the loader/publisher.
        is_selected: false,
        loudness_lufs: metadata.and_then(|m| m.loudness_lufs).unwrap_or(0.0) as f32,
        has_loudness: metadata.is_some_and(|m| m.loudness_lufs.is_some()),
        // Stamped from the play-counts map by the loaders.
        play_count: 0,
        // Stamped from the ratings map by the loaders.
        rating: 0,
    }
}

/// Cards per row in the album grid. Fixed so the view can compute which album
/// belongs in which cell without knowing the window width.
pub(crate) const ALBUM_GRID_COLUMNS: usize = 5;

/// Row indices for the album grid: one per row of `ALBUM_GRID_COLUMNS` cards.
pub(crate) fn album_rows(album_count: usize) -> Vec<i32> {
    let rows = album_count.div_ceil(ALBUM_GRID_COLUMNS);
    (0..rows as i32).collect()
}

pub(crate) fn build_album_data(tracks: &[Track], art_loader: &ArtLoader) -> Vec<AlbumData> {
    let mut albums = BTreeMap::<String, (String, usize, usize, Track)>::new();
    for track in tracks {
        let entry = albums
            .entry(track.album.clone())
            .or_insert_with(|| (track.artist.clone(), 0, 0, track.clone()));
        entry.1 += 1;
        if track.status == LyricsStatus::Synced {
            entry.2 += 1;
        }
    }
    albums
        .into_iter()
        .enumerate()
        .map(|(idx, (name, (artist, count, synced, first_track)))| {
            let cover_opt = if let Some(known) =
                crate::art_loader::cached_cover_image(&crate::art_loader::album_image_key(&name))
            {
                known
            } else if idx < 30 {
                album_cover_image_now(&name, art_loader).or_else(|| {
                    cover_for(
                        &track_art_key(&first_track.audio_path),
                        &first_track.audio_path,
                        art_stamp(&first_track),
                        art_loader,
                        true,
                    )
                })
            } else {
                album_cover_image(&name, art_loader)
            };
            let has_cover = cover_opt.is_some();
            AlbumData {
                path: first_track.audio_path.clone().into(),
                name: name.into(),
                artist: artist.into(),
                track_count: count as i32,
                synced_count: synced as i32,
                cover: cover_opt.unwrap_or_default(),
                has_cover,
            }
        })
        .collect()
}

/// Publish the album grid model, honoring the "No cover only" filter: the
/// filtered list is what the UI shows, so card indices stay aligned with
/// `open-album` lookups.
pub(crate) fn publish_album_data(window: &MainWindow, mut albums: Vec<AlbumData>) {
    if window.get_albums_show_missing_covers() {
        albums.retain(|album| !album.has_cover);
    }
    window.set_album_rows(ModelRc::new(VecModel::from(album_rows(albums.len()))));
    window.set_albums(ModelRc::new(VecModel::from(albums)));
}

/// Preview lines for the duplicates cleanup: one block per group naming
/// the keeper (highest bitrate) and every extra's planned destination.
pub(crate) fn duplicates_preview_lines(
    groups: &[lyrics_core::DuplicateGroup],
    resolutions: &[lyrics_core::DuplicateResolution],
    metadata: &HashMap<String, TrackMetadata>,
) -> Vec<String> {
    let mut lines = Vec::new();
    for (group, resolution) in groups.iter().zip(resolutions.iter()) {
        let keeper_kbps = metadata
            .get(&group.keeper)
            .and_then(|m| m.bitrate_kbps)
            .unwrap_or(0);
        let keeper_file = std::path::Path::new(&group.keeper)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| group.keeper.clone());
        lines.push(format!(
            "{} — {}: keep {} ({} kbps) · move {} duplicate(s)",
            group.artist,
            group.title,
            keeper_file,
            keeper_kbps,
            resolution.moved.len()
        ));
        for (from, to) in &resolution.moved {
            lines.push(format!("    {from} → {to}"));
        }
    }
    lines
}

pub(crate) fn build_artist_data(tracks: &[Track]) -> Vec<ArtistData> {
    let mut artists = BTreeMap::<String, (std::collections::BTreeSet<String>, usize, usize)>::new();
    for track in tracks {
        let entry = artists
            .entry(track.artist.clone())
            .or_insert_with(|| (std::collections::BTreeSet::new(), 0, 0));
        entry.0.insert(track.album.clone());
        entry.1 += 1;
        if track.status == LyricsStatus::Synced {
            entry.2 += 1;
        }
    }
    artists
        .into_iter()
        .map(|(name, (album_set, count, synced))| ArtistData {
            name: name.into(),
            track_count: count as i32,
            album_count: album_set.len() as i32,
            synced_count: synced as i32,
        })
        .collect()
}

/// Group-key label for one track in a browse mode: its genre (trimmed,
/// original case), its year, or its decade ("1990s"). `None` when the
/// metadata needed for the mode is absent.
pub(crate) fn browse_group_key(
    track: &Track,
    metadata: &HashMap<String, TrackMetadata>,
    mode: i32,
) -> Option<String> {
    let meta = metadata.get(&track.audio_path)?;
    match mode {
        1 => meta.year.filter(|y| *y > 0).map(|y| y.to_string()),
        2 => meta
            .year
            .filter(|y| *y > 0)
            .map(|y| format!("{}s", (y / 10) * 10)),
        _ => meta
            .genre
            .as_deref()
            .map(str::trim)
            .filter(|g| !g.is_empty())
            .map(str::to_string),
    }
}

/// Build the Genre/Year/Decade groups for `mode` from stored metadata.
/// Genres sort A–Z; years/decades sort newest first. Detail tracks are
/// ordered by artist, then album, then title.
pub(crate) fn build_browse_groups(
    tracks: &[Track],
    metadata: &HashMap<String, TrackMetadata>,
    mode: i32,
) -> Vec<BrowseGroup> {
    let mut by_key: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, track) in tracks.iter().enumerate() {
        if let Some(key) = browse_group_key(track, metadata, mode) {
            by_key.entry(key).or_default().push(idx);
        }
    }
    let mut groups: Vec<BrowseGroup> = by_key
        .into_iter()
        .map(|(name, mut indices)| {
            indices.sort_by(|&a, &b| {
                let (ta, tb) = (&tracks[a], &tracks[b]);
                ta.artist
                    .to_lowercase()
                    .cmp(&tb.artist.to_lowercase())
                    .then_with(|| ta.artist.cmp(&tb.artist))
                    .then_with(|| ta.album.cmp(&tb.album))
                    .then_with(|| ta.title.cmp(&tb.title))
            });
            let synced_count = indices
                .iter()
                .filter(|&&i| tracks[i].status == LyricsStatus::Synced)
                .count();
            let mut artists: HashSet<String> = HashSet::new();
            let mut albums: HashSet<String> = HashSet::new();
            for &i in &indices {
                artists.insert(tracks[i].artist.clone());
                albums.insert(tracks[i].album.clone());
            }
            let sublabel = match mode {
                0 => format!(
                    "{} artist{}",
                    artists.len(),
                    if artists.len() == 1 { "" } else { "s" }
                ),
                _ => format!(
                    "{} album{}",
                    albums.len(),
                    if albums.len() == 1 { "" } else { "s" }
                ),
            };
            BrowseGroup {
                name,
                sublabel,
                track_indices: indices,
                synced_count,
            }
        })
        .collect();
    match mode {
        0 => groups.sort_by_key(|a| a.name.to_lowercase()),
        _ => groups.sort_by(|a, b| b.name.cmp(&a.name)),
    }
    groups
}

/// Publish browse groups + reset the detail selection (on load/mode change).
pub(crate) fn publish_browse_groups(window: &MainWindow, state: &Arc<Mutex<AppState>>) {
    let (mode, groups) = match state.lock() {
        Ok(mut s) => {
            s.browse_groups = build_browse_groups(&s.all_tracks, &s.metadata, s.browse_mode);
            s.browse_detail_tracks.clear();
            (s.browse_mode, s.browse_groups.clone())
        }
        Err(_) => (0, Vec::new()),
    };
    let _ = mode;
    window.set_selected_browse_group_index(-1);
    window.set_browse_tracks(ModelRc::new(VecModel::from(Vec::<TrackData>::new())));
    window.set_browse_groups(ModelRc::new(VecModel::from(
        groups
            .iter()
            .map(|g| BrowseGroupData {
                name: g.name.clone().into(),
                sublabel: g.sublabel.clone().into(),
                track_count: g.track_indices.len() as i32,
                synced_count: g.synced_count as i32,
            })
            .collect::<Vec<_>>(),
    )));
}

/// Combined manual + smart playlist rows for the Tracks playlist menu.
/// Smart ids are negated so one `selected-playlist` value can address both
/// tables (manual > 0, smart < 0); counts for smart lists are evaluated
/// live against the current metadata.
pub(crate) fn build_playlist_rows(
    db: &LibraryDb,
    tracks: &[Track],
    metadata: &HashMap<String, TrackMetadata>,
    favorites: &HashSet<String>,
    play_counts: &HashMap<String, i64>,
    ratings: &HashMap<String, i32>,
) -> Vec<crate::PlaylistData> {
    let mut rows: Vec<crate::PlaylistData> = db
        .list_playlists()
        .unwrap_or_default()
        .into_iter()
        .map(|p| crate::PlaylistData {
            id: p.id as i32,
            name: p.name.into(),
            track_count: p.track_count as i32,
            is_smart: false,
        })
        .collect();
    for smart in db.list_smart_playlists().unwrap_or_default() {
        let count = lyrics_core::evaluate_smart(
            tracks,
            metadata,
            favorites,
            play_counts,
            ratings,
            &smart.rules,
        )
        .len();
        rows.push(crate::PlaylistData {
            id: -(smart.id as i32),
            name: smart.name.into(),
            track_count: count as i32,
            is_smart: true,
        });
    }
    rows
}

/// Paths for a smart playlist id from the live library state.
pub(crate) fn smart_playlist_paths(
    db: &LibraryDb,
    state: &AppState,
    smart_id: i64,
) -> HashSet<String> {
    let Some(info) = db
        .list_smart_playlists()
        .unwrap_or_default()
        .into_iter()
        .find(|p| p.id == smart_id)
    else {
        return HashSet::new();
    };
    lyrics_core::evaluate_smart(
        &state.all_tracks,
        &state.metadata,
        &state.favorite_paths,
        &state.play_counts,
        &state.ratings,
        &info.rules,
    )
    .into_iter()
    .collect()
}

/// One-line library health readout for the Tracks strip: files that
/// vanished from disk since the last scan, and how many ghost tracks
/// recent scans pruned. Empty-ish healthy state still reports a short
/// all-clear so the strip is a visible heartbeat, not a surprise.
pub(crate) fn build_library_health_text(tracks: &[Track], last_pruned: usize) -> String {
    let missing_files = tracks
        .iter()
        .filter(|t| !std::path::Path::new(&t.audio_path).exists())
        .count();
    let mut parts: Vec<String> = Vec::new();
    if missing_files > 0 {
        parts.push(format!(
            "{missing_files} track file(s) missing on disk — Refresh prunes them"
        ));
    }
    if last_pruned > 0 {
        parts.push(format!("last scan pruned {last_pruned} ghost track(s)"));
    }
    if parts.is_empty() {
        format!(
            "Library healthy: {} tracks, all files present",
            tracks.len()
        )
    } else {
        format!("Library health: {}", parts.join(" · "))
    }
}

pub(crate) fn build_summary(tracks: &[Track]) -> String {
    let (mut synced, mut plain, mut missing, mut audit) = (0, 0, 0, 0);
    for t in tracks {
        match t.status {
            LyricsStatus::Synced => synced += 1,
            LyricsStatus::Plain => plain += 1,
            LyricsStatus::Missing => missing += 1,
            LyricsStatus::Suspicious => audit += 1,
        }
    }
    // `suspicious` used to be folded into "missing", so a library whose lyrics were
    // all present but flagged read as "10 missing" and sent people looking for
    // files that were already there. Audit is its own bucket, and it is only shown
    // when it is non-zero so the common case stays short.
    let base = format!(
        "{} tracks | {} synced | {} plain | {} missing",
        tracks.len(),
        synced,
        plain,
        missing
    );
    if audit > 0 {
        format!("{base} | {audit} audit")
    } else {
        base
    }
}

pub(crate) fn format_time(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    format!("{}:{:02}", s / 60, s % 60)
}

pub(crate) fn current_timestamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let hour = (secs / 3600) % 24;
    let min = (secs / 60) % 60;
    let sec = secs % 60;
    format!("{:02}:{:02}:{:02}", hour, min, sec)
}

/// "now" / "5m ago" / "3h ago" / "Yesterday" / "4d ago" for a unix
/// timestamp, for the recently-played strip cards.
pub(crate) fn format_relative_time(ts: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let age = (now - ts).max(0);
    if age < 60 {
        "just now".to_string()
    } else if age < 3600 {
        format!("{}m ago", age / 60)
    } else if age < 86_400 {
        format!("{}h ago", age / 3600)
    } else if age < 172_800 {
        "Yesterday".to_string()
    } else {
        format!("{}d ago", age / 86_400)
    }
}

/// Rebuild the recently-played strip from AppState: the first distinct
/// recents that are still in the library, newest first, capped at 12.
/// Called on every library load and after each play (via
/// `note_track_played` callers) so the strip never goes stale.
pub(crate) fn refresh_recent_strip(window: &MainWindow, state: &AppState, art_loader: &ArtLoader) {
    // Last-play timestamp per path (play_events is newest-first history).
    let last_played: HashMap<String, i64> = {
        let db = open_database().ok();
        let mut map: HashMap<String, i64> = HashMap::new();
        if let Some(db) = db {
            if let Ok(events) = db.play_events() {
                for (path, ts) in events {
                    map.entry(path).or_insert(ts);
                }
            }
        }
        map
    };
    let rows: Vec<crate::RecentPlayData> = state
        .recent_paths
        .iter()
        .filter_map(|path| {
            let track = state.all_tracks.iter().find(|t| &t.audio_path == path)?;
            let cover = track_cover_now(track, art_loader);
            let has_cover = cover.is_some();
            Some(crate::RecentPlayData {
                path: track.audio_path.clone().into(),
                title: if track.title.trim().is_empty() {
                    std::path::Path::new(&track.audio_path)
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default()
                        .into()
                } else {
                    track.title.clone().into()
                },
                artist: track.artist.clone().into(),
                cover: cover.unwrap_or_default(),
                has_cover,
                // Recents without a history row yet are in-session plays
                // whose DB write is still in flight — by definition the
                // freshest, so label them as such rather than blank.
                when: last_played
                    .get(&track.audio_path)
                    .map(|&ts| format_relative_time(ts))
                    .unwrap_or_else(|| "just now".to_string())
                    .into(),
                plays: state
                    .play_counts
                    .get(&track.audio_path)
                    .copied()
                    .unwrap_or(0) as i32,
            })
        })
        .take(12)
        .collect();
    window.set_recent_tracks(ModelRc::new(VecModel::from(rows)));
}

pub(crate) fn format_unix_timestamp(secs: i64) -> String {
    let secs = secs.max(0) as u64;
    let hour = (secs / 3600) % 24;
    let min = (secs / 60) % 60;
    let sec = secs % 60;
    format!("{:02}:{:02}:{:02}", hour, min, sec)
}

pub(crate) fn open_database() -> Result<LibraryDb, String> {
    let data_dir = app_data_dir().map_err(|e| e.to_string())?;
    fs::create_dir_all(&data_dir).map_err(|e| e.to_string())?;
    LibraryDb::open(data_dir.join("library.sqlite3")).map_err(|e| e.to_string())
}

pub(crate) fn load_library_into_ui(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    art_loader: &ArtLoader,
) {
    let Ok(db) = open_database() else { return };
    let Ok(all_tracks) = db.tracks() else { return };
    let Ok(dirs) = db.directories() else { return };

    art_loader.remember_library(&all_tracks);

    let albums = build_album_data(&all_tracks, art_loader);
    let artists = build_artist_data(&all_tracks);
    let summary = build_summary(&all_tracks);

    let old_covers: HashMap<String, (slint::Image, bool)> = UI_LIBRARY.with(|lib| {
        lib.borrow()
            .tracks
            .iter()
            .filter(|td| td.has_cover)
            .map(|td| (td.path.to_string(), (td.cover.clone(), td.has_cover)))
            .collect()
    });

    let favorite_set: HashSet<String> = db
        .favorite_paths()
        .unwrap_or_default()
        .into_iter()
        .collect();
    let recent_paths = db.recent_played_paths(500).unwrap_or_default();
    let metadata_map = db.track_metadata_map().unwrap_or_default();
    let play_counts = db.play_counts().unwrap_or_default();
    let ratings_map = db.ratings_map().unwrap_or_default();
    let playlist_rows = build_playlist_rows(
        &db,
        &all_tracks,
        &metadata_map,
        &favorite_set,
        &play_counts,
        &ratings_map,
    );
    let manual_queue = db.queue_paths().unwrap_or_default();

    let mut ui_tracks: Vec<TrackData> = all_tracks
        .iter()
        .enumerate()
        .map(|(idx, t)| {
            let metadata = metadata_map.get(&t.audio_path);
            if let Some((cover, has_cover)) = old_covers.get(&t.audio_path) {
                let mut data = track_to_ui_with_metadata(t, metadata, Some(cover.clone()));
                data.has_cover = *has_cover;
                data
            } else if idx < 30 {
                track_to_ui_with_metadata(t, metadata, track_cover_now(t, art_loader))
            } else {
                track_to_ui_with_metadata(t, metadata, track_cover(t, art_loader))
            }
        })
        .collect();
    for track_data in &mut ui_tracks {
        track_data.is_favorite = favorite_set.contains(track_data.path.as_str());
        track_data.play_count = play_counts
            .get(track_data.path.as_str())
            .copied()
            .unwrap_or(0) as i32;
        track_data.rating = ratings_map
            .get(track_data.path.as_str())
            .copied()
            .unwrap_or(0);
    }

    UI_LIBRARY.with(|lib| {
        lib.borrow_mut().set_tracks(ui_tracks);
    });

    let search_text = window.get_search_text();
    let status_filter = window.get_status_filter();

    let (visible_tracks, display_summary) = if let Ok(mut state) = app_state.lock() {
        state.all_tracks = all_tracks.clone();
        state.favorite_paths = favorite_set;
        state.recent_paths = recent_paths;
        state.metadata = metadata_map;
        state.play_counts = play_counts;
        state.ratings = ratings_map;
        state.manual_queue = manual_queue;
        if let Some(playlist_id) = state.playlist_filter {
            // Negative ids are smart playlists (see build_playlist_rows):
            // re-evaluate rules against the fresh metadata every load.
            state.playlist_paths = if playlist_id < 0 {
                smart_playlist_paths(&db, &state, -playlist_id)
            } else {
                db.playlist_tracks(playlist_id)
                    .unwrap_or_default()
                    .into_iter()
                    .collect()
            };
        }
        let (sort_mode, sort_ascending) = (state.sort_mode, state.sort_ascending);
        state.rebuild_filter(
            search_text.as_str(),
            status_filter,
            sort_mode,
            sort_ascending,
        );
        patch_ui_library_selection(&state.selected_paths);
        let filtered = UI_LIBRARY.with(|lib| lib.borrow().get_filtered(&state.filtered_tracks));
        let sum_text = if status_filter == 0 && search_text.is_empty() {
            summary
        } else {
            format!("{} tracks (filtered)", state.filtered_tracks.len())
        };
        (filtered, sum_text)
    } else {
        let all_visible = UI_LIBRARY.with(|lib| lib.borrow().tracks.clone());
        (all_visible, summary)
    };

    art_loader.remember_library_rows(&visible_tracks);
    art_loader.remember_album_cards(&albums);
    window.set_tracks(ModelRc::new(VecModel::from(visible_tracks)));
    publish_album_data(window, albums);
    window.set_artists(ModelRc::new(VecModel::from(artists)));
    window.set_tracks_summary(display_summary.into());
    window.set_playlists(ModelRc::new(VecModel::from(playlist_rows)));
    let (health_text, _) = match app_state.lock() {
        Ok(s) => (
            build_library_health_text(&s.all_tracks, s.last_pruned_count),
            (),
        ),
        Err(_) => (String::new(), ()),
    };
    window.set_tracks_health_text(health_text.into());
    publish_browse_groups(window, app_state);
    if let Ok(state_guard) = app_state.lock() {
        refresh_recent_strip(window, &state_guard, art_loader);
    }

    index_library_art(&all_tracks, art_loader);
    crate::load_health_into_ui(window, &all_tracks);

    window.set_settings_music_dirs(ModelRc::new(VecModel::from(
        dirs.into_iter().map(SharedString::from).collect::<Vec<_>>(),
    )));
}

pub(crate) fn publish_filtered_tracks(window: &MainWindow, state: &AppState, loader: &ArtLoader) {
    // Selection flags live in the cached rows; freshen them from the set so
    // every publish path (search, filter, favorite, selection) agrees.
    patch_ui_library_selection(&state.selected_paths);
    let filtered: Vec<TrackData> =
        UI_LIBRARY.with(|lib| lib.borrow().get_filtered(&state.filtered_tracks));
    loader.remember_library_rows(&filtered);
    window.set_tracks(ModelRc::new(VecModel::from(filtered)));
    let summary_text = if window.get_status_filter() == 0 && window.get_search_text().is_empty() {
        build_summary(&state.all_tracks)
    } else {
        format!("{} tracks (filtered)", state.filtered_tracks.len())
    };
    window.set_tracks_summary(summary_text.into());
}

/// Refresh individual rows of the window's track model from the cached
/// `UiLibrary` rows, without replacing the whole model. Used after
/// selection/favorite flips so clicking a row (or hearting it) does not
/// reset the scroll position or re-render the entire list.
pub(crate) fn patch_track_rows_in_place(window: &MainWindow, paths: &[String]) {
    if paths.is_empty() {
        return;
    }
    let updated: Vec<Option<TrackData>> = paths
        .iter()
        .map(|path| {
            UI_LIBRARY.with(|lib| {
                let lib = lib.borrow();
                lib.path_to_index
                    .get(path)
                    .and_then(|&idx| lib.tracks.get(idx).cloned())
            })
        })
        .collect();
    let model = window.get_tracks();
    let Some(vec_model) = model.as_any().downcast_ref::<VecModel<TrackData>>() else {
        return;
    };
    for (path, row_data) in paths.iter().zip(updated) {
        let Some(row_data) = row_data else { continue };
        for idx in 0..vec_model.row_count() {
            let matches = vec_model
                .row_data(idx)
                .map(|row| row.path.as_str() == path.as_str())
                .unwrap_or(false);
            if matches {
                vec_model.set_row_data(idx, row_data);
                break;
            }
        }
    }
}

/// Flip one track's favorite state everywhere it is visible: the in-memory
/// set, the database (on a worker thread), the row model, the player bar's
/// heart, and — when the Favorites filter is active — the filtered list.
/// Returns the new state.
fn apply_favorite_toggle(
    window: &MainWindow,
    state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
    path: &str,
) -> bool {
    let favorite = {
        let Ok(mut guard) = state.lock() else {
            return false;
        };
        if guard.favorite_paths.remove(path) {
            false
        } else {
            guard.favorite_paths.insert(path.to_string());
            true
        }
    };

    // Persist synchronously: a per-click thread raced a rapid
    // heart→unheart pair (the two writes could land out of order, so the
    // favorite resurrected on the next library load). One row update on
    // the UI thread is cheaper than the confusion.
    if let Ok(db) = open_database() {
        if let Err(error) = db.set_favorite(path, favorite) {
            crate::applog_warn!("Could not persist favorite for {path}: {error}");
        }
    }

    UI_LIBRARY.with(|lib| lib.borrow_mut().patch_favorite(path, favorite));
    if window.get_playing_path().as_str() == path {
        window.set_current_is_favorite(favorite);
    }
    // Only the Favorites filter (index 5) changes membership when a
    // favorite flips; every other view just needs the one row refreshed.
    // A full republish on every heart click reset the scroll position.
    if window.get_status_filter() == 5 {
        if let Ok(mut guard) = state.lock() {
            let (sort_mode, sort_ascending) = (guard.sort_mode, guard.sort_ascending);
            let search_text = window.get_search_text();
            guard.rebuild_filter(
                search_text.as_str(),
                window.get_status_filter(),
                sort_mode,
                sort_ascending,
            );
            publish_filtered_tracks(window, &guard, art_loader);
        }
    } else {
        patch_track_rows_in_place(window, &[path.to_string()]);
    }
    favorite
}

/// Apply one star rating (0 clears) everywhere it is visible, mirroring
/// [`apply_favorite_toggle`]: in-memory map, synchronous database write,
/// the row model, the player-bar stars, and a republish only under the
/// ★ Rated filter (index 10) whose membership the value changes.
fn apply_rating(
    window: &MainWindow,
    state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
    path: &str,
    rating: i32,
) {
    let rating = rating.clamp(0, 5);
    {
        let Ok(mut guard) = state.lock() else { return };
        if rating == 0 {
            guard.ratings.remove(path);
        } else {
            guard.ratings.insert(path.to_string(), rating);
        }
    }

    // Synchronous, like favorites: a deferred write could resurrect a
    // cleared rating when the user clicks stars in quick succession.
    if let Ok(db) = open_database() {
        if let Err(error) = db.set_rating(path, rating) {
            crate::applog_warn!("Could not persist rating for {path}: {error}");
        }
    }

    UI_LIBRARY.with(|lib| lib.borrow_mut().patch_rating(path, rating));
    if window.get_playing_path().as_str() == path {
        window.set_current_rating(rating);
    }
    if window.get_status_filter() == 10 {
        if let Ok(mut guard) = state.lock() {
            let (sort_mode, sort_ascending) = (guard.sort_mode, guard.sort_ascending);
            let search_text = window.get_search_text();
            guard.rebuild_filter(
                search_text.as_str(),
                window.get_status_filter(),
                sort_mode,
                sort_ascending,
            );
            publish_filtered_tracks(window, &guard, art_loader);
        }
    } else {
        patch_track_rows_in_place(window, &[path.to_string()]);
    }
}

pub(crate) fn wire_ratings(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
) {
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let loader = Arc::clone(art_loader);
        window.on_set_rating(move |row_idx, stars| {
            let Some(w) = weak.upgrade() else { return };
            let path = {
                let Ok(guard) = state.lock() else { return };
                guard
                    .filtered_tracks
                    .get(row_idx as usize)
                    .and_then(|&idx| guard.all_tracks.get(idx))
                    .map(|track| track.audio_path.clone())
            };
            if let Some(path) = path {
                apply_rating(&w, &state, &loader, &path, stars);
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let loader = Arc::clone(art_loader);
        window.on_set_current_rating(move |stars| {
            let Some(w) = weak.upgrade() else { return };
            let path = w.get_playing_path().to_string();
            if !path.is_empty() {
                apply_rating(&w, &state, &loader, &path, stars);
            }
        });
    }
}

pub(crate) fn wire_favorites(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
) {
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let loader = Arc::clone(art_loader);
        window.on_toggle_favorite(move |row_idx| {
            let Some(w) = weak.upgrade() else { return };
            let path = {
                let Ok(guard) = state.lock() else { return };
                guard
                    .filtered_tracks
                    .get(row_idx as usize)
                    .and_then(|&idx| guard.all_tracks.get(idx))
                    .map(|track| track.audio_path.clone())
            };
            if let Some(path) = path {
                apply_favorite_toggle(&w, &state, &loader, &path);
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let loader = Arc::clone(art_loader);
        window.on_toggle_current_favorite(move || {
            let Some(w) = weak.upgrade() else { return };
            let path = w.get_playing_path().to_string();
            if !path.is_empty() {
                apply_favorite_toggle(&w, &state, &loader, &path);
            }
        });
    }
}

fn path_at_filtered_row(state: &AppState, row: usize) -> Option<String> {
    state
        .filtered_tracks
        .get(row)
        .and_then(|&idx| state.all_tracks.get(idx))
        .map(|track| track.audio_path.clone())
}

/// Multi-selection for batch tag editing: Ctrl/Cmd+click toggles a track,
/// Shift+click selects the range from the anchor, and the context menu's
/// Select All covers the current filtered list. A plain click (handled by
/// the playback wiring) resets the set to that one track.
pub(crate) fn wire_track_selection(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
) {
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let loader = Arc::clone(art_loader);
        window.on_toggle_selection(move |row_idx| {
            let Some(w) = weak.upgrade() else { return };
            let Ok(mut guard) = state.lock() else { return };
            let Some(path) = path_at_filtered_row(&guard, row_idx as usize) else {
                return;
            };
            if !guard.selected_paths.remove(&path) {
                guard.selected_paths.insert(path.clone());
            }
            guard.selection_anchor_path = Some(path);
            publish_filtered_tracks(&w, &guard, &loader);
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let loader = Arc::clone(art_loader);
        window.on_range_select(move |row_idx| {
            let Some(w) = weak.upgrade() else { return };
            let Ok(mut guard) = state.lock() else { return };
            let row = row_idx as usize;
            let anchor_row = guard.selection_anchor_path.as_ref().and_then(|anchor| {
                guard
                    .filtered_tracks
                    .iter()
                    .position(|&idx| guard.all_tracks[idx].audio_path == *anchor)
            });
            let Some(anchor_row) = anchor_row else {
                // No anchor in view: a Shift+click behaves like Ctrl+click.
                if let Some(path) = path_at_filtered_row(&guard, row) {
                    guard.selected_paths.insert(path.clone());
                    guard.selection_anchor_path = Some(path);
                }
                publish_filtered_tracks(&w, &guard, &loader);
                return;
            };
            let (from, to) = (anchor_row.min(row), anchor_row.max(row));
            guard.selected_paths = guard.filtered_tracks[from..=to]
                .iter()
                .filter_map(|&idx| guard.all_tracks.get(idx))
                .map(|track| track.audio_path.clone())
                .collect();
            publish_filtered_tracks(&w, &guard, &loader);
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let loader = Arc::clone(art_loader);
        window.on_select_all_tracks(move || {
            let Some(w) = weak.upgrade() else { return };
            let Ok(mut guard) = state.lock() else { return };
            guard.selected_paths = guard
                .filtered_tracks
                .iter()
                .filter_map(|&idx| guard.all_tracks.get(idx))
                .map(|track| track.audio_path.clone())
                .collect();
            publish_filtered_tracks(&w, &guard, &loader);
        });
    }
}

/// Apply a playlist-menu selection: positive ids are manual playlists,
/// negative ids are smart playlists (re-evaluated live), 0/-1 = library.
pub(crate) fn apply_playlist_selection(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
    playlist_id: i32,
) {
    let paths: HashSet<String> = if playlist_id > 0 {
        open_database()
            .and_then(|db| {
                db.playlist_tracks(playlist_id as i64)
                    .map_err(|e| e.to_string())
            })
            .unwrap_or_default()
            .into_iter()
            .collect()
    } else if playlist_id < 0 {
        let Ok(s) = app_state.lock() else { return };
        match open_database() {
            Ok(db) => smart_playlist_paths(&db, &s, -(playlist_id as i64)),
            Err(_) => HashSet::new(),
        }
    } else {
        HashSet::new()
    };
    if let Ok(mut s) = app_state.lock() {
        s.playlist_filter = if playlist_id != 0 {
            Some(playlist_id as i64)
        } else {
            None
        };
        s.playlist_paths = paths;
        let (sort_mode, sort_ascending) = (s.sort_mode, s.sort_ascending);
        s.rebuild_filter(
            window.get_search_text().as_str(),
            window.get_status_filter(),
            sort_mode,
            sort_ascending,
        );
        publish_filtered_tracks(window, &s, art_loader);
    }
}

pub(crate) fn wire_search_and_filters(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
) {
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let loader = Arc::clone(art_loader);
        window.on_search_changed(move |text| {
            if let (Some(w), Ok(mut s)) = (weak.upgrade(), state.lock()) {
                let (sort_mode, sort_ascending) = (s.sort_mode, s.sort_ascending);
                s.rebuild_filter(
                    text.as_str(),
                    w.get_status_filter(),
                    sort_mode,
                    sort_ascending,
                );
                publish_filtered_tracks(&w, &s, &loader);
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let loader = Arc::clone(art_loader);
        window.on_filter_changed(move |filter_idx| {
            if let (Some(w), Ok(mut s)) = (weak.upgrade(), state.lock()) {
                let (sort_mode, sort_ascending) = (s.sort_mode, s.sort_ascending);
                s.rebuild_filter(
                    w.get_search_text().as_str(),
                    filter_idx,
                    sort_mode,
                    sort_ascending,
                );
                publish_filtered_tracks(&w, &s, &loader);
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let loader = Arc::clone(art_loader);
        window.on_sort_changed(move |sort_mode, ascending| {
            if let (Some(w), Ok(mut s)) = (weak.upgrade(), state.lock()) {
                s.sort_mode = sort_mode;
                s.sort_ascending = ascending;
                let (sort_mode, sort_ascending) = (s.sort_mode, s.sort_ascending);
                s.rebuild_filter(
                    w.get_search_text().as_str(),
                    w.get_status_filter(),
                    sort_mode,
                    sort_ascending,
                );
                publish_filtered_tracks(&w, &s, &loader);
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let loader = Arc::clone(art_loader);
        window.on_playlist_changed(move |playlist_id| {
            let Some(w) = weak.upgrade() else { return };
            apply_playlist_selection(&w, &state, &loader, playlist_id);
        });
    }
    {
        // Row "Add to queue" action: appends the track to the manual play
        // queue (persisted), which the playback timer consumes before the
        // filtered-list advance. See playback.rs queue handling.
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        window.on_add_to_queue(move |row_idx| {
            let Some(w) = weak.upgrade() else { return };
            let path = {
                let Ok(s) = state.lock() else { return };
                let Some(&track_idx) = s.filtered_tracks.get(row_idx as usize) else {
                    return;
                };
                s.all_tracks.get(track_idx).map(|t| t.audio_path.clone())
            };
            let Some(path) = path else { return };
            if let Ok(mut s) = state.lock() {
                s.manual_queue.retain(|p| p != &path);
                s.manual_queue.push(path.clone());
            }
            std::thread::spawn(move || {
                if let Ok(db) = open_database() {
                    if let Err(error) = db.queue_push(&path) {
                        crate::applog_warn!("Could not queue {path}: {error}");
                    }
                }
            });
            let _ = w;
        });
    }
    {
        // Playlist menu footer: save the current filtered view as a playlist.
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let loader = Arc::clone(art_loader);
        window.on_create_playlist_from_filter(move || {
            let Some(w) = weak.upgrade() else { return };
            let paths: Vec<String> = {
                let Ok(s) = state.lock() else { return };
                s.filtered_tracks
                    .iter()
                    .filter_map(|&i| s.all_tracks.get(i))
                    .map(|t| t.audio_path.clone())
                    .collect()
            };
            if paths.is_empty() {
                w.set_lyrics_action_is_busy(false);
                w.set_lyrics_action_is_error(false);
                w.set_lyrics_action_sticky(false);
                w.set_lyrics_action_status("No tracks in the current filter to save".into());
                return;
            }
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let name = format!("Playlist {secs}");
            let db = match open_database() {
                Ok(db) => db,
                Err(error) => {
                    w.set_lyrics_action_is_error(true);
                    w.set_lyrics_action_status(
                        format!("Could not create playlist: {error}").into(),
                    );
                    return;
                }
            };
            let id = match db.create_playlist(&name) {
                Ok(id) => id,
                Err(error) => {
                    w.set_lyrics_action_is_error(true);
                    w.set_lyrics_action_status(
                        format!("Could not create playlist: {error}").into(),
                    );
                    return;
                }
            };
            for path in &paths {
                let _ = db.playlist_add_track(id, path);
            }
            {
                let rows = {
                    let Ok(s) = state.lock() else { return };
                    build_playlist_rows(
                        &db,
                        &s.all_tracks,
                        &s.metadata,
                        &s.favorite_paths,
                        &s.play_counts,
                        &s.ratings,
                    )
                };
                w.set_playlists(ModelRc::new(VecModel::from(rows)));
            }
            if let Ok(mut s) = state.lock() {
                s.playlist_filter = Some(id);
                s.playlist_paths = paths.iter().cloned().collect();
                let (sort_mode, sort_ascending) = (s.sort_mode, s.sort_ascending);
                s.rebuild_filter(
                    w.get_search_text().as_str(),
                    w.get_status_filter(),
                    sort_mode,
                    sort_ascending,
                );
                publish_filtered_tracks(&w, &s, &loader);
            }
            w.set_selected_playlist(id as i32);
            w.set_lyrics_action_is_busy(false);
            w.set_lyrics_action_is_error(false);
            w.set_lyrics_action_sticky(false);
            w.set_lyrics_action_status(
                format!("Created playlist {name} with {} track(s)", paths.len()).into(),
            );
        });
    }
    {
        // Duplicates banner: preview first (keeper = highest bitrate), then
        // the generic preview dialog's confirm performs the move.
        let weak = window.as_weak();
        window.on_resolve_duplicates(move || {
            let Some(w) = weak.upgrade() else { return };
            let preview = open_database().and_then(|db| {
                let groups = db.duplicate_groups().map_err(|e| e.to_string())?;
                let resolutions = db
                    .resolve_duplicates(true, None)
                    .map_err(|e| e.to_string())?;
                let metadata = db.track_metadata_map().unwrap_or_default();
                // Fingerprint-content groups (same audio, possibly
                // different tags): dry-run destinations included.
                let fingerprints = db.fingerprint_map().unwrap_or_default();
                let records: Vec<(String, String, u32)> = fingerprints
                    .values()
                    .filter(|record| !record.fingerprint.is_empty())
                    .map(|record| {
                        (
                            record.audio_path.clone(),
                            record.fingerprint.clone(),
                            record.duration_secs,
                        )
                    })
                    .collect();
                let content_groups = lyrics_core::content_duplicate_groups(&records, 0.9);
                let content_extras: Vec<String> = content_groups
                    .iter()
                    .flat_map(|group| group.extras.clone())
                    .collect();
                let content_plan = db
                    .resolve_content_duplicates(&content_extras, true)
                    .unwrap_or_default();
                let mut content_lines: Vec<String> = Vec::new();
                for group in &content_groups {
                    content_lines.push(format!(
                        "Same audio (fingerprint {}%): keep {} · move {}",
                        (group.similarity * 100.0).round() as i32,
                        std::path::Path::new(&group.keeper)
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_else(|| group.keeper.clone()),
                        group.extras.len()
                    ));
                    for (from, to) in content_plan
                        .iter()
                        .filter(|(from, _)| group.extras.contains(from))
                    {
                        content_lines.push(format!("    {from} → {to}"));
                    }
                }
                Ok((groups, resolutions, metadata, content_lines))
            });
            match preview {
                Ok((groups, resolutions, metadata, content_lines))
                    if !groups.is_empty() || !content_lines.is_empty() =>
                {
                    let moved: usize = resolutions.iter().map(|r| r.moved.len()).sum();
                    let content_moved = content_lines
                        .iter()
                        .filter(|line| line.starts_with("    "))
                        .count();
                    w.set_preview_kind("duplicates".into());
                    w.set_preview_title(format!(
                        "Resolve {} duplicate group(s)?",
                        groups.len()
                    ).into());
                    w.set_preview_subtitle(format!(
                        "Keeps the highest-bitrate copy of each song; moves {moved} extra file(s) into _Duplicates folders{} . Nothing is deleted.",
                        if content_moved > 0 {
                            format!(" (+ {content_moved} by fingerprint match)")
                        } else {
                            String::new()
                        }
                    ).into());
                    let mut lines = duplicates_preview_lines(&groups, &resolutions, &metadata);
                    lines.extend(content_lines);
                    w.set_preview_lines(ModelRc::new(VecModel::from(
                        lines
                            .into_iter()
                            .map(SharedString::from)
                            .collect::<Vec<_>>(),
                    )));
                    w.set_preview_confirm_label("Move duplicates".into());
                    w.set_preview_open(true);
                }
                Ok(_) => {
                    w.set_lyrics_action_is_busy(false);
                    w.set_lyrics_action_is_error(false);
                    w.set_lyrics_action_sticky(false);
                    w.set_lyrics_action_status("No duplicate groups found.".into());
                }
                Err(error) => {
                    w.set_lyrics_action_is_busy(false);
                    w.set_lyrics_action_is_error(true);
                    w.set_lyrics_action_sticky(false);
                    w.set_lyrics_action_status(
                        format!("Duplicate preview failed: {error}").into(),
                    );
                }
            }
        });
    }
    {
        // Whole-library tag export (Tracks toolbar): CSV or JSON dump of
        // every track's full tag set, chosen by the save dialog's extension.
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        window.on_export_library_tags(move || {
            let Some(w) = weak.upgrade() else { return };
            let paths: Vec<String> = match state.lock() {
                Ok(guard) => guard
                    .all_tracks
                    .iter()
                    .map(|t| t.audio_path.clone())
                    .collect(),
                Err(_) => Vec::new(),
            };
            if paths.is_empty() {
                w.set_lyrics_action_is_busy(false);
                w.set_lyrics_action_is_error(false);
                w.set_lyrics_action_sticky(false);
                w.set_lyrics_action_status("No tracks in the library to export.".into());
                return;
            }
            let Some(destination) = rfd::FileDialog::new()
                .set_title("Export library tags")
                .set_file_name("synced-lyrics-tags.csv")
                .add_filter("CSV", &["csv"])
                .add_filter("JSON", &["json"])
                .save_file()
            else {
                return;
            };
            let rows = lyrics_core::tag_export_rows(&paths);
            let body = if destination
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
            {
                lyrics_core::tags_to_json(&rows)
            } else {
                lyrics_core::tags_to_csv(&rows)
            };
            w.set_lyrics_action_is_busy(false);
            w.set_lyrics_action_sticky(false);
            match std::fs::write(&destination, body) {
                Ok(()) => {
                    w.set_lyrics_action_is_error(false);
                    w.set_lyrics_action_status(
                        format!(
                            "Exported tags for {} track(s) to {}",
                            rows.len(),
                            destination.display()
                        )
                        .into(),
                    );
                }
                Err(error) => {
                    w.set_lyrics_action_is_error(true);
                    w.set_lyrics_action_status(format!("Export failed: {error}").into());
                }
            }
        });
    }
}

/// Local album data used to pick the right MusicBrainz release: the files
/// themselves, the album year when tagged, and the release id embedded in the
/// tags (Picard writes one) when the files carry it.
struct ReleaseLookupContext {
    locals: Vec<lyrics_core::MusicBrainzReleaseLocalTrack>,
    year: Option<u32>,
    release_id: Option<String>,
}

fn release_lookup_context(tracks: &[Track]) -> ReleaseLookupContext {
    let mut year: Option<u32> = None;
    let mut release_ids: BTreeMap<String, usize> = BTreeMap::new();
    let locals = tracks
        .iter()
        .map(|track| {
            let tags = lyrics_core::read_tags(&track.audio_path).unwrap_or_default();
            if year.is_none() {
                year = tags.year.filter(|y| *y > 0);
            }
            let release_id = tags.musicbrainz_release_id.trim();
            if !release_id.is_empty() {
                *release_ids.entry(release_id.to_string()).or_insert(0) += 1;
            }
            lyrics_core::MusicBrainzReleaseLocalTrack {
                path: track.audio_path.clone(),
                title: if tags.title.trim().is_empty() {
                    track.title.clone()
                } else {
                    tags.title.clone()
                },
                artist: if tags.artist.trim().is_empty() {
                    track.artist.clone()
                } else {
                    tags.artist.clone()
                },
                album: if tags.album.trim().is_empty() {
                    track.album.clone()
                } else {
                    tags.album.clone()
                },
                duration_secs: track.duration_seconds,
                track_number: tags.track_number,
                disc_number: tags.disc_number,
                recording_id: tags.musicbrainz_track_id.trim().to_string(),
                isrc: tags.isrc.trim().to_string(),
            }
        })
        .collect();
    let release_id = release_ids
        .into_iter()
        .max_by_key(|(_, count)| *count)
        .map(|(id, _)| id);
    ReleaseLookupContext {
        locals,
        year,
        release_id,
    }
}

fn matched_local_count(
    release: &lyrics_core::MusicBrainzRelease,
    locals: &[lyrics_core::MusicBrainzReleaseLocalTrack],
) -> usize {
    lyrics_core::plan_musicbrainz_release(release, locals)
        .iter()
        .filter(|entry| entry.release_track_index.is_some())
        .count()
}

/// The release picked for a local album plus the ranked search hits, so the
/// dialog can offer "Next edition" when more than one edition matched.
struct ChosenRelease {
    release: lyrics_core::MusicBrainzRelease,
    candidates: Vec<lyrics_core::MusicBrainzReleaseSummary>,
    candidate_index: usize,
    musicbrainz_failed: bool,
}

/// A fallback search hit is only worth fetching when its title and artist are
/// close to the local album. Fuzzy catalogs (JioSaavn, QQ Music) return loosely
/// related albums for underground releases; without this gate a wrong release
/// with a matching track title could be picked and the album would look
/// complete.
fn fallback_summary_is_relevant(
    summary: &lyrics_core::MusicBrainzReleaseSummary,
    artist: &str,
    album: &str,
) -> bool {
    let title_score = lyrics_core::similarity(album, &summary.title);
    let artist_score = if artist.trim().is_empty() || summary.artist.trim().is_empty() {
        1.0
    } else {
        lyrics_core::similarity(artist, &summary.artist)
    };
    title_score >= 0.55 && artist_score >= 0.55
}

/// Credentials for the token-gated album catalogs, loaded from settings.
/// Empty fields simply leave those catalogs out of the search.
fn album_source_credentials() -> lyrics_core::AlbumSourceCredentials {
    lyrics_core::load_settings()
        .map(|settings| lyrics_core::AlbumSourceCredentials::from_settings(&settings))
        .unwrap_or_default()
}

/// "A, B and C" from a list of catalog labels.
fn join_source_labels(labels: &[&str]) -> String {
    match labels {
        [] => String::new(),
        [one] => one.to_string(),
        [rest @ .., last] => format!("{} and {}", rest.join(", "), last),
    }
}

/// Try one fallback catalog: rank its album hits, fetch the best one, and
/// return it when it matches at least one local track.
fn fetch_fallback_album_release(
    summaries: &[lyrics_core::MusicBrainzReleaseSummary],
    artist: &str,
    album: &str,
    context: &ReleaseLookupContext,
    credentials: &lyrics_core::AlbumSourceCredentials,
    throttle_ms: u64,
    throttle: &mut dyn FnMut(u64) -> bool,
) -> Option<ChosenRelease> {
    if summaries.is_empty() {
        return None;
    }
    let ranked: Vec<usize> = lyrics_core::rank_musicbrainz_releases(
        summaries,
        artist,
        album,
        context.locals.len(),
        context.year,
    )
    .into_iter()
    .filter(|index| {
        summaries
            .get(*index)
            .is_some_and(|summary| fallback_summary_is_relevant(summary, artist, album))
    })
    .collect();
    if ranked.is_empty() {
        return None;
    }
    let candidates: Vec<lyrics_core::MusicBrainzReleaseSummary> = ranked
        .iter()
        .filter_map(|index| summaries.get(*index).cloned())
        .collect();
    let mut fallback: Option<ChosenRelease> = None;
    for (attempt, index) in ranked.iter().take(2).enumerate() {
        if throttle(throttle_ms) {
            break;
        }
        let Some(summary) = summaries.get(*index) else {
            continue;
        };
        let Ok(release) =
            lyrics_core::fetch_album_release_with_credentials(&summary.id, credentials)
        else {
            continue;
        };
        if matched_local_count(&release, &context.locals) > 0 {
            return Some(ChosenRelease {
                release,
                candidates,
                candidate_index: attempt,
                musicbrainz_failed: false,
            });
        }
        if fallback.is_none() {
            fallback = Some(ChosenRelease {
                release,
                candidates: candidates.clone(),
                candidate_index: attempt,
                musicbrainz_failed: false,
            });
        }
    }
    fallback
}

/// Run one fallback catalog search and keep its best release: return it when
/// it matches at least one local track, otherwise remember it as the
/// last-resort fallback so the dialog can still show its tracklist.
#[allow(clippy::too_many_arguments)]
fn consider_fallback_source(
    search: Result<Vec<lyrics_core::MusicBrainzReleaseSummary>, String>,
    artist: &str,
    album: &str,
    context: &ReleaseLookupContext,
    credentials: &lyrics_core::AlbumSourceCredentials,
    musicbrainz_failed: bool,
    throttle_ms: u64,
    throttle: &mut dyn FnMut(u64) -> bool,
    fallback_release: &mut Option<ChosenRelease>,
) -> Option<ChosenRelease> {
    let Ok(summaries) = search else {
        return None;
    };
    let mut chosen = fetch_fallback_album_release(
        &summaries,
        artist,
        album,
        context,
        credentials,
        throttle_ms,
        throttle,
    )?;
    chosen.musicbrainz_failed = musicbrainz_failed;
    if matched_local_count(&chosen.release, &context.locals) > 0 {
        return Some(chosen);
    }
    if fallback_release.is_none() {
        *fallback_release = Some(chosen);
    }
    None
}

/// Consecutive failures after which a fallback catalog is skipped for the
/// rest of a scan. A catalog that is down, slow or rejecting credentials
/// would otherwise cost a timeout on every single album.
pub(crate) const CATALOG_FAILURE_LIMIT: u32 = 4;

/// Tracks consecutive failures per fallback catalog so a broken catalog is
/// dropped from the rest of a scan instead of slowing every album down.
pub(crate) struct CatalogHealth {
    failures: std::collections::HashMap<&'static str, u32>,
    newly_disabled: Vec<&'static str>,
}

impl CatalogHealth {
    pub(crate) fn new() -> Self {
        Self {
            failures: std::collections::HashMap::new(),
            newly_disabled: Vec::new(),
        }
    }

    pub(crate) fn allows(&self, catalog: &'static str) -> bool {
        self.failures.get(catalog).copied().unwrap_or(0) < CATALOG_FAILURE_LIMIT
    }

    pub(crate) fn record(&mut self, catalog: &'static str, ok: bool) {
        if ok {
            self.failures.remove(catalog);
            return;
        }
        let count = self.failures.entry(catalog).or_insert(0);
        *count += 1;
        if *count == CATALOG_FAILURE_LIMIT {
            self.newly_disabled.push(catalog);
        }
    }

    pub(crate) fn take_newly_disabled(&mut self) -> Vec<&'static str> {
        std::mem::take(&mut self.newly_disabled)
    }
}

/// Append a "SKIP" log row for each catalog that just crossed the failure
/// limit, so the dialog explains why later albums stop querying it.
fn push_skipped_catalogs(logs: &mut Vec<crate::MissingTracksLogEntry>, health: &mut CatalogHealth) {
    for catalog in health.take_newly_disabled() {
        logs.push(crate::MissingTracksLogEntry {
            timestamp: current_timestamp().into(),
            album: format!("{catalog} unavailable").into(),
            result: "Skipping for the rest of this scan".into(),
            catalog: "—".into(),
            badge_text: "SKIP".into(),
            badge_type: "scan".into(),
        });
    }
}

/// Fetch the release that best fits a local album.
///
/// The release id embedded in the files' tags wins when present; otherwise
/// MusicBrainz search hits are ranked by title, artist, track count, official
/// status and year, and the best one is fetched. If that release matches none
/// of the local tracks, the next-ranked hit is tried. When MusicBrainz is
/// unavailable or has no release, Deezer, iTunes, QQ Music and JioSaavn are
/// tried as fallbacks, followed by whichever token-gated catalogs (Discogs,
/// Last.fm, Genius, Musixmatch, Spotify) have credentials configured.
/// `throttle` waits the requested milliseconds before each request and
/// returns `true` when the caller cancelled. `health` remembers catalogs that
/// keep failing so they are skipped for the rest of a scan. `activity` is
/// called with a short description of the catalog currently being queried so
/// the dialog can show live progress.
#[allow(clippy::too_many_arguments)]
fn fetch_best_album_release(
    artist: &str,
    album: &str,
    context: &ReleaseLookupContext,
    allow_musicbrainz: bool,
    credentials: &lyrics_core::AlbumSourceCredentials,
    health: &mut CatalogHealth,
    activity: &mut dyn FnMut(&str),
    throttle: &mut dyn FnMut(u64) -> bool,
) -> Result<ChosenRelease, String> {
    let mut musicbrainz_failed = !allow_musicbrainz;
    let mut musicbrainz_error: Option<String> = None;
    let mut musicbrainz_fallback: Option<ChosenRelease> = None;
    if allow_musicbrainz {
        if let Some(id) = context.release_id.as_deref() {
            activity("Fetching MusicBrainz release…");
            match lyrics_core::fetch_musicbrainz_release(id) {
                Ok(release) => {
                    return Ok(ChosenRelease {
                        release,
                        candidates: Vec::new(),
                        candidate_index: 0,
                        musicbrainz_failed: false,
                    });
                }
                Err(error) => {
                    musicbrainz_failed = true;
                    musicbrainz_error = Some(error);
                }
            }
        }
        if !musicbrainz_failed {
            activity("Searching MusicBrainz…");
            match lyrics_core::search_musicbrainz_releases(artist, album) {
                Ok(summaries) if !summaries.is_empty() => {
                    let ranked = lyrics_core::rank_musicbrainz_releases(
                        &summaries,
                        artist,
                        album,
                        context.locals.len(),
                        context.year,
                    );
                    let candidates: Vec<lyrics_core::MusicBrainzReleaseSummary> = ranked
                        .iter()
                        .filter_map(|index| summaries.get(*index).cloned())
                        .collect();
                    let mut fallback: Option<(usize, lyrics_core::MusicBrainzRelease)> = None;
                    let mut last_error: Option<String> = None;
                    activity("Fetching MusicBrainz release…");
                    for (attempt, index) in ranked.iter().take(2).enumerate() {
                        if throttle(1100) {
                            break;
                        }
                        let Some(summary) = summaries.get(*index) else {
                            continue;
                        };
                        match lyrics_core::fetch_musicbrainz_release(&summary.id) {
                            Ok(release) => {
                                if matched_local_count(&release, &context.locals) > 0 {
                                    return Ok(ChosenRelease {
                                        release,
                                        candidates,
                                        candidate_index: attempt,
                                        musicbrainz_failed: false,
                                    });
                                }
                                if fallback.is_none() {
                                    fallback = Some((attempt, release));
                                }
                            }
                            Err(error) => last_error = Some(error),
                        }
                    }
                    if let Some((candidate_index, release)) = fallback {
                        musicbrainz_fallback = Some(ChosenRelease {
                            release,
                            candidates,
                            candidate_index,
                            musicbrainz_failed: false,
                        });
                    } else if let Some(error) = last_error {
                        musicbrainz_failed = true;
                        musicbrainz_error = Some(error);
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    musicbrainz_failed = true;
                    musicbrainz_error = Some(error);
                }
            }
        }
    }
    let mut fallback_release: Option<ChosenRelease> = None;
    // The keyless catalogs are independent, so query the enabled ones in
    // parallel and then rank their results in priority order. This keeps a
    // slow catalog (QQ Music can take several seconds) from stalling every
    // album while preserving the same fallback order.
    type AlbumSearchResult = Result<Vec<lyrics_core::MusicBrainzReleaseSummary>, String>;
    type AlbumSearchFn = fn(&str, &str) -> AlbumSearchResult;
    let keyless: [(&'static str, AlbumSearchFn); 4] = [
        ("Deezer", lyrics_core::search_deezer_albums),
        ("iTunes", lyrics_core::search_itunes_albums),
        ("QQ Music", lyrics_core::search_qq_albums),
        ("JioSaavn", lyrics_core::search_jiosaavn_albums),
    ];
    let keyless_results: Vec<(&'static str, AlbumSearchResult)> = {
        activity("Checking Deezer, iTunes, QQ Music and JioSaavn…");
        std::thread::scope(|scope| {
            let handles: Vec<_> = keyless
                .iter()
                .filter(|(catalog, _)| health.allows(catalog))
                .map(|(catalog, search)| {
                    let (catalog, search) = (*catalog, *search);
                    (catalog, scope.spawn(move || search(artist, album)))
                })
                .collect();
            handles
                .into_iter()
                .map(|(catalog, handle)| {
                    let result = handle
                        .join()
                        .unwrap_or_else(|_| Err("Catalog search panicked.".to_string()));
                    (catalog, result)
                })
                .collect()
        })
    };
    for (catalog, result) in keyless_results {
        health.record(catalog, result.is_ok());
        if let Some(chosen) = consider_fallback_source(
            result,
            artist,
            album,
            context,
            credentials,
            musicbrainz_failed,
            150,
            &mut *throttle,
            &mut fallback_release,
        ) {
            return Ok(chosen);
        }
    }
    // Token-gated catalogs only run when their credential is configured.
    let mut optional_cancelled = false;
    if credentials.discogs_configured() && health.allows("Discogs") {
        if throttle(1100) {
            optional_cancelled = true;
        } else {
            activity("Trying Discogs…");
            let result =
                lyrics_core::search_discogs_albums(artist, album, &credentials.discogs_token);
            health.record("Discogs", result.is_ok());
            if let Some(chosen) = consider_fallback_source(
                result,
                artist,
                album,
                context,
                credentials,
                musicbrainz_failed,
                1100,
                &mut *throttle,
                &mut fallback_release,
            ) {
                return Ok(chosen);
            }
        }
    }
    if !optional_cancelled && credentials.lastfm_configured() && health.allows("Last.fm") {
        activity("Trying Last.fm…");
        let result = lyrics_core::search_lastfm_albums(artist, album, &credentials.lastfm_api_key);
        health.record("Last.fm", result.is_ok());
        if let Some(chosen) = consider_fallback_source(
            result,
            artist,
            album,
            context,
            credentials,
            musicbrainz_failed,
            150,
            &mut *throttle,
            &mut fallback_release,
        ) {
            return Ok(chosen);
        }
    }
    if !optional_cancelled && credentials.genius_configured() && health.allows("Genius") {
        activity("Trying Genius…");
        let result = lyrics_core::search_genius_albums(artist, album, &credentials.genius_token);
        health.record("Genius", result.is_ok());
        if let Some(chosen) = consider_fallback_source(
            result,
            artist,
            album,
            context,
            credentials,
            musicbrainz_failed,
            150,
            &mut *throttle,
            &mut fallback_release,
        ) {
            return Ok(chosen);
        }
    }
    if !optional_cancelled && credentials.musixmatch_configured() && health.allows("Musixmatch") {
        activity("Trying Musixmatch…");
        let result =
            lyrics_core::search_musixmatch_albums(artist, album, &credentials.musixmatch_api_key);
        health.record("Musixmatch", result.is_ok());
        if let Some(chosen) = consider_fallback_source(
            result,
            artist,
            album,
            context,
            credentials,
            musicbrainz_failed,
            150,
            &mut *throttle,
            &mut fallback_release,
        ) {
            return Ok(chosen);
        }
    }
    if !optional_cancelled && credentials.spotify_configured() && health.allows("Spotify") {
        activity("Trying Spotify…");
        let result = lyrics_core::search_spotify_albums(
            artist,
            album,
            &credentials.spotify_client_id,
            &credentials.spotify_client_secret,
        );
        health.record("Spotify", result.is_ok());
        if let Some(chosen) = consider_fallback_source(
            result,
            artist,
            album,
            context,
            credentials,
            musicbrainz_failed,
            150,
            &mut *throttle,
            &mut fallback_release,
        ) {
            return Ok(chosen);
        }
    }
    if let Some(chosen) = fallback_release {
        return Ok(chosen);
    }
    if let Some(chosen) = musicbrainz_fallback {
        return Ok(chosen);
    }
    let sources = join_source_labels(&lyrics_core::active_album_source_labels(credentials));
    Err(musicbrainz_error
        .unwrap_or_else(|| format!("No release found for “{artist} — {album}” on {sources}.")))
}

fn track_count_label(count: usize) -> String {
    if count == 1 {
        "1 track".to_string()
    } else {
        format!("{count} tracks")
    }
}

fn most_common_artist(tracks: &[Track]) -> String {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for track in tracks {
        let artist = track.artist.trim();
        if !artist.is_empty() {
            *counts.entry(artist).or_insert(0) += 1;
        }
    }
    counts
        .into_iter()
        .max_by_key(|(_, count)| *count)
        .map(|(artist, _)| artist.to_string())
        .unwrap_or_default()
}

/// One album's missing-track result, ready to publish to the dialog.
struct AlbumMissingResult {
    album: String,
    subtitle: String,
    rows: Vec<crate::ActionListRow>,
    row_queries: Vec<String>,
    entries: Vec<MissingTrackEntry>,
    missing_count: usize,
    source: &'static str,
    candidates: Vec<lyrics_core::MusicBrainzReleaseSummary>,
    candidate_index: usize,
}

/// Build the dialog rows for one album: missing release tracks first (each
/// with a search query), then the local files that matched the release.
fn missing_tracks_rows(
    release: &lyrics_core::MusicBrainzRelease,
    locals: &[lyrics_core::MusicBrainzReleaseLocalTrack],
) -> (Vec<crate::ActionListRow>, Vec<String>, usize) {
    let plan = lyrics_core::plan_musicbrainz_release(release, locals);
    let missing = lyrics_core::missing_release_tracks(release, locals);
    let mut rows: Vec<crate::ActionListRow> = Vec::new();
    let mut queries: Vec<String> = Vec::new();
    for track in &missing {
        rows.push(crate::ActionListRow {
            title: track.display_title().into(),
            subtitle: track.display_detail().into(),
        });
        queries.push(
            format!("{} {}", track.title, track.artist)
                .trim()
                .to_string(),
        );
    }
    let matched: Vec<&lyrics_core::MusicBrainzReleaseMatch> = plan
        .iter()
        .filter(|entry| entry.release_track_index.is_some())
        .collect();
    if !matched.is_empty() {
        rows.push(crate::ActionListRow {
            title: format!("Matched local tracks ({})", matched.len()).into(),
            subtitle: "Local files matched to this release".into(),
        });
        queries.push(String::new());
        for entry in matched {
            let local = &locals[entry.local_index];
            let detail = entry
                .release_track_index
                .and_then(|index| release.tracks.get(index))
                .map(|track| {
                    format!(
                        "→ {} · disc {} track {}",
                        track.title, track.disc_number, track.position
                    )
                })
                .unwrap_or_default();
            rows.push(crate::ActionListRow {
                title: format!("✓ {}", local.title).into(),
                subtitle: detail.into(),
            });
            queries.push(String::new());
        }
    }
    (rows, queries, missing.len())
}

fn album_missing_result(
    album: &str,
    release: &lyrics_core::MusicBrainzRelease,
    locals: &[lyrics_core::MusicBrainzReleaseLocalTrack],
    candidates: Vec<lyrics_core::MusicBrainzReleaseSummary>,
    candidate_index: usize,
) -> AlbumMissingResult {
    let (rows, row_queries, missing_count) = missing_tracks_rows(release, locals);
    let source = lyrics_core::release_source_label(release);
    let entries = lyrics_core::missing_release_tracks(release, locals)
        .into_iter()
        .map(|track| MissingTrackEntry {
            album: album.to_string(),
            album_artist: release.summary.artist.clone(),
            title: track.title.clone(),
            display_title: track.display_title(),
            detail: track.display_detail(),
            catalog: source.to_string(),
            search_query: format!("{} {}", track.title, track.artist)
                .trim()
                .to_string(),
        })
        .collect();
    let subtitle = format!(
        "{} · {} local track(s) · {} missing of {} on the release",
        release.summary.display_text(),
        locals.len(),
        missing_count,
        release.tracks.len()
    );
    AlbumMissingResult {
        album: album.to_string(),
        subtitle,
        rows,
        row_queries,
        entries,
        missing_count,
        source,
        candidates,
        candidate_index,
    }
}

fn publish_album_missing_result(
    w: &MainWindow,
    state: &Arc<Mutex<AppState>>,
    result: AlbumMissingResult,
) {
    let edition_label = if result.candidates.len() > 1 {
        format!(
            "Edition {} of {}",
            result.candidate_index + 1,
            result.candidates.len()
        )
    } else {
        String::new()
    };
    let can_cycle = result.candidates.len() > 1;
    if let Ok(mut guard) = state.lock() {
        guard.missing_tracks_editions = result.candidates;
        guard.missing_tracks_edition_index = result.candidate_index;
        guard.missing_tracks_album = Some(result.album.clone());
        guard.missing_tracks_entries = result.entries;
    }
    w.set_missing_tracks_title(format!("Missing tracks — {}", result.album).into());
    w.set_missing_tracks_subtitle(result.subtitle.into());
    w.set_missing_tracks_rows(ModelRc::new(VecModel::from(result.rows)));
    let row_queries: Vec<SharedString> = result
        .row_queries
        .into_iter()
        .map(SharedString::from)
        .collect();
    w.set_missing_tracks_row_queries(ModelRc::new(VecModel::from(row_queries)));
    let empty_logs: Vec<crate::MissingTracksLogEntry> = Vec::new();
    w.set_missing_tracks_logs(ModelRc::new(VecModel::from(empty_logs)));
    w.set_missing_tracks_running(false);
    w.set_missing_tracks_paused(false);
    w.set_missing_tracks_finished(true);
    w.set_missing_tracks_scan_mode(false);
    w.set_missing_tracks_pill_dismissed(false);
    w.set_missing_tracks_progress(1.0);
    w.set_missing_tracks_progress_text("".into());
    w.set_missing_tracks_current_album("".into());
    w.set_missing_tracks_edition_label(edition_label.into());
    w.set_missing_tracks_can_cycle(can_cycle);
    w.set_missing_tracks_phase_text(
        if result.missing_count == 0 {
            format!("Album is complete on {}.", result.source)
        } else {
            format!(
                "{} track(s) missing from the release.",
                result.missing_count
            )
        }
        .into(),
    );
    w.set_lyrics_action_is_busy(false);
    w.set_lyrics_action_is_error(false);
    w.set_lyrics_action_sticky(false);
    w.set_lyrics_action_status(
        if result.missing_count == 0 {
            format!(
                "“{}” is complete — nothing missing on the release.",
                result.album
            )
        } else {
            format!(
                "“{}” is missing {} track(s) from the release.",
                result.album, result.missing_count
            )
        }
        .into(),
    );
}

/// UTC calendar date (`YYYY-MM-DD`) for export filenames and report headers.
fn current_date_string() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!("{year:04}-{month:02}-{day:02}")
}

fn youtube_search_url(query: &str) -> String {
    format!(
        "https://www.youtube.com/results?search_query={}",
        percent_encode_query(query.trim())
    )
}

fn csv_escape(field: &str) -> String {
    if field.contains(',') || field.contains('"') || field.contains('\n') || field.contains('\r') {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_string()
    }
}

fn html_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn missing_tracks_csv(entries: &[MissingTrackEntry]) -> String {
    let mut out = String::from(
        "Album,Album Artist,Track,Title,Detail,Catalog,Search Query,YouTube Search URL\n",
    );
    for entry in entries {
        out.push_str(&format!(
            "{},{},{},{},{},{},{},{}\n",
            csv_escape(&entry.album),
            csv_escape(&entry.album_artist),
            csv_escape(&entry.display_title),
            csv_escape(&entry.title),
            csv_escape(&entry.detail),
            csv_escape(&entry.catalog),
            csv_escape(&entry.search_query),
            csv_escape(&youtube_search_url(&entry.search_query)),
        ));
    }
    out
}

fn missing_tracks_txt(entries: &[MissingTrackEntry], date: &str) -> String {
    let mut out = String::new();
    out.push_str("Missing tracks\n");
    out.push_str(&format!("Exported: {date} {} UTC\n", current_timestamp()));
    let albums = missing_tracks_album_count(entries);
    out.push_str(&format!(
        "{albums} album(s) · {} missing song(s)\n",
        entries.len()
    ));
    let mut current_album: Option<(&str, &str)> = None;
    for entry in entries {
        let key = (entry.album.as_str(), entry.album_artist.as_str());
        if current_album != Some(key) {
            current_album = Some(key);
            let count = entries
                .iter()
                .filter(|e| e.album == entry.album && e.album_artist == entry.album_artist)
                .count();
            out.push_str(&format!(
                "\n{} — {} ({} missing, {})\n",
                entry.album, entry.album_artist, count, entry.catalog
            ));
        }
        out.push_str(&format!(
            "  {} — {}\n    {}\n",
            entry.display_title,
            entry.detail,
            youtube_search_url(&entry.search_query)
        ));
    }
    out.push_str("\nSearch list (Artist - Title)\n");
    for entry in entries {
        out.push_str(&format!(
            "{} - {}\n",
            entry.album_artist.trim(),
            entry.title.trim()
        ));
    }
    out
}

fn missing_tracks_html(entries: &[MissingTrackEntry], date: &str) -> String {
    let albums = missing_tracks_album_count(entries);
    let mut rows = String::new();
    for entry in entries {
        let url = youtube_search_url(&entry.search_query);
        rows.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td><a href=\"{}\" target=\"_blank\" rel=\"noopener\">Search ↗</a></td></tr>\n",
            html_escape(&entry.album),
            html_escape(&entry.album_artist),
            html_escape(&entry.display_title),
            html_escape(&entry.detail),
            html_escape(&entry.catalog),
            html_escape(&url),
        ));
    }
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Missing tracks — {date}</title>
<style>
  :root {{ color-scheme: light dark; }}
  body {{ font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; margin: 32px auto; max-width: 1100px; padding: 0 20px; color: #1f2430; background: #ffffff; }}
  h1 {{ font-size: 22px; margin: 0 0 4px; }}
  .meta {{ color: #5b6475; font-size: 13px; margin-bottom: 20px; }}
  table {{ width: 100%; border-collapse: collapse; font-size: 13px; }}
  th {{ text-align: left; padding: 8px 10px; border-bottom: 2px solid #d7dbe4; font-size: 11px; letter-spacing: 0.04em; text-transform: uppercase; color: #5b6475; }}
  td {{ padding: 7px 10px; border-bottom: 1px solid #e6e9f0; vertical-align: top; }}
  tr:nth-child(even) td {{ background: #f7f8fb; }}
  a {{ color: #6d4aff; text-decoration: none; font-weight: 600; }}
  @media print {{
    body {{ margin: 0; max-width: none; }}
    a {{ color: inherit; }}
    tr {{ break-inside: avoid; }}
  }}
</style>
</head>
<body>
<h1>Missing tracks</h1>
<div class="meta">Exported {date} {time} UTC · {albums} album(s) · {total} missing song(s)</div>
<table>
<thead><tr><th>Album</th><th>Artist</th><th>Track</th><th>Detail</th><th>Catalog</th><th>Search</th></tr></thead>
<tbody>
{rows}</tbody>
</table>
</body>
</html>
"#,
        date = html_escape(date),
        time = current_timestamp(),
        albums = albums,
        total = entries.len(),
        rows = rows,
    )
}

fn missing_tracks_json(entries: &[MissingTrackEntry], date: &str) -> String {
    let tracks: Vec<serde_json::Value> = entries
        .iter()
        .map(|entry| {
            serde_json::json!({
                "album": entry.album,
                "album_artist": entry.album_artist,
                "title": entry.title,
                "track": entry.display_title,
                "detail": entry.detail,
                "catalog": entry.catalog,
                "search_query": entry.search_query,
                "youtube_url": youtube_search_url(&entry.search_query),
            })
        })
        .collect();
    let payload = serde_json::json!({
        "exported_at": format!("{date} {} UTC", current_timestamp()),
        "albums": missing_tracks_album_count(entries),
        "total_missing": entries.len(),
        "tracks": tracks,
    });
    serde_json::to_string_pretty(&payload).unwrap_or_default()
}

fn missing_tracks_album_count(entries: &[MissingTrackEntry]) -> usize {
    let mut seen: Vec<(&str, &str)> = Vec::new();
    for entry in entries {
        let key = (entry.album.as_str(), entry.album_artist.as_str());
        if !seen.contains(&key) {
            seen.push(key);
        }
    }
    seen.len()
}

fn percent_encode_query(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len() * 3);
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char);
            }
            b' ' => encoded.push('+'),
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

pub(crate) fn wire_album_and_artist_views(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
) {
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let cache = Arc::clone(art_loader);
        window.on_open_album(move |album_idx| {
            let Some(w) = weak.upgrade() else { return };
            let albums_model = w.get_albums();
            let Some(album) = albums_model.row_data(album_idx as usize) else {
                return;
            };
            let album_name = album.name.to_string();
            let mut album_cover_opt: Option<slint::Image> = if album.has_cover {
                Some(album.cover.clone())
            } else {
                album_cover_image_now(&album_name, &cache)
            };
            if let Ok(mut s) = state.lock() {
                let first_track = s.all_tracks.iter().find(|t| t.album == album_name).cloned();
                if album_cover_opt.is_none() {
                    if let Some(first_track) = &first_track {
                        album_cover_opt = track_cover_now(first_track, &cache);
                    }
                }
                let mut detail_rows: Vec<usize> = Vec::new();
                let album_tracks: Vec<TrackData> = s
                    .all_tracks
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| t.album == album_name)
                    .map(|(i, t)| {
                        detail_rows.push(i);
                        let mut data = track_to_ui_with_metadata(
                            t,
                            s.metadata.get(&t.audio_path),
                            track_cover_now(t, &cache),
                        );
                        data.is_favorite = s.favorite_paths.contains(&t.audio_path);
                        data.play_count =
                            s.play_counts.get(&t.audio_path).copied().unwrap_or(0) as i32;
                        data
                    })
                    .collect();
                s.album_detail_tracks = detail_rows;
                cache.remember_album_detail_rows(&album_tracks);
                w.set_album_tracks(ModelRc::new(VecModel::from(album_tracks)));
            }
            if let Some(cover) = album_cover_opt {
                w.set_selected_album_cover(cover);
                w.set_selected_album_has_cover(true);
            } else {
                w.set_selected_album_cover(slint::Image::default());
                w.set_selected_album_has_cover(false);
            }
            w.set_album_detail_mode(true);
            w.set_selected_album_index(album_idx);
        });
    }
    {
        let weak = window.as_weak();
        window.on_back_to_album_grid(move || {
            if let Some(w) = weak.upgrade() {
                w.set_album_detail_mode(false);
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        window.on_download_album(move |album_idx| {
            let Some(w) = weak.upgrade() else { return };
            let Some(album) = w.get_albums().row_data(album_idx as usize) else {
                return;
            };
            if let Ok(mut s) = state.lock() {
                s.batch_scope = BatchScope::for_album(album.name.to_string(), &s.all_tracks);
            }
            crate::downloads::open_batch_dialog(&w, &state);
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let cache = Arc::clone(art_loader);
        window.on_select_artist(move |artist_idx| {
            let Some(w) = weak.upgrade() else { return };
            let artists_model = w.get_artists();
            let Some(artist) = artists_model.row_data(artist_idx as usize) else {
                return;
            };
            let artist_name = artist.name.to_string();
            if let Ok(mut s) = state.lock() {
                let mut detail_rows: Vec<usize> = Vec::new();
                let artist_tracks: Vec<TrackData> = s
                    .all_tracks
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| t.artist == artist_name)
                    .map(|(i, t)| {
                        detail_rows.push(i);
                        let mut data = track_to_ui_with_metadata(
                            t,
                            s.metadata.get(&t.audio_path),
                            track_cover_now(t, &cache),
                        );
                        data.is_favorite = s.favorite_paths.contains(&t.audio_path);
                        data.play_count =
                            s.play_counts.get(&t.audio_path).copied().unwrap_or(0) as i32;
                        data
                    })
                    .collect();
                s.artist_detail_tracks = detail_rows;
                cache.remember_artist_detail_rows(&artist_tracks);
                w.set_artist_tracks(ModelRc::new(VecModel::from(artist_tracks)));
            }
            w.set_selected_artist_index(artist_idx);
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        window.on_download_artist(move |artist_idx| {
            let Some(w) = weak.upgrade() else { return };
            let Some(artist) = w.get_artists().row_data(artist_idx as usize) else {
                return;
            };
            if let Ok(mut s) = state.lock() {
                s.batch_scope = BatchScope::for_artist(artist.name.to_string(), &s.all_tracks);
            }
            crate::downloads::open_batch_dialog(&w, &state);
        });
    }
    {
        // "No cover only" toggle on the Albums grid: re-publish the grid
        // filtered to albums without cover art (indices stay aligned).
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let cache = Arc::clone(art_loader);
        window.on_albums_covers_filter_changed(move |show_missing| {
            let Some(w) = weak.upgrade() else { return };
            w.set_albums_show_missing_covers(show_missing);
            let tracks = state
                .lock()
                .map(|guard| guard.all_tracks.clone())
                .unwrap_or_default();
            publish_album_data(&w, build_album_data(&tracks, &cache));
        });
    }
    {
        // Album completeness: look up the album's MusicBrainz release and
        // list the release tracks no local file matched. Read-only — it never
        // writes tags or touches files.
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        window.on_find_missing_tracks(move |album_idx| {
            let Some(w) = weak.upgrade() else { return };
            // A whole-library scan owns the dialog while it runs; bring it
            // back instead of letting a single-album lookup clobber it.
            if let Ok(guard) = state.lock() {
                if guard.missing_tracks_cancel.is_some() {
                    w.set_missing_tracks_open(true);
                    return;
                }
            }
            let Some(album) = w.get_albums().row_data(album_idx as usize) else {
                return;
            };
            let album_name = album.name.to_string();
            let artist_name = album.artist.to_string();
            let local_tracks: Vec<Track> = state
                .lock()
                .map(|guard| {
                    guard
                        .all_tracks
                        .iter()
                        .filter(|t| t.album == album_name)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            if local_tracks.is_empty() {
                w.set_lyrics_action_is_busy(false);
                w.set_lyrics_action_is_error(true);
                w.set_lyrics_action_sticky(true);
                w.set_lyrics_action_status("No local tracks found for this album.".into());
                return;
            }
            w.set_lyrics_action_is_busy(true);
            w.set_lyrics_action_is_error(false);
            w.set_lyrics_action_sticky(false);
            w.set_lyrics_action_status(
                format!("Checking online catalogs for “{album_name}”…").into(),
            );
            let weak_bg = weak.clone();
            let state_bg = Arc::clone(&state);
            let credentials = album_source_credentials();
            std::thread::spawn(move || {
                let result = (|| -> Result<AlbumMissingResult, String> {
                    let context = release_lookup_context(&local_tracks);
                    let mut health = CatalogHealth::new();
                    let chosen = fetch_best_album_release(
                        &artist_name,
                        &album_name,
                        &context,
                        true,
                        &credentials,
                        &mut health,
                        &mut |_| {},
                        &mut |ms| {
                            std::thread::sleep(std::time::Duration::from_millis(ms));
                            false
                        },
                    )?;
                    Ok(album_missing_result(
                        &album_name,
                        &chosen.release,
                        &context.locals,
                        chosen.candidates,
                        chosen.candidate_index,
                    ))
                })();
                match result {
                    Ok(result) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            let Some(w) = weak_bg.upgrade() else { return };
                            publish_album_missing_result(&w, &state_bg, result);
                            w.set_missing_tracks_open(true);
                        });
                    }
                    Err(error) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            let Some(w) = weak_bg.upgrade() else { return };
                            w.set_lyrics_action_is_busy(false);
                            w.set_lyrics_action_is_error(true);
                            w.set_lyrics_action_sticky(true);
                            w.set_lyrics_action_status(error.into());
                        });
                    }
                }
            });
        });
    }
    {
        // Cycle to the next-ranked MusicBrainz edition for the album in the
        // dialog and recompute the missing list against it.
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        window.on_missing_tracks_next_edition(move || {
            let Some(w) = weak.upgrade() else { return };
            let (album_name, editions, next_index) = {
                let Ok(mut guard) = state.lock() else { return };
                if guard.missing_tracks_editions.len() <= 1 {
                    return;
                }
                let Some(album) = guard.missing_tracks_album.clone() else {
                    return;
                };
                let next =
                    (guard.missing_tracks_edition_index + 1) % guard.missing_tracks_editions.len();
                guard.missing_tracks_edition_index = next;
                (album, guard.missing_tracks_editions.clone(), next)
            };
            let Some(summary) = editions.get(next_index).cloned() else {
                return;
            };
            let local_tracks: Vec<Track> = state
                .lock()
                .map(|guard| {
                    guard
                        .all_tracks
                        .iter()
                        .filter(|t| t.album == album_name)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            if local_tracks.is_empty() {
                return;
            }
            w.set_missing_tracks_running(true);
            w.set_missing_tracks_finished(false);
            w.set_missing_tracks_progress(1.0);
            w.set_missing_tracks_progress_text(
                format!("Edition {} of {}", next_index + 1, editions.len()).into(),
            );
            w.set_missing_tracks_phase_text("Loading edition…".into());
            w.set_missing_tracks_current_album(summary.display_text().into());
            w.set_missing_tracks_logs(ModelRc::new(VecModel::from(vec![
                crate::MissingTracksLogEntry {
                    timestamp: current_timestamp().into(),
                    album: format!("{} — {}", summary.artist, album_name).into(),
                    result: format!("Fetching edition {} of {}", next_index + 1, editions.len())
                        .into(),
                    catalog: "—".into(),
                    badge_text: "SCAN".into(),
                    badge_type: "scan".into(),
                },
            ])));
            let weak_bg = weak.clone();
            let state_bg = Arc::clone(&state);
            std::thread::spawn(move || {
                let result = (|| -> Result<AlbumMissingResult, String> {
                    let context = release_lookup_context(&local_tracks);
                    let credentials = album_source_credentials();
                    let release = lyrics_core::fetch_album_release_with_credentials(
                        &summary.id,
                        &credentials,
                    )?;
                    Ok(album_missing_result(
                        &album_name,
                        &release,
                        &context.locals,
                        editions,
                        next_index,
                    ))
                })();
                match result {
                    Ok(result) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            let Some(w) = weak_bg.upgrade() else { return };
                            publish_album_missing_result(&w, &state_bg, result);
                        });
                    }
                    Err(error) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            let Some(w) = weak_bg.upgrade() else { return };
                            w.set_missing_tracks_running(false);
                            w.set_missing_tracks_finished(true);
                            let empty_logs: Vec<crate::MissingTracksLogEntry> = Vec::new();
                            w.set_missing_tracks_logs(ModelRc::new(VecModel::from(empty_logs)));
                            w.set_missing_tracks_phase_text(
                                format!("Could not load edition: {error}").into(),
                            );
                        });
                    }
                }
            });
        });
    }
    {
        // Clicking a missing-track row opens a YouTube search for it.
        let weak = window.as_weak();
        window.on_missing_tracks_search_row(move |index| {
            let Some(w) = weak.upgrade() else { return };
            let queries = w.get_missing_tracks_row_queries();
            let Some(query) = queries.row_data(index as usize) else {
                return;
            };
            let query = query.trim().to_string();
            if query.is_empty() {
                return;
            }
            let url = format!(
                "https://www.youtube.com/results?search_query={}",
                percent_encode_query(&query)
            );
            if let Err(error) = crate::settings_wiring::open_in_browser(&url) {
                w.set_lyrics_action_is_error(true);
                w.set_lyrics_action_sticky(true);
                w.set_lyrics_action_status(format!("Could not open browser: {error}").into());
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        window.on_missing_tracks_close(move || {
            let Some(w) = weak.upgrade() else { return };
            // Closing while a scan runs minimizes it to the background pill;
            // the scan keeps running until it finishes or Stop is pressed.
            if w.get_missing_tracks_running() {
                w.set_missing_tracks_open(false);
                return;
            }
            if let Ok(mut guard) = state.lock() {
                guard.missing_tracks_editions.clear();
                guard.missing_tracks_edition_index = 0;
                guard.missing_tracks_album = None;
                guard.missing_tracks_entries.clear();
            }
            w.set_missing_tracks_open(false);
            w.set_missing_tracks_finished(false);
            w.set_missing_tracks_pill_dismissed(true);
        });
    }
    {
        // Whole-library completeness scan: every album in the library is
        // checked against its MusicBrainz release (with Deezer/iTunes fallback
        // when MusicBrainz is down or has no release), and the dialog lists the
        // missing songs grouped by album. Read-only, throttled to MusicBrainz's
        // 1 request/second limit, and pausable/cancelable from the dialog.
        // Closing the dialog minimizes it to a background pill; the scan keeps
        // running until it finishes or Stop is pressed.
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        window.on_scan_missing_tracks(move || {
            let Some(w) = weak.upgrade() else { return };
            // One scan at a time: a second click just brings the running
            // scan's dialog back to the front.
            if let Ok(guard) = state.lock() {
                if guard.missing_tracks_cancel.is_some() {
                    w.set_missing_tracks_open(true);
                    return;
                }
            }
            let mut groups: Vec<(String, String, Vec<Track>)> = Vec::new();
            if let Ok(guard) = state.lock() {
                let mut by_album: BTreeMap<String, Vec<Track>> = BTreeMap::new();
                for track in &guard.all_tracks {
                    if track.album.trim().is_empty() {
                        continue;
                    }
                    by_album
                        .entry(track.album.clone())
                        .or_default()
                        .push(track.clone());
                }
                groups = by_album
                    .into_iter()
                    .map(|(album, tracks)| {
                        let artist = most_common_artist(&tracks);
                        (album, artist, tracks)
                    })
                    .collect();
            }
            if groups.is_empty() {
                w.set_lyrics_action_is_busy(false);
                w.set_lyrics_action_is_error(true);
                w.set_lyrics_action_sticky(true);
                w.set_lyrics_action_status("No albums to scan.".into());
                return;
            }
            let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let paused = Arc::new(std::sync::atomic::AtomicBool::new(false));
            if let Ok(mut guard) = state.lock() {
                guard.missing_tracks_cancel = Some(Arc::clone(&cancel));
                guard.missing_tracks_paused = Some(Arc::clone(&paused));
                guard.missing_tracks_editions.clear();
                guard.missing_tracks_edition_index = 0;
                guard.missing_tracks_album = None;
                guard.missing_tracks_entries.clear();
            }
            let total = groups.len();
            let credentials = album_source_credentials();
            let sources_label =
                join_source_labels(&lyrics_core::active_album_source_labels(&credentials));
            w.set_missing_tracks_sources_label(sources_label.into());
            w.set_missing_tracks_title("Missing tracks — whole library".into());
            w.set_missing_tracks_subtitle(format!(
                "Checking {total} album(s) against online catalogs…"
            ).into());
            w.set_missing_tracks_progress(0.0);
            w.set_missing_tracks_progress_text(format!("0 / {total} albums").into());
            w.set_missing_tracks_elapsed_text("Elapsed: 00:00".into());
            w.set_missing_tracks_eta_text("Remaining: Calculating…".into());
            w.set_missing_tracks_stats(MissingTracksStats {
                total: total as i32,
                processed: 0,
                remaining: total as i32,
                complete: 0,
                missing: 0,
                not_found: 0,
                errors: 0,
            });
            w.set_missing_tracks_phase_text("Starting catalog lookup…".into());
            w.set_missing_tracks_current_album("".into());
            w.set_missing_tracks_edition_label("".into());
            w.set_missing_tracks_can_cycle(false);
            w.set_missing_tracks_logs(ModelRc::new(VecModel::from(Vec::<crate::MissingTracksLogEntry>::new())));
            w.set_missing_tracks_rows(ModelRc::new(VecModel::from(Vec::<crate::ActionListRow>::new())));
            w.set_missing_tracks_row_queries(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
            w.set_missing_tracks_running(true);
            w.set_missing_tracks_paused(false);
            w.set_missing_tracks_finished(false);
            w.set_missing_tracks_scan_mode(true);
            w.set_missing_tracks_pill_dismissed(false);
            w.set_missing_tracks_done_label("Scan Complete".into());
            w.set_missing_tracks_done_subtitle("".into());
            w.set_missing_tracks_open(true);
            w.set_lyrics_action_is_busy(false);
            w.set_lyrics_action_is_error(false);
            w.set_lyrics_action_sticky(false);
            w.set_lyrics_action_status("".into());

            let weak_bg = weak.clone();
            let state_bg = Arc::clone(&state);
            std::thread::spawn(move || {
                let mut rows: Vec<crate::ActionListRow> = Vec::new();
                let mut row_queries: Vec<String> = Vec::new();
                let mut entries: Vec<MissingTrackEntry> = Vec::new();
                let mut logs: Vec<crate::MissingTracksLogEntry> = Vec::new();
                let mut albums_with_missing = 0usize;
                let mut albums_checked = 0usize;
                let mut albums_complete = 0usize;
                let mut albums_not_found = 0usize;
                let mut albums_errors = 0usize;
                let mut missing_total = 0usize;
                let mut stopped = false;
                let mut allow_musicbrainz = true;
                let mut musicbrainz_failures = 0usize;
                let mut catalog_health = CatalogHealth::new();
                let mut last_activity = String::new();
                let mut activity = |text: &str| {
                    if last_activity == text {
                        return;
                    }
                    last_activity.clear();
                    last_activity.push_str(text);
                    let weak = weak_bg.clone();
                    let text = text.to_string();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = weak.upgrade() {
                            w.set_missing_tracks_phase_text(text.into());
                        }
                    });
                };

                // Lightweight wall-clock ticker: owns the live Elapsed/ETA
                // line so the scan loop never has to touch the UI thread for
                // timing. Paused time does not count toward the ETA.
                let active_elapsed = Arc::new(Mutex::new(std::time::Duration::ZERO));
                let processed_counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let ticker_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let ticker = {
                    let event_loop = weak_bg.clone();
                    let active_elapsed = Arc::clone(&active_elapsed);
                    let processed_counter = Arc::clone(&processed_counter);
                    let ticker_stop = Arc::clone(&ticker_stop);
                    let cancel = Arc::clone(&cancel);
                    let paused = Arc::clone(&paused);
                    std::thread::spawn(move || {
                        let mut last_tick = std::time::Instant::now();
                        let mut last_ui = std::time::Instant::now();
                        while !ticker_stop.load(std::sync::atomic::Ordering::Relaxed) {
                            std::thread::sleep(std::time::Duration::from_millis(250));
                            let now = std::time::Instant::now();
                            let delta = now.saturating_duration_since(last_tick);
                            last_tick = now;
                            let running = !paused.load(std::sync::atomic::Ordering::Relaxed)
                                && !cancel.load(std::sync::atomic::Ordering::Relaxed);
                            if running {
                                if let Ok(mut acc) = active_elapsed.lock() {
                                    *acc += delta;
                                }
                            }
                            if now.saturating_duration_since(last_ui)
                                >= std::time::Duration::from_secs(1)
                            {
                                last_ui = now;
                                if ticker_stop.load(std::sync::atomic::Ordering::Relaxed) {
                                    break;
                                }
                                let elapsed = active_elapsed.lock().map(|d| *d).unwrap_or_default();
                                let processed = processed_counter
                                    .load(std::sync::atomic::Ordering::Relaxed)
                                    .min(total);
                                let elapsed_text =
                                    format!("Elapsed: {}", format_duration_hms(elapsed.as_secs()));
                                let eta_text =
                                    format_eta_text(elapsed.as_secs_f64(), processed, total);
                                let el = event_loop.clone();
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let Some(w) = el.upgrade() {
                                        w.set_missing_tracks_elapsed_text(elapsed_text.into());
                                        w.set_missing_tracks_eta_text(eta_text.into());
                                    }
                                });
                            }
                        }
                    })
                };
                struct StopOnDrop(Arc<std::sync::atomic::AtomicBool>);
                impl Drop for StopOnDrop {
                    fn drop(&mut self) {
                        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                let _ticker_stop_guard = StopOnDrop(Arc::clone(&ticker_stop));

                for (index, (album, artist, tracks)) in groups.iter().enumerate() {
                    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                        stopped = true;
                        break;
                    }
                    // Pause: hold here until Resume or Stop.
                    while paused.load(std::sync::atomic::Ordering::Relaxed)
                        && !cancel.load(std::sync::atomic::Ordering::Relaxed)
                    {
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                        stopped = true;
                        break;
                    }
                    if index > 0 {
                        // Throttle to MusicBrainz's 1 req/s limit, but wake
                        // early when Stop is pressed or the scan is paused.
                        // Fallback catalogs allow much faster requests, so skip
                        // the long wait once MusicBrainz is skipped.
                        let gap = if allow_musicbrainz { 1100 } else { 200 };
                        let mut gap_start = std::time::Instant::now();
                        loop {
                            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                                stopped = true;
                                break;
                            }
                            if paused.load(std::sync::atomic::Ordering::Relaxed) {
                                std::thread::sleep(std::time::Duration::from_millis(50));
                                gap_start = std::time::Instant::now();
                                continue;
                            }
                            if gap_start.elapsed() >= std::time::Duration::from_millis(gap) {
                                break;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(50));
                        }
                        if stopped {
                            break;
                        }
                    }
                    let current = format!("{} — {}", artist, album);
                    let progress = index as f32 / total as f32;
                    let progress_text = format!("{} / {} albums", index, total);
                    let _ = slint::invoke_from_event_loop({
                        let weak = weak_bg.clone();
                        let current = current.clone();
                        let progress_text = progress_text.clone();
                        move || {
                            if let Some(w) = weak.upgrade() {
                                w.set_missing_tracks_progress(progress);
                                w.set_missing_tracks_progress_text(progress_text.into());
                                w.set_missing_tracks_current_album(current.into());
                            }
                        }
                    });
                    let context = release_lookup_context(tracks);
                    let chosen = match fetch_best_album_release(
                        artist,
                        album,
                        &context,
                        allow_musicbrainz,
                        &credentials,
                        &mut catalog_health,
                        &mut activity,
                        &mut |ms| {
                            let mut waited = 0u64;
                            while waited < ms {
                                if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                                    return true;
                                }
                                if paused.load(std::sync::atomic::Ordering::Relaxed) {
                                    std::thread::sleep(std::time::Duration::from_millis(50));
                                    waited = 0;
                                    continue;
                                }
                                std::thread::sleep(std::time::Duration::from_millis(50));
                                waited += 50;
                            }
                            false
                        },
                    ) {
                        Ok(chosen) => chosen,
                        Err(error) => {
                            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                                stopped = true;
                                break;
                            }
                            let (badge_text, badge_type, result) =
                                if error.starts_with("No release found")
                                    || error.starts_with("No MusicBrainz release found")
                                {
                                    albums_not_found += 1;
                                    ("NOT FOUND", "missing", "No release on any catalog".to_string())
                                } else {
                                    albums_errors += 1;
                                    ("ERROR", "error", error)
                                };
                            logs.push(crate::MissingTracksLogEntry {
                                timestamp: current_timestamp().into(),
                                album: format!("{artist} — {album}").into(),
                                result: result.into(),
                                catalog: "—".into(),
                                badge_text: badge_text.into(),
                                badge_type: badge_type.into(),
                            });
                            push_skipped_catalogs(&mut logs, &mut catalog_health);
                            let processed = index + 1;
                            processed_counter
                                .store(processed, std::sync::atomic::Ordering::Relaxed);
                            let stats = MissingTracksStats {
                                total: total as i32,
                                processed: processed as i32,
                                remaining: (total - processed) as i32,
                                complete: albums_complete as i32,
                                missing: albums_with_missing as i32,
                                not_found: albums_not_found as i32,
                                errors: albums_errors as i32,
                            };
                            let _ = slint::invoke_from_event_loop({
                                let weak = weak_bg.clone();
                                let logs = logs.clone();
                                move || {
                                    if let Some(w) = weak.upgrade() {
                                        w.set_missing_tracks_logs(ModelRc::new(VecModel::from(logs)));
                                        w.set_missing_tracks_stats(stats);
                                    }
                                }
                            });
                            continue;
                        }
                    };
                    if chosen.musicbrainz_failed {
                        musicbrainz_failures += 1;
                        if musicbrainz_failures >= 3 && allow_musicbrainz {
                            allow_musicbrainz = false;
                            logs.push(crate::MissingTracksLogEntry {
                                timestamp: current_timestamp().into(),
                                album: "MusicBrainz unavailable".into(),
                                result: "Switching to Deezer/iTunes".into(),
                                catalog: "—".into(),
                                badge_text: "FALLBACK".into(),
                                badge_type: "scan".into(),
                            });
                        }
                    } else {
                        musicbrainz_failures = 0;
                    }
                    let release = chosen.release;
                    let source = lyrics_core::release_source_label(&release);
                    albums_checked += 1;
                    let missing = lyrics_core::missing_release_tracks(&release, &context.locals);
                    if missing.is_empty() {
                        albums_complete += 1;
                        logs.push(crate::MissingTracksLogEntry {
                            timestamp: current_timestamp().into(),
                            album: format!("{artist} — {album}").into(),
                            result: track_count_label(release.tracks.len()).into(),
                            catalog: source.into(),
                            badge_text: "COMPLETE".into(),
                            badge_type: "synced".into(),
                        });
                    } else {
                        albums_with_missing += 1;
                        missing_total += missing.len();
                        logs.push(crate::MissingTracksLogEntry {
                            timestamp: current_timestamp().into(),
                            album: format!("{artist} — {album}").into(),
                            result: format!("{} missing of {}", missing.len(), release.tracks.len())
                                .into(),
                            catalog: source.into(),
                            badge_text: "MISSING".into(),
                            badge_type: "missing".into(),
                        });
                        rows.push(crate::ActionListRow {
                            title: format!("{album} — {artist}").into(),
                            subtitle: format!(
                                "{} missing of {} on {}",
                                missing.len(),
                                release.tracks.len(),
                                source
                            )
                            .into(),
                        });
                        row_queries.push(String::new());
                        for track in &missing {
                            let query = format!("{} {}", track.title, track.artist)
                                .trim()
                                .to_string();
                            rows.push(crate::ActionListRow {
                                title: format!("    {}", track.display_title()).into(),
                                subtitle: format!("    {}", track.display_detail()).into(),
                            });
                            entries.push(MissingTrackEntry {
                                album: album.clone(),
                                album_artist: artist.clone(),
                                title: track.title.clone(),
                                display_title: track.display_title(),
                                detail: track.display_detail(),
                                catalog: source.to_string(),
                                search_query: query.clone(),
                            });
                            row_queries.push(query);
                        }
                    }
                    push_skipped_catalogs(&mut logs, &mut catalog_health);
                    let processed = index + 1;
                    processed_counter.store(processed, std::sync::atomic::Ordering::Relaxed);
                    let stats = MissingTracksStats {
                        total: total as i32,
                        processed: processed as i32,
                        remaining: (total - processed) as i32,
                        complete: albums_complete as i32,
                        missing: albums_with_missing as i32,
                        not_found: albums_not_found as i32,
                        errors: albums_errors as i32,
                    };
                    let _ = slint::invoke_from_event_loop({
                        let weak = weak_bg.clone();
                        let logs = logs.clone();
                        move || {
                            if let Some(w) = weak.upgrade() {
                                w.set_missing_tracks_logs(ModelRc::new(VecModel::from(logs)));
                                w.set_missing_tracks_stats(stats);
                            }
                        }
                    });
                }

                ticker_stop.store(true, std::sync::atomic::Ordering::Relaxed);
                let _ = ticker.join();

                if let Ok(mut guard) = state_bg.lock() {
                    guard.missing_tracks_cancel = None;
                    guard.missing_tracks_paused = None;
                    guard.missing_tracks_entries = entries;
                }
                let checked = albums_checked;
                let total_done = if stopped { checked } else { total };
                let elapsed = active_elapsed.lock().map(|d| *d).unwrap_or_default();
                let final_stats = MissingTracksStats {
                    total: total as i32,
                    processed: total_done as i32,
                    remaining: (total - total_done) as i32,
                    complete: albums_complete as i32,
                    missing: albums_with_missing as i32,
                    not_found: albums_not_found as i32,
                    errors: albums_errors as i32,
                };
                let done_label = if stopped {
                    "Scan Stopped"
                } else {
                    "Scan Complete"
                };
                let done_subtitle = if missing_total == 0 {
                    if stopped {
                        format!("Stopped after {total_done} of {total} album(s)")
                    } else {
                        "No missing tracks found".to_string()
                    }
                } else {
                    format!("{missing_total} missing in {albums_with_missing} album(s)")
                };
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(w) = weak_bg.upgrade() else { return };
                    let subtitle = if stopped {
                        format!(
                            "Stopped — {checked} of {total} album(s) checked · {albums_with_missing} with missing tracks · {missing_total} missing song(s) · {albums_not_found} not found on any catalog"
                        )
                    } else {
                        format!(
                            "{checked} of {total} album(s) checked · {albums_with_missing} with missing tracks · {missing_total} missing song(s) · {albums_not_found} not found on any catalog"
                        )
                    };
                    let subtitle = if albums_errors > 0 {
                        format!("{subtitle} · {albums_errors} error(s)")
                    } else {
                        subtitle
                    };
                    w.set_missing_tracks_subtitle(subtitle.into());
                    w.set_missing_tracks_progress(if stopped {
                        checked as f32 / total as f32
                    } else {
                        1.0
                    });
                    w.set_missing_tracks_progress_text(format!("{total_done} / {total} albums").into());
                    w.set_missing_tracks_elapsed_text(
                        format!("Elapsed: {}", format_duration_hms(elapsed.as_secs())).into(),
                    );
                    w.set_missing_tracks_eta_text(
                        if stopped {
                            "Remaining: --:--"
                        } else {
                            "Remaining: 00:00"
                        }
                        .into(),
                    );
                    w.set_missing_tracks_stats(final_stats);
                    w.set_missing_tracks_current_album("".into());
                    w.set_missing_tracks_phase_text(if stopped {
                        format!("Stopped — {albums_with_missing} album(s) incomplete, {missing_total} song(s) missing.")
                    } else {
                        format!("Done — {albums_with_missing} album(s) incomplete, {missing_total} song(s) missing.")
                    }.into());
                    w.set_missing_tracks_rows(ModelRc::new(VecModel::from(rows)));
                    let row_queries: Vec<SharedString> =
                        row_queries.into_iter().map(SharedString::from).collect();
                    w.set_missing_tracks_row_queries(ModelRc::new(VecModel::from(row_queries)));
                    w.set_missing_tracks_running(false);
                    w.set_missing_tracks_paused(false);
                    w.set_missing_tracks_finished(true);
                    w.set_missing_tracks_done_label(done_label.into());
                    w.set_missing_tracks_done_subtitle(done_subtitle.into());
                });
            });
        });
    }
    {
        // Stop the scan from the dialog: the worker checks this flag between
        // albums and during the 1 req/s throttle wait.
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        window.on_missing_tracks_stop(move || {
            if let Ok(guard) = state.lock() {
                if let Some(flag) = guard.missing_tracks_cancel.as_ref() {
                    flag.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                if let Some(flag) = guard.missing_tracks_paused.as_ref() {
                    flag.store(false, std::sync::atomic::Ordering::Relaxed);
                }
            }
            if let Some(w) = weak.upgrade() {
                w.set_missing_tracks_paused(false);
                w.set_missing_tracks_phase_text("Stopping…".into());
            }
        });
    }
    {
        // Pause/resume the whole-library scan. The worker holds between albums
        // and during throttle waits while this flag is set.
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        window.on_missing_tracks_pause_resume(move || {
            if let Ok(guard) = state.lock() {
                if let Some(flag) = guard.missing_tracks_paused.as_ref() {
                    let was_paused = flag.load(std::sync::atomic::Ordering::Relaxed);
                    flag.store(!was_paused, std::sync::atomic::Ordering::Relaxed);
                    if let Some(w) = weak.upgrade() {
                        w.set_missing_tracks_paused(!was_paused);
                    }
                }
            }
        });
    }
    {
        // Export the missing-track list (whole-library scan or single album)
        // as CSV, TXT, HTML (printable to PDF) or JSON.
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        window.on_missing_tracks_export(move |format| {
            let Some(w) = weak.upgrade() else { return };
            let entries = state
                .lock()
                .map(|guard| guard.missing_tracks_entries.clone())
                .unwrap_or_default();
            if entries.is_empty() {
                w.set_lyrics_action_is_busy(false);
                w.set_lyrics_action_is_error(true);
                w.set_lyrics_action_sticky(true);
                w.set_lyrics_action_status("No missing tracks to export.".into());
                return;
            }
            let format = format.to_string();
            let (filter_name, extension) = match format.as_str() {
                "txt" => ("Text list", "txt"),
                "html" => ("HTML report", "html"),
                "json" => ("JSON data", "json"),
                _ => ("CSV spreadsheet", "csv"),
            };
            let date = current_date_string();
            let default_name = format!("missing-tracks-{date}.{extension}");
            let Some(destination) = rfd::FileDialog::new()
                .set_title("Export missing tracks")
                .set_file_name(&default_name)
                .add_filter(filter_name, &[extension])
                .save_file()
            else {
                return;
            };
            let content = match format.as_str() {
                "txt" => missing_tracks_txt(&entries, &date),
                "html" => missing_tracks_html(&entries, &date),
                "json" => missing_tracks_json(&entries, &date),
                _ => missing_tracks_csv(&entries),
            };
            match std::fs::write(&destination, content) {
                Ok(()) => {
                    crate::applog_info!(
                        "Exported {} missing track(s) to {}",
                        entries.len(),
                        destination.display()
                    );
                    w.set_lyrics_action_is_busy(false);
                    w.set_lyrics_action_is_error(false);
                    w.set_lyrics_action_sticky(false);
                    w.set_lyrics_action_status(
                        format!(
                            "Exported {} missing track(s) to {}",
                            entries.len(),
                            destination.display()
                        )
                        .into(),
                    );
                }
                Err(error) => {
                    crate::applog_error!("Could not export missing tracks: {error}");
                    w.set_lyrics_action_is_busy(false);
                    w.set_lyrics_action_is_error(true);
                    w.set_lyrics_action_sticky(true);
                    w.set_lyrics_action_status(format!("Export failed: {error}").into());
                }
            }
        });
    }
}

/// Which detail list (album / artist / browse) a row index refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DetailSource {
    Album,
    Artist,
    Browse,
}

pub(crate) fn detail_indices(state: &AppState, source: DetailSource) -> &Vec<usize> {
    match source {
        DetailSource::Album => &state.album_detail_tracks,
        DetailSource::Artist => &state.artist_detail_tracks,
        DetailSource::Browse => &state.browse_detail_tracks,
    }
}

pub(crate) fn detail_track_at(state: &AppState, source: DetailSource, row: usize) -> Option<Track> {
    detail_indices(state, source)
        .get(row)
        .and_then(|&idx| state.all_tracks.get(idx))
        .cloned()
}

/// Rebuild one detail list's rows from state (favorite flags included) and
/// publish them — used after a favorite flip on a detail row.
pub(crate) fn refresh_detail_rows(
    window: &MainWindow,
    state: &AppState,
    art_loader: &ArtLoader,
    source: DetailSource,
) {
    let indices = detail_indices(state, source).clone();
    let rows: Vec<TrackData> = indices
        .iter()
        .filter_map(|&i| state.all_tracks.get(i))
        .map(|t| {
            let mut data = track_to_ui_with_metadata(
                t,
                state.metadata.get(&t.audio_path),
                track_cover_now(t, art_loader),
            );
            data.is_favorite = state.favorite_paths.contains(&t.audio_path);
            data.play_count = state.play_counts.get(&t.audio_path).copied().unwrap_or(0) as i32;
            data.rating = state.ratings.get(&t.audio_path).copied().unwrap_or(0);
            data
        })
        .collect();
    match source {
        DetailSource::Album => window.set_album_tracks(ModelRc::new(VecModel::from(rows))),
        DetailSource::Artist => window.set_artist_tracks(ModelRc::new(VecModel::from(rows))),
        DetailSource::Browse => window.set_browse_tracks(ModelRc::new(VecModel::from(rows))),
    }
}

/// Append a path to the manual play queue (state + persisted DB), matching
/// the Tracks row action.
pub(crate) fn queue_track_path(app_state: &Arc<Mutex<AppState>>, path: &str) {
    if let Ok(mut s) = app_state.lock() {
        s.manual_queue.retain(|p| p != path);
        s.manual_queue.push(path.to_string());
    }
    let path = path.to_string();
    std::thread::spawn(move || {
        if let Ok(db) = open_database() {
            if let Err(error) = db.queue_push(&path) {
                crate::applog_warn!("Could not queue {path}: {error}");
            }
        }
    });
}

fn parse_int_or(text: &str, default: i32) -> i32 {
    text.trim().parse::<i32>().unwrap_or(default)
}

/// Wire the Browse tab (genre/year/decade), the smart-playlist dialog, and
/// the per-song actions shared by album/artist/browse detail rows
/// (favorite, queue, play-all). Play-per-row, tag and lyrics editing are
/// registered by playback.rs / tag_editor.rs / lyrics_editor.rs.
pub(crate) fn wire_browse_and_smart_views(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
) {
    // --- Browse: mode switch + group selection --------------------------
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        window.on_browse_mode_changed(move |mode| {
            let Some(w) = weak.upgrade() else { return };
            if let Ok(mut s) = state.lock() {
                s.browse_mode = mode.clamp(0, 2);
            }
            w.set_browse_mode(mode.clamp(0, 2));
            publish_browse_groups(&w, &state);
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let cache = Arc::clone(art_loader);
        window.on_select_browse_group(move |group_idx| {
            let Some(w) = weak.upgrade() else { return };
            let (rows, indices) = {
                let Ok(mut s) = state.lock() else { return };
                let Some(group) = s.browse_groups.get(group_idx as usize).cloned() else {
                    return;
                };
                s.browse_detail_tracks = group.track_indices.clone();
                let rows: Vec<TrackData> = group
                    .track_indices
                    .iter()
                    .filter_map(|&i| s.all_tracks.get(i))
                    .map(|t| {
                        let mut data = track_to_ui_with_metadata(
                            t,
                            s.metadata.get(&t.audio_path),
                            track_cover_now(t, &cache),
                        );
                        data.is_favorite = s.favorite_paths.contains(&t.audio_path);
                        data.play_count =
                            s.play_counts.get(&t.audio_path).copied().unwrap_or(0) as i32;
                        data
                    })
                    .collect();
                (rows, group.track_indices)
            };
            let _ = indices;
            cache.remember_album_detail_rows(&rows);
            w.set_browse_tracks(ModelRc::new(VecModel::from(rows)));
            w.set_selected_browse_group_index(group_idx);
        });
    }
    {
        // Browse detail: turn the open group into a smart playlist
        // (genre contains / exact year / decade, by mode) and jump to the
        // Tracks tab filtered by it.
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let cache = Arc::clone(art_loader);
        window.on_create_smart_from_browse(move || {
            let Some(w) = weak.upgrade() else { return };
            let selected = w.get_selected_browse_group_index();
            let (mode, group_name) = {
                let Ok(s) = state.lock() else { return };
                match s.browse_groups.get(selected.max(0) as usize) {
                    Some(group) => (s.browse_mode, group.name.clone()),
                    None => {
                        w.set_lyrics_action_is_busy(false);
                        w.set_lyrics_action_is_error(true);
                        w.set_lyrics_action_sticky(true);
                        w.set_lyrics_action_status("Select a genre, year or decade first.".into());
                        return;
                    }
                }
            };
            let mut rules = lyrics_core::SmartRules::default();
            match mode {
                1 => {
                    let year: i32 = group_name.parse().unwrap_or(0);
                    rules.year_from = year;
                    rules.year_to = year;
                }
                2 => {
                    rules.decade = group_name.trim_end_matches('s').parse().unwrap_or(0);
                }
                _ => {
                    rules.genre_contains = group_name.clone();
                }
            }
            let Ok(db) = open_database() else { return };
            let id = match db.create_smart_playlist(&group_name, &rules) {
                Ok(id) => id,
                Err(error) => {
                    w.set_lyrics_action_is_busy(false);
                    w.set_lyrics_action_is_error(true);
                    w.set_lyrics_action_sticky(true);
                    w.set_lyrics_action_status(
                        format!("Could not create smart playlist: {error}").into(),
                    );
                    return;
                }
            };
            let (rows, count) = {
                let Ok(s) = state.lock() else { return };
                let count = lyrics_core::evaluate_smart(
                    &s.all_tracks,
                    &s.metadata,
                    &s.favorite_paths,
                    &s.play_counts,
                    &s.ratings,
                    &rules,
                )
                .len();
                (
                    build_playlist_rows(
                        &db,
                        &s.all_tracks,
                        &s.metadata,
                        &s.favorite_paths,
                        &s.play_counts,
                        &s.ratings,
                    ),
                    count,
                )
            };
            w.set_playlists(ModelRc::new(VecModel::from(rows)));
            w.set_selected_playlist(-(id as i32));
            w.set_active_tab(0);
            apply_playlist_selection(&w, &state, &cache, -(id as i32));
            w.set_lyrics_action_is_busy(false);
            w.set_lyrics_action_is_error(false);
            w.set_lyrics_action_sticky(true);
            w.set_lyrics_action_status(
                format!(
                    "⚡ Smart playlist “{group_name}” — {count} track(s) ({})",
                    rules.describe()
                )
                .into(),
            );
        });
    }
    // --- Detail-row favorite / queue / play-all (album, artist, browse) -
    for (source, label) in [
        (DetailSource::Album, "album"),
        (DetailSource::Artist, "artist"),
        (DetailSource::Browse, "browse"),
    ] {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let cache = Arc::clone(art_loader);
        let toggle = move |row_idx: i32| {
            let Some(w) = weak.upgrade() else { return };
            let path = {
                let Ok(s) = state.lock() else { return };
                detail_track_at(&s, source, row_idx.max(0) as usize).map(|t| t.audio_path.clone())
            };
            if let Some(path) = path {
                apply_favorite_toggle(&w, &state, &cache, &path);
                if let Ok(s) = state.lock() {
                    refresh_detail_rows(&w, &s, &cache, source);
                }
            }
        };
        let weak2 = window.as_weak();
        let state2 = Arc::clone(app_state);
        let queue = move |row_idx: i32| {
            let path = {
                let Ok(s) = state2.lock() else { return };
                detail_track_at(&s, source, row_idx.max(0) as usize).map(|t| t.audio_path.clone())
            };
            if let (Some(w), Some(path)) = (weak2.upgrade(), path) {
                let _ = &w;
                queue_track_path(&state2, &path);
            }
        };
        let weak3 = window.as_weak();
        let state3 = Arc::clone(app_state);
        let cache3 = Arc::clone(art_loader);
        let rate = move |row_idx: i32, stars: i32| {
            let Some(w) = weak3.upgrade() else { return };
            let path = {
                let Ok(s) = state3.lock() else { return };
                detail_track_at(&s, source, row_idx.max(0) as usize).map(|t| t.audio_path.clone())
            };
            if let Some(path) = path {
                apply_rating(&w, &state3, &cache3, &path, stars);
                if let Ok(s) = state3.lock() {
                    refresh_detail_rows(&w, &s, &cache3, source);
                }
            }
        };
        match label {
            "album" => {
                window.on_toggle_favorite_album_track(toggle);
                window.on_queue_album_track(queue);
                window.on_set_album_track_rating(rate);
            }
            "artist" => {
                window.on_toggle_favorite_artist_track(toggle);
                window.on_queue_artist_track(queue);
                window.on_set_artist_track_rating(rate);
            }
            _ => {
                window.on_toggle_favorite_browse_track(toggle);
                window.on_queue_browse_track(queue);
                window.on_set_browse_track_rating(rate);
            }
        }
    }
    // Play-all handlers are registered in playback.rs next to the
    // per-row play handlers (they need the audio engine).
    // --- Smart playlist dialog ------------------------------------------
    {
        let weak = window.as_weak();
        window.on_new_smart_playlist(move || {
            let Some(w) = weak.upgrade() else { return };
            w.set_smart_status_message("".into());
            if let Ok(db) = open_database() {
                let existing: Vec<SmartPlaylistRow> = db
                    .list_smart_playlists()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|p| SmartPlaylistRow {
                        id: p.id as i32,
                        name: p.name.clone().into(),
                        summary: p.rules.describe().into(),
                    })
                    .collect();
                w.set_smart_existing(ModelRc::new(VecModel::from(existing)));
            }
            w.set_smart_dialog_open(true);
        });
    }
    {
        let weak = window.as_weak();
        window.on_close_smart_dialog(move || {
            if let Some(w) = weak.upgrade() {
                w.set_smart_dialog_open(false);
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let cache = Arc::clone(art_loader);
        window.on_create_smart_playlist(move || {
            let Some(w) = weak.upgrade() else { return };
            let name = w.get_smart_name().to_string();
            if name.trim().is_empty() {
                w.set_smart_status_message("Give the playlist a name first.".into());
                return;
            }
            let status = match w.get_smart_status_idx() {
                1 => "synced",
                2 => "plain",
                3 => "missing",
                4 => "suspicious",
                _ => "",
            };
            let rules = lyrics_core::SmartRules {
                genre_contains: w.get_smart_genre().to_string(),
                artist_contains: w.get_smart_artist().to_string(),
                album_contains: w.get_smart_album().to_string(),
                decade: parse_int_or(&w.get_smart_decade(), 0),
                year_from: parse_int_or(&w.get_smart_year_from(), 0),
                year_to: parse_int_or(&w.get_smart_year_to(), 0),
                min_bitrate_kbps: parse_int_or(&w.get_smart_min_bitrate(), 0).max(0) as u32,
                lossless_only: w.get_smart_lossless_only(),
                status: status.to_string(),
                favorites_only: w.get_smart_favorites_only(),
                word_only: w.get_smart_word_only(),
                max_plays: parse_int_or(&w.get_smart_max_plays(), -1),
                min_loudness_lufs: 0.0,
                min_rating: parse_int_or(&w.get_smart_min_rating(), 0).clamp(0, 5),
            };
            let db = match open_database() {
                Ok(db) => db,
                Err(e) => {
                    w.set_smart_status_message(format!("Could not open library: {e}").into());
                    return;
                }
            };
            match db.create_smart_playlist(name.trim(), &rules) {
                Ok(id) => {
                    w.set_smart_status_message(
                        format!("Created “⚡ {}” — {}", name.trim(), rules.describe()).into(),
                    );
                    let rows = {
                        let Ok(s) = state.lock() else { return };
                        build_playlist_rows(
                            &db,
                            &s.all_tracks,
                            &s.metadata,
                            &s.favorite_paths,
                            &s.play_counts,
                            &s.ratings,
                        )
                    };
                    w.set_playlists(ModelRc::new(VecModel::from(rows)));
                    w.set_smart_dialog_open(false);
                    w.set_selected_playlist(-(id as i32));
                    apply_playlist_selection(&w, &state, &cache, -(id as i32));
                }
                Err(e) => {
                    w.set_smart_status_message(format!("Could not create: {e}").into());
                }
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let art_loader = Arc::clone(art_loader);
        window.on_delete_smart_playlist(move |smart_id| {
            let Some(w) = weak.upgrade() else { return };
            let Ok(db) = open_database() else { return };
            if db.delete_smart_playlist(smart_id as i64).is_err() {
                return;
            }
            // Refresh the dialog list + menu; if the deleted list was the
            // active filter, fall back to the whole library.
            let existing: Vec<SmartPlaylistRow> = db
                .list_smart_playlists()
                .unwrap_or_default()
                .into_iter()
                .map(|p| SmartPlaylistRow {
                    id: p.id as i32,
                    name: p.name.clone().into(),
                    summary: p.rules.describe().into(),
                })
                .collect();
            w.set_smart_existing(ModelRc::new(VecModel::from(existing)));
            let rows = {
                let Ok(s) = state.lock() else { return };
                build_playlist_rows(
                    &db,
                    &s.all_tracks,
                    &s.metadata,
                    &s.favorite_paths,
                    &s.play_counts,
                    &s.ratings,
                )
            };
            w.set_playlists(ModelRc::new(VecModel::from(rows)));
            if w.get_selected_playlist() == -smart_id {
                w.set_selected_playlist(-1);
                if let Ok(mut s) = state.lock() {
                    s.playlist_filter = None;
                    s.playlist_paths.clear();
                    let (sort_mode, sort_ascending) = (s.sort_mode, s.sort_ascending);
                    s.rebuild_filter(
                        w.get_search_text().as_str(),
                        w.get_status_filter(),
                        sort_mode,
                        sort_ascending,
                    );
                    publish_filtered_tracks(&w, &s, &art_loader);
                }
            }
        });
    }
    {
        // Tracks health strip "Open Health" jumps to the Health tab.
        let weak = window.as_weak();
        window.on_open_health(move || {
            if let Some(w) = weak.upgrade() {
                w.set_active_tab(3);
            }
        });
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn summary_separates_flagged_lyrics_from_missing_ones() {
        let track = |status: LyricsStatus| Track {
            audio_path: String::new(),
            lrc_path: String::new(),
            artist: "A".into(),
            title: "T".into(),
            album: String::new(),
            duration_seconds: None,
            status,
            mtime: None,
            last_checked: None,
            suspicious_reason: None,
            lyrics_offset_ms: 0,
            audit_approved: false,
        };
        let tracks = vec![
            track(LyricsStatus::Synced),
            track(LyricsStatus::Suspicious),
            track(LyricsStatus::Suspicious),
            track(LyricsStatus::Missing),
        ];
        // Flagged lyrics are present, so they must not be reported as missing.
        assert_eq!(
            build_summary(&tracks),
            "4 tracks | 1 synced | 0 plain | 1 missing | 2 audit"
        );

        // No flagged tracks: the summary stays as short as it used to be.
        assert_eq!(
            build_summary(&[track(LyricsStatus::Missing)]),
            "1 tracks | 0 synced | 0 plain | 1 missing"
        );
    }

    #[test]
    fn audit_status_filter_matches_suspicious_tracks() {
        let track = |status: LyricsStatus| Track {
            audio_path: String::new(),
            lrc_path: String::new(),
            artist: "A".into(),
            title: "T".into(),
            album: String::new(),
            duration_seconds: None,
            status,
            mtime: None,
            last_checked: None,
            suspicious_reason: None,
            lyrics_offset_ms: 0,
            audit_approved: false,
        };
        let mut state = AppState::new();
        state.all_tracks = vec![
            track(LyricsStatus::Synced),
            track(LyricsStatus::Suspicious),
            track(LyricsStatus::Plain),
            track(LyricsStatus::Missing),
        ];

        state.rebuild_filter("", 4, 0, true);

        // Only the suspicious row survives the Audit filter.
        assert_eq!(state.filtered_tracks, vec![1]);
        assert_eq!(
            state.all_tracks[state.filtered_tracks[0]].status,
            LyricsStatus::Suspicious
        );
    }

    fn named_track(artist: &str, title: &str, album: &str) -> Track {
        Track {
            audio_path: format!("/{title}.mp3"),
            lrc_path: String::new(),
            artist: artist.into(),
            title: title.into(),
            album: album.into(),
            duration_seconds: None,
            status: LyricsStatus::Synced,
            mtime: None,
            last_checked: None,
            suspicious_reason: None,
            lyrics_offset_ms: 0,
            audit_approved: false,
        }
    }

    #[test]
    fn fuzzy_search_matches_typos_and_accents() {
        let mut state = AppState::new();
        state.all_tracks = vec![
            named_track("Arijit Singh", "Tum Hi Ho", "Aashiqui 2"),
            named_track("Beyoncé", "Halo", "I Am… Sasha Fierce"),
            named_track("Coldplay", "Yellow", "Parachutes"),
        ];

        // One-letter typo in the artist name still finds the track.
        state.rebuild_filter("arijit singm", 0, 0, true);
        assert_eq!(state.filtered_tracks, vec![0]);

        // Diacritics are stripped on both sides.
        state.rebuild_filter("beyonce halo", 0, 0, true);
        assert_eq!(state.filtered_tracks, vec![1]);

        // Plain substring search keeps working exactly as before.
        state.rebuild_filter("coldplay yel", 0, 0, true);
        assert_eq!(state.filtered_tracks, vec![2]);

        // Gibberish matches nothing.
        state.rebuild_filter("zzzzqqqq", 0, 0, true);
        assert!(state.filtered_tracks.is_empty());
    }

    #[test]
    fn favorites_and_recent_filters_select_their_sets() {
        let mut state = AppState::new();
        state.all_tracks = vec![
            named_track("A", "One", ""),
            named_track("B", "Two", ""),
            named_track("C", "Three", ""),
        ];
        state.favorite_paths.insert("/Two.mp3".to_string());
        note_track_played(&mut state, "/Three.mp3");
        note_track_played(&mut state, "/One.mp3");

        state.rebuild_filter("", 5, 0, true);
        assert_eq!(state.filtered_tracks, vec![1]);

        // Recent reads most-recent-first: One was played last.
        state.rebuild_filter("", 6, 0, true);
        assert_eq!(state.filtered_tracks, vec![0, 2]);

        // Replaying Three moves it to the front without duplicating it.
        note_track_played(&mut state, "/Three.mp3");
        state.rebuild_filter("", 6, 0, true);
        assert_eq!(state.filtered_tracks, vec![2, 0]);
    }

    #[test]
    fn duplicates_filter_groups_same_artist_and_title() {
        let mut state = AppState::new();
        let mut second = named_track("Cold Hart", "2 Am", "2 Am");
        second.audio_path = "/other/2am-live.mp3".to_string();
        let mut remaster = named_track("cold hart", "2 AM!", "2 Am (Remastered)");
        remaster.audio_path = "/other/2am-remaster.mp3".to_string();
        state.all_tracks = vec![
            named_track("Cold Hart", "2 Am", "2 Am"),
            second,
            remaster,
            named_track("Aimer", "Afterlife", "2016 - 2018"),
        ];

        state.rebuild_filter("", 7, 0, true);
        // All three copies of the same normalized artist+title group
        // together; the unique track is excluded.
        assert_eq!(state.filtered_tracks, vec![0, 1, 2]);

        // Other filters are unaffected.
        state.rebuild_filter("", 0, 0, true);
        assert_eq!(state.filtered_tracks.len(), 4);
    }

    #[test]
    fn format_time_formats_correctly() {
        assert_eq!(format_time(0.0), "0:00");
        assert_eq!(format_time(65.0), "1:05");
        assert_eq!(format_time(3661.0), "61:01");
    }

    #[test]
    fn relative_time_buckets_are_bounded() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        assert_eq!(format_relative_time(now), "just now");
        assert_eq!(format_relative_time(now - 300), "5m ago");
        assert_eq!(format_relative_time(now - 7200), "2h ago");
        assert_eq!(format_relative_time(now - 90_000), "Yesterday");
        assert_eq!(format_relative_time(now - 400_000), "4d ago");
        // Future timestamps clamp instead of going negative.
        assert_eq!(format_relative_time(now + 3600), "just now");
    }

    #[test]
    fn album_grid_rows_cover_every_album() {
        for count in [0usize, 1, 4, 5, 6, 12, 118] {
            let rows = album_rows(count);
            assert!(
                rows.len() * ALBUM_GRID_COLUMNS >= count,
                "{count} albums need at least {} rows, got {}",
                count.div_ceil(ALBUM_GRID_COLUMNS),
                rows.len()
            );
        }
        assert!(album_rows(0).is_empty());
        assert_eq!(album_rows(ALBUM_GRID_COLUMNS).len(), 1);
    }

    #[test]
    fn build_album_data_groups_correctly() {
        let tracks = vec![
            Track {
                audio_path: "a.mp3".into(),
                lrc_path: "a.lrc".into(),
                artist: "A".into(),
                title: "T1".into(),
                album: "Album1".into(),
                duration_seconds: Some(100.0),
                status: LyricsStatus::Synced,
                mtime: None,
                last_checked: None,
                suspicious_reason: None,
                lyrics_offset_ms: 0,
                audit_approved: false,
            },
            Track {
                audio_path: "b.mp3".into(),
                lrc_path: "b.lrc".into(),
                artist: "A".into(),
                title: "T2".into(),
                album: "Album1".into(),
                duration_seconds: Some(200.0),
                status: LyricsStatus::Missing,
                mtime: None,
                last_checked: None,
                suspicious_reason: None,
                lyrics_offset_ms: 0,
                audit_approved: false,
            },
        ];
        let loader = ArtLoader::new();
        let albums = build_album_data(&tracks, &loader);
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].track_count, 2);
        assert_eq!(albums[0].synced_count, 1);
        assert!(!albums[0].has_cover);
    }

    #[test]
    fn build_artist_data_groups_correctly() {
        let tracks = vec![Track {
            audio_path: "a.mp3".into(),
            lrc_path: "a.lrc".into(),
            artist: "The Beatles".into(),
            title: "T1".into(),
            album: "Abbey Road".into(),
            duration_seconds: Some(180.0),
            status: LyricsStatus::Synced,
            mtime: None,
            last_checked: None,
            suspicious_reason: None,
            lyrics_offset_ms: 0,
            audit_approved: false,
        }];
        let artists = build_artist_data(&tracks);
        assert_eq!(artists.len(), 1);
        assert_eq!(artists[0].name, "The Beatles");
        assert_eq!(artists[0].track_count, 1);
        assert_eq!(artists[0].album_count, 1);
    }

    #[test]
    fn percent_encode_query_escapes_search_terms() {
        assert_eq!(percent_encode_query("2 Am"), "2+Am");
        assert_eq!(percent_encode_query("AC/DC & Co"), "AC%2FDC+%26+Co");
        assert_eq!(percent_encode_query("café"), "caf%C3%A9");
    }

    #[test]
    fn missing_tracks_rows_lists_missing_then_matched() {
        let release = lyrics_core::MusicBrainzRelease {
            summary: lyrics_core::MusicBrainzReleaseSummary {
                id: "rel-1".to_string(),
                title: "Example Album".to_string(),
                artist: "Example Artist".to_string(),
                ..Default::default()
            },
            tracks: vec![
                lyrics_core::MusicBrainzReleaseTrack {
                    disc_number: 1,
                    disc_total: 1,
                    position: 1,
                    number: "1".to_string(),
                    title: "First Song".to_string(),
                    artist: "Example Artist".to_string(),
                    ..Default::default()
                },
                lyrics_core::MusicBrainzReleaseTrack {
                    disc_number: 1,
                    disc_total: 1,
                    position: 2,
                    number: "2".to_string(),
                    title: "Second Song".to_string(),
                    artist: "Example Artist".to_string(),
                    ..Default::default()
                },
            ],
        };
        let locals = vec![lyrics_core::MusicBrainzReleaseLocalTrack {
            path: "/music/01 - First Song.mp3".to_string(),
            title: "First Song".to_string(),
            artist: "Example Artist".to_string(),
            album: "Example Album".to_string(),
            duration_secs: Some(200.0),
            track_number: Some(1),
            disc_number: Some(1),
            ..Default::default()
        }];
        let (rows, queries, missing_count) = missing_tracks_rows(&release, &locals);
        assert_eq!(missing_count, 1);
        assert_eq!(rows[0].title.as_str(), "2 · Second Song");
        assert_eq!(queries[0], "Second Song Example Artist");
        assert!(rows
            .iter()
            .any(|row| row.title.as_str() == "Matched local tracks (1)"));
        assert!(rows.iter().any(|row| row.title.as_str() == "✓ First Song"));
        assert_eq!(queries.len(), rows.len());
        assert_eq!(queries[1], "");
    }

    #[test]
    fn fallback_summary_requires_matching_title_and_artist() {
        let summary = |title: &str, artist: &str| lyrics_core::MusicBrainzReleaseSummary {
            title: title.to_string(),
            artist: artist.to_string(),
            ..Default::default()
        };
        assert!(fallback_summary_is_relevant(
            &summary(
                "Boss Your Life Up Gang (Explicit)",
                "Boss Your Life Up Gang"
            ),
            "boss your life up gang",
            "boss your life up gang",
        ));
        assert!(fallback_summary_is_relevant(
            &summary("Avoid (Explicit)", "Wicca Phase Springs Eternal"),
            "lil peep, wicca phase springs eternal, døves",
            "avoid",
        ));
        assert!(!fallback_summary_is_relevant(
            &summary("anxious", "Kenobi"),
            "cold hart",
            "anxious",
        ));
        assert!(!fallback_summary_is_relevant(
            &summary("Bhalu Lagadu Bhanuli", "Rawmats"),
            "lil norzza",
            "bye bhannu la",
        ));
        assert!(!fallback_summary_is_relevant(
            &summary("What Makes A Man EP", "Westlife"),
            "ghostemane",
            "dæmon ep",
        ));
        assert!(!fallback_summary_is_relevant(
            &summary("2 AM", "Karan Aujla"),
            "cold hart",
            "2 am",
        ));
    }

    #[test]
    fn catalog_health_disables_after_consecutive_failures_and_recovers_on_success() {
        let mut health = CatalogHealth::new();
        assert!(health.allows("JioSaavn"));
        health.record("JioSaavn", false);
        health.record("JioSaavn", false);
        assert!(health.allows("JioSaavn"));
        health.record("JioSaavn", true);
        health.record("JioSaavn", false);
        health.record("JioSaavn", false);
        health.record("JioSaavn", false);
        assert!(health.allows("JioSaavn"));
        health.record("JioSaavn", false);
        assert!(!health.allows("JioSaavn"));
        assert_eq!(health.take_newly_disabled(), vec!["JioSaavn"]);
        assert!(health.take_newly_disabled().is_empty());
        assert!(health.allows("Deezer"));
    }

    fn sample_missing_entries() -> Vec<MissingTrackEntry> {
        vec![
            MissingTrackEntry {
                album: "After Hours".into(),
                album_artist: "The Weeknd".into(),
                title: "Alone Again".into(),
                display_title: "01 · Alone Again".into(),
                detail: "Disc 1 · 4:12 · The Weeknd".into(),
                catalog: "Deezer".into(),
                search_query: "Alone Again The Weeknd".into(),
            },
            MissingTrackEntry {
                album: "After Hours".into(),
                album_artist: "The Weeknd".into(),
                title: "Too, \"Late\"".into(),
                display_title: "02 · Too, \"Late\"".into(),
                detail: "Disc 1 · 3:59 · The Weeknd".into(),
                catalog: "Deezer".into(),
                search_query: "Too, \"Late\" The Weeknd".into(),
            },
            MissingTrackEntry {
                album: "Discovery".into(),
                album_artist: "Daft Punk".into(),
                title: "One More Time".into(),
                display_title: "01 · One More Time".into(),
                detail: "Disc 1 · 5:20 · Daft Punk".into(),
                catalog: "MusicBrainz".into(),
                search_query: "One More Time Daft Punk".into(),
            },
        ]
    }

    #[test]
    fn missing_tracks_csv_escapes_fields_and_includes_search_url() {
        let csv = missing_tracks_csv(&sample_missing_entries());
        let mut lines = csv.lines();
        assert_eq!(
            lines.next(),
            Some("Album,Album Artist,Track,Title,Detail,Catalog,Search Query,YouTube Search URL")
        );
        let first = lines.next().unwrap();
        assert!(first.starts_with("After Hours,The Weeknd,01 · Alone Again,Alone Again,"));
        assert!(
            first.ends_with("https://www.youtube.com/results?search_query=Alone+Again+The+Weeknd")
        );
        let second = lines.next().unwrap();
        assert!(second.contains("\"02 · Too, \"\"Late\"\"\""));
        assert!(second.contains("\"Too, \"\"Late\"\" The Weeknd\""));
        assert_eq!(lines.count(), 1);
    }

    #[test]
    fn missing_tracks_txt_groups_albums_and_lists_search_terms() {
        let txt = missing_tracks_txt(&sample_missing_entries(), "2026-12-26");
        assert!(txt.starts_with("Missing tracks\nExported: 2026-12-26 "));
        assert!(txt.contains("2 album(s) · 3 missing song(s)"));
        assert!(txt.contains("\nAfter Hours — The Weeknd (2 missing, Deezer)\n"));
        assert!(txt.contains("\nDiscovery — Daft Punk (1 missing, MusicBrainz)\n"));
        assert!(
            txt.contains("https://www.youtube.com/results?search_query=One+More+Time+Daft+Punk")
        );
        assert!(txt.contains("\nSearch list (Artist - Title)\n"));
        assert!(txt.contains("The Weeknd - Alone Again\n"));
        assert!(txt.contains("Daft Punk - One More Time\n"));
    }

    #[test]
    fn missing_tracks_html_escapes_markup_and_links_search() {
        let html = missing_tracks_html(&sample_missing_entries(), "2026-12-26");
        assert!(html.contains("<title>Missing tracks — 2026-12-26</title>"));
        assert!(html.contains("2 album(s) · 3 missing song(s)"));
        assert!(html.contains("02 · Too, &quot;Late&quot;"));
        assert!(html.contains(
            "href=\"https://www.youtube.com/results?search_query=One+More+Time+Daft+Punk\""
        ));
        assert!(!html.contains("Too, \"Late\""));
    }

    #[test]
    fn missing_tracks_json_has_tracks_and_urls() {
        let json = missing_tracks_json(&sample_missing_entries(), "2026-12-26");
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["albums"], 2);
        assert_eq!(value["total_missing"], 3);
        let tracks = value["tracks"].as_array().unwrap();
        assert_eq!(tracks.len(), 3);
        assert_eq!(tracks[0]["title"], "Alone Again");
        assert_eq!(tracks[0]["catalog"], "Deezer");
        assert_eq!(
            tracks[2]["youtube_url"],
            "https://www.youtube.com/results?search_query=One+More+Time+Daft+Punk"
        );
    }
}
