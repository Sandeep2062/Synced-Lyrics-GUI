pub mod album_sources;
pub mod art;
pub mod audio;
pub mod audio_source;
pub mod autosync;
pub mod bundle;
pub mod config;
pub mod db;
pub mod diff;
pub mod download;
pub mod fs;
pub mod golden;
pub mod health;
pub mod history_center;
pub mod identify;
pub mod insights;
pub mod loudness;
pub mod lrc;
pub mod matching;
pub mod model;
pub mod online_playlist;
pub mod organizer;
pub mod panic_hook;
pub mod playlist;
pub mod providers;
pub mod rate_limiter;
pub mod scanner;
pub mod smart;
pub mod tag_health;
pub mod tags;
pub mod translation;

pub use album_sources::{
    active_album_source_labels, active_cover_sources, cover_source_label, fetch_album_release,
    fetch_album_release_with_credentials, fetch_cover_art_sources, fetch_cover_candidates_keyless,
    fetch_deezer_album, fetch_discogs_album, fetch_genius_album, fetch_itunes_album,
    fetch_jiosaavn_album, fetch_lastfm_album, fetch_musixmatch_album, fetch_qq_album,
    fetch_spotify_album, release_source_label, search_deezer_albums, search_discogs_albums,
    search_genius_albums, search_itunes_albums, search_jiosaavn_albums, search_lastfm_albums,
    search_musixmatch_albums, search_qq_albums, search_spotify_albums,
    validate_album_source_credentials, AlbumSourceCheck, AlbumSourceCredentials, CoverFetchResult,
    CoverSourceAttempt,
};
pub use art::{
    artwork_stamp, clear_folder_art_cache, extract_cover_art, extract_cover_art_with_fallback,
    folder_art_fingerprint, folder_cover_art, folder_cover_thumbnail, thumbnail_jpeg, ArtCache,
    ThumbnailStore, THUMBNAIL_MAX_PX,
};
pub use audio::{AudioEngine, WaveformStore};
pub use autosync::{
    align_plain_lines, auto_sync_lines, auto_sync_plain_lyrics, fit_affine_transfer,
    plain_lines_from_text, render_synced_lrc, AutoSyncResult,
};
pub use bundle::{read_tar, safe_arcname, write_tar};
pub use config::{
    app_data_dir, app_log_path, library_db_path, load_settings, panic_log_path, save_settings,
    AppSettings, ConfigError,
};
pub use db::{
    BatchJobItemDraft, BatchJobItemRecord, BatchJobRecord, DuplicateGroup, DuplicateResolution,
    FingerprintRecord, HistoryEntry, LibraryDb, PlaylistInfo, RepositoryError, SmartPlaylistInfo,
    TrackMetadata,
};
pub use diff::{compute_line_diff, generate_unified_diff, DiffLine, DiffLineType};
pub use download::{
    collect_all_candidates, collect_all_candidates_with_events,
    collect_all_candidates_with_preference, download_track, download_track_dry_run,
    download_track_with_options, provider_cooldown_summary, provider_quota_snapshots,
    DownloadError, DownloadEvent, DownloadOptions, DownloadOutcome, ProviderQuotaSnapshot,
    ScoredCandidate,
};
pub use fs::{
    archive_lyrics_version, backup_lyrics_file, list_lyrics_versions, lyrics_version_dir,
    restore_lyrics_version, write_atomic, write_atomic_with_backup, write_atomic_with_version,
    FileStoreError, LyricsVersion,
};
pub use golden::{
    build_golden_set, evaluate_golden_set, format_evaluation_report, GoldenCategory,
    GoldenEvaluationReport, GoldenThresholds, GoldenTrack, MetricScore,
};
pub use health::{
    apply_offset_to_lrc, categorize_track_issue, compute_health_summary, parse_offset_from_reason,
    HealthCategory, HealthIssue, HealthStats,
};
pub use history_center::{list_operations, restore_operation, OperationKind, OperationRecord};
pub use identify::{
    apply_tag_suggestion, clear_embedded_lyrics, embed_lyrics_in_audio_tags, identify_track,
    identify_via_lrclib_search, match_filename_against_tags, parse_filename,
    rank_lrclib_candidates, track_needs_identification, FilenamePattern, IdentificationSuggestion,
    ParsedFilename, TagWriteError,
};
pub use insights::{
    busiest_day, compute_insights, daily_play_counts, InsightRank, ListeningInsights,
};
pub use loudness::{
    measure_album_loudness, measure_loudness, measure_loudness_detailed, LoudnessMeasurement,
};
pub use lrc::{
    apply_offset_tag, audit_lrc, find_active_line_index, find_active_word_index, has_word_timings,
    is_synced, parse_lines, parse_metadata, parse_timestamps, qrc_to_enhanced_lrc,
    rewrite_timestamps_with_offset, titles_match, ttml_to_enhanced_lrc, LrcAuditReport, LrcIssue,
    LrcLine, LrcMetadata, LrcWord,
};
pub use matching::{
    clean_title, normalize_title, score_candidate, score_duration, similarity, Candidate,
    MatchScore,
};
pub use model::{DownloadMode, LyricsStatus, Track};
pub use online_playlist::{
    match_online_playlist, parse_online_playlist, OnlinePlaylistEntry, OnlinePlaylistMatch,
};
pub use organizer::{
    apply_organize_plan, load_media_server_inputs, media_server_report, plan_organize,
    render_path_template, MediaServerInput, MediaServerIssue, MediaServerReport, OrganizeItem,
    OrganizePlanItem,
};
pub use panic_hook::{log_panic_to_dir, setup_panic_hook};
pub use playlist::{parse_m3u, write_m3u};
pub use providers::amll::AmllProvider;
pub use providers::betterlyrics::BetterLyricsProvider;
pub use providers::genius::GeniusProvider;
pub use providers::lrclib::LrclibProvider;
pub use providers::lrcmux::LrcmuxProvider;
pub use providers::megalobiz::MegalobizProvider;
pub use providers::musixmatch::MusixmatchProvider;
pub use providers::netease::NeteaseProvider;
pub use providers::qqmusic::QqMusicProvider;
pub use providers::unison::UnisonProvider;
pub use providers::{LyricsProvider, ProviderError, ProviderLyrics, ProviderName};
pub use rate_limiter::{
    AdaptiveRateLimiter, PersistedQuotaState, QuotaStatus, RateLimitConfig, WaitOutcome,
};
pub use scanner::{
    collect_audio_paths, embedded_lyrics, scan_audio_paths_incremental,
    scan_audio_paths_incremental_with_backfill, scan_directory, scan_directory_incremental,
    scan_directory_incremental_with_backfill, scan_directory_incremental_with_progress,
    IncrementalScanResult, ScanError, ScanSummary,
};
pub use smart::{evaluate_smart, radio_candidates, track_matches_smart, SmartRules};
pub use tag_health::{
    apply_tag_health_patch, audit_tag_health, load_tag_health_inputs, TagHealthCategory,
    TagHealthInput, TagHealthIssue, TagHealthStats,
};
pub use tags::{
    apply_tag_patch, clear_musicbrainz_cache, content_duplicate_groups, cover_info_for_bytes,
    create_tag_snapshot, delete_rename_undo, delete_tag_snapshot, embed_sidecar_lyrics,
    embedded_lyrics_info, embedded_lyrics_preview, extract_embedded_lyrics_to_sidecar,
    fetch_cover_art, fetch_cover_candidates, fetch_discogs_cover_art, fetch_musicbrainz_release,
    filename_tag_patch, fingerprint_similarity, fingerprint_with_fpcalc, folder_cover_candidate,
    format_bpm, format_number_pair, format_size, latest_rename_undo, latest_tag_snapshot,
    load_rename_undo, load_tag_snapshot, lookup_acoustid, lookup_musicbrainz_match,
    missing_release_tracks, musicbrainz_release_tag_patch, optimize_cover_bytes,
    optimize_embedded_cover, parse_number_pair, parse_year, plan_batch_rename,
    plan_musicbrainz_release, prune_tag_snapshots, rank_musicbrainz_releases, read_cover_bytes,
    read_cover_image, read_replay_gain, read_tags, rename_audio_file, render_filename_template,
    replace_embedded_cover, restore_tag_snapshot, save_rename_undo, score_musicbrainz_release,
    search_musicbrainz_releases, snapshot_dirs, sniff_image_mime, tag_export_rows, tags_to_csv,
    tags_to_json, write_replay_gain, write_tags, write_tags_patch, AcoustIdMatch, AudioTags,
    BatchRenameItem, ContentDuplicateGroup, CoverAction, CoverCandidate, CoverInfo, DiscogsMatch,
    EmbeddedLyricsInfo, MissingReleaseTrack, MusicBrainzMatch, MusicBrainzRelease,
    MusicBrainzReleaseLocalTrack, MusicBrainzReleaseMatch, MusicBrainzReleaseSummary,
    MusicBrainzReleaseTrack, RenameUndoEntry, ReplayGainValues, TagExportRow, TagPatch,
    TagSnapshot, TagSnapshotEntry,
};
pub use translation::{
    align_translations, aligned_plain_text, aligned_plain_text_for_lang, load_translation_lines,
    load_translation_lines_for_lang, translate_lines, translation_candidates,
    translation_candidates_for_lang, translation_sidecar_path, translation_sidecar_path_for_lang,
    write_translation_sidecar, write_translation_sidecar_for_lang,
};

