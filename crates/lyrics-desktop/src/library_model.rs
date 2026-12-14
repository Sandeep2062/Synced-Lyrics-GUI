use crate::art_loader::{
    album_cover_image, album_cover_image_now, art_stamp, cover_for, index_library_art,
    track_art_key, track_cover, track_cover_now, ArtLoader,
};
use crate::{AlbumData, ArtistData, MainWindow, TrackData};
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
            playlist_filter: None,
            playlist_paths: HashSet::new(),
            manual_queue: Vec::new(),
            selected_paths: HashSet::new(),
            selection_anchor_path: None,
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
    let playlists = db.list_playlists().unwrap_or_default();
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
        state.manual_queue = manual_queue;
        if let Some(playlist_id) = state.playlist_filter {
            state.playlist_paths = db
                .playlist_tracks(playlist_id)
                .unwrap_or_default()
                .into_iter()
                .collect();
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
    window.set_playlists(ModelRc::new(VecModel::from(
        playlists
            .into_iter()
            .map(|p| crate::PlaylistData {
                id: p.id as i32,
                name: p.name.into(),
                track_count: p.track_count as i32,
            })
            .collect::<Vec<_>>(),
    )));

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

    let db_path = path.to_string();
    std::thread::spawn(move || {
        if let Ok(db) = open_database() {
            let _ = db.set_favorite(&db_path, favorite);
        }
    });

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
            let paths: HashSet<String> = if playlist_id > 0 {
                open_database()
                    .and_then(|db| {
                        db.playlist_tracks(playlist_id as i64)
                            .map_err(|e| e.to_string())
                    })
                    .unwrap_or_default()
                    .into_iter()
                    .collect()
            } else {
                HashSet::new()
            };
            if let (Some(w), Ok(mut s)) = (weak.upgrade(), state.lock()) {
                s.playlist_filter = (playlist_id > 0).then_some(playlist_id as i64);
                s.playlist_paths = paths;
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
            if let Ok(playlists) = db.list_playlists() {
                w.set_playlists(ModelRc::new(VecModel::from(
                    playlists
                        .into_iter()
                        .map(|p| crate::PlaylistData {
                            id: p.id as i32,
                            name: p.name.into(),
                            track_count: p.track_count as i32,
                        })
                        .collect::<Vec<_>>(),
                )));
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
                        track_to_ui_with_metadata(
                            t,
                            s.metadata.get(&t.audio_path),
                            track_cover_now(t, &cache),
                        )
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
                        track_to_ui_with_metadata(
                            t,
                            s.metadata.get(&t.audio_path),
                            track_cover_now(t, &cache),
                        )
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
}