/// Helper trait to acquire a `Mutex` guard, recovering the data even if the mutex
/// was poisoned by a panicked thread.
pub trait MutexExt<T> {
    fn lock_ignore_poison(&self) -> std::sync::MutexGuard<'_, T>;
}

impl<T> MutexExt<T> for std::sync::Mutex<T> {
    fn lock_ignore_poison(&self) -> std::sync::MutexGuard<'_, T> {
        match self.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

/// Standalone helper function to lock a mutex and recover if poisoned.
pub fn lock_ignore_poison<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::thread;

    #[test]
    fn test_mutex_poison_recovery() {
        let lock = Arc::new(Mutex::new(42));
        let lock_clone = Arc::clone(&lock);

        // Spawn a thread that acquires the lock and panics, poisoning the mutex
        let handle = thread::spawn(move || {
            let mut guard = lock_clone.lock().unwrap();
            *guard = 99;
            panic!("deliberate panic to poison mutex");
        });
        assert!(handle.join().is_err(), "Worker thread must have panicked");

        // Calling standard lock().is_err() verifies the mutex is indeed poisoned
        assert!(lock.lock().is_err(), "Mutex must be poisoned");

        // Trait method lock_ignore_poison recovers smoothly
        {
            let mut guard = lock.lock_ignore_poison();
            assert_eq!(*guard, 99);
            *guard = 100;
        }

        // Standalone helper function also recovers smoothly
        {
            let guard = lock_ignore_poison(&lock);
            assert_eq!(*guard, 100);
        }
    }
}
