//! Headless integration tests for Slint desktop callbacks and handlers.
//!
//! Covers:
//! - Settings persistence (`save-settings`)
//! - Directory management (`manage-directories`, `remove-directory`, `close-directories`)
//! - Incremental scan & refresh (`refresh`)
//! - Playback seek, volume, transport controls (`volume-changed`, `seek`, `seek-to-line`, `play-pause`)
//! - Play queue interaction (`play-queue-track`)
//! - Per-track lyrics offset adjustment & fixes (`adjust-lyrics-offset`, `set-lyrics-offset`, `write-lyrics-offset-to-file`, `fix-offset-tag`, `fix-offset-rewrite`)
//! - Single track download & lyrics replacement (`fetch-track`, `replace-lyrics`)
//! - Batch download lifecycle (`download-all`, `batch-start-mode`, `batch-pause-resume`, `batch-stop`)
//! - Health audit, diff preview, and apply safe fixes (`health-fix-all-safe`, `health-preview-single-issue`, `health-apply-fixes`)
//! - Approving lyrics (`health-mark-track-good`, `mark-current-lyrics-good`)
//! - Deleting lyrics (`delete-track-lyrics`, `health-delete-lyrics-by-path`, `delete-current-lyrics`)
//! - Track identification & tag suggestions (`identify-track`, `accept-current-identification`, `ignore-current-identification`)
//! - Lyrics editor plain/synced editing, mode conversion, and saving (`editor-*`)

use crate::art_loader::ArtLoader;
use crate::downloads::ActiveBatchJob;
use crate::library_model::{load_library_into_ui, open_database, AppState};
use crate::playback::{wire_playback, RodioAudioEngine, WaveformCacheMap};
use crate::MainWindow;
use lyrics_core::{LrcLine, LrcWord, LyricsStatus, Track};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

static TEST_MUTEX: Mutex<()> = Mutex::new(());

/// Minimal 16-bit PCM WAV writer so audio files can be generated without fixtures.
fn write_test_wav(path: &Path, sample_rate: u32, channels: u16, seconds: f32) {
    let frames = (sample_rate as f32 * seconds) as u32;
    let bits = 16u16;
    let block_align = channels * bits / 8;
    let data_len = frames * block_align as u32;
    let mut bytes = Vec::with_capacity(44 + data_len as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM
    bytes.extend_from_slice(&channels.to_le_bytes());
    bytes.extend_from_slice(&sample_rate.to_le_bytes());
    bytes.extend_from_slice(&(sample_rate * block_align as u32).to_le_bytes());
    bytes.extend_from_slice(&block_align.to_le_bytes());
    bytes.extend_from_slice(&bits.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    for frame in 0..frames {
        let value = if (frame / 10) % 2 == 0 {
            12_000i16
        } else {
            -12_000
        };
        for _ in 0..channels {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
    }
    std::fs::write(path, bytes).expect("write wav fixture");
}

#[allow(dead_code)]
struct TestHarness {
    temp_dir: PathBuf,
    window: MainWindow,
    app_state: Arc<Mutex<AppState>>,
    audio: Arc<Mutex<RodioAudioEngine>>,
    lyric_state: Arc<Mutex<Vec<LrcLine>>>,
    art_loader: Arc<ArtLoader>,
    waveform_cache: WaveformCacheMap,
    batch_job_control: Arc<Mutex<Option<ActiveBatchJob>>>,
    health_job_control: Arc<Mutex<Option<ActiveBatchJob>>>,
    _chooser_timer: slint::Timer,
    _editor_timer: slint::Timer,
    _tag_editor_timer: slint::Timer,
}

impl TestHarness {
    fn new(test_name: &str) -> Self {
        let temp_dir = std::env::temp_dir().join(format!("synced-lyrics-headless-{}", test_name));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).expect("create temp dir");

        std::env::set_var("SYNCED_LYRICS_DATA_DIR", &temp_dir);

        crate::ui_snapshot::ensure_test_platform();

        let window = MainWindow::new().expect("create MainWindow");
        #[allow(clippy::arc_with_non_send_sync)]
        let audio = Arc::new(Mutex::new(RodioAudioEngine::new()));
        let lyric_state = Arc::new(Mutex::new(Vec::<LrcLine>::new()));
        let app_state = Arc::new(Mutex::new(AppState::new()));
        let art_loader = Arc::new(ArtLoader::new());
        let waveform_cache: WaveformCacheMap = Arc::new(Mutex::new(HashMap::new()));
        let batch_job_control: Arc<Mutex<Option<ActiveBatchJob>>> = Arc::new(Mutex::new(None));
        let health_job_control: Arc<Mutex<Option<ActiveBatchJob>>> = Arc::new(Mutex::new(None));

        // Wire all application components exactly like main.rs
        let _ = wire_playback(
            &window,
            &app_state,
            &audio,
            &lyric_state,
            &art_loader,
            &waveform_cache,
        );
        crate::scan_wiring::wire_scan_and_directories(&window, &app_state, &art_loader);
        crate::downloads::wire_downloads(
            &window,
            &app_state,
            &audio,
            &art_loader,
            &batch_job_control,
            &lyric_state,
        );
        crate::health_wiring::wire_health_audit(
            &window,
            &app_state,
            &art_loader,
            &health_job_control,
            &audio,
            &lyric_state,
            &waveform_cache,
        );
        crate::library_model::wire_search_and_filters(&window, &app_state, &art_loader);
        crate::library_model::wire_favorites(&window, &app_state, &art_loader);
        crate::library_model::wire_ratings(&window, &app_state, &art_loader);
        crate::lyrics_sync::wire_lyrics_sync(
            &window,
            &app_state,
            &audio,
            &lyric_state,
            &art_loader,
            &waveform_cache,
        );
        let chooser_timer =
            crate::lyrics_chooser::wire_lyrics_chooser(&window, &app_state, &audio, &art_loader);
        let editor_timer = crate::lyrics_editor::wire_lyrics_editor(
            &window,
            &app_state,
            &audio,
            &art_loader,
            &lyric_state,
        );
        crate::library_model::wire_album_and_artist_views(&window, &app_state, &art_loader);
        crate::library_model::wire_browse_and_smart_views(&window, &app_state, &art_loader);
        let tag_editor_timer =
            crate::tag_editor::wire_tag_editor(&window, &app_state, &audio, &art_loader);
        crate::settings_wiring::wire_settings_and_updates(&window);

        Self {
            temp_dir,
            window,
            app_state,
            audio,
            lyric_state,
            art_loader,
            waveform_cache,
            batch_job_control,
            health_job_control,
            _chooser_timer: chooser_timer,
            _editor_timer: editor_timer,
            _tag_editor_timer: tag_editor_timer,
        }
    }
}

impl Drop for TestHarness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.temp_dir);
    }
}

fn drain_until<F>(window: &MainWindow, timeout: Duration, mut predicate: F)
where
    F: FnMut(&MainWindow) -> bool,
{
    let start = std::time::Instant::now();
    while start.elapsed() < timeout {
        crate::ui_snapshot::settle(30);
        if predicate(window) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("drain_until timed out after {:?}", timeout);
}

fn press_key(window: &MainWindow, key: impl Into<slint::SharedString>) {
    window
        .window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: key.into() });
}

/// Click a point in the window with a real press/release pair.
fn click_at(window: &MainWindow, x: f32, y: f32) {
    let position = slint::LogicalPosition { x, y };
    for event in [
        slint::platform::WindowEvent::PointerPressed {
            position,
            button: slint::platform::PointerEventButton::Left,
        },
        slint::platform::WindowEvent::PointerReleased {
            position,
            button: slint::platform::PointerEventButton::Left,
        },
    ] {
        window.window().dispatch_event(event);
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn test_all_headless_features() {
    let _guard = TEST_MUTEX.lock().unwrap();

    eprintln!("Running stable lyric typography assertions...");
    crate::ui_snapshot::assert_stable_lyric_typography();

    eprintln!("Running test_settings_persistence...");
    run_test_settings_persistence();

    eprintln!("Running test_directory_management_and_remove...");
    run_test_directory_management_and_remove();

    eprintln!("Running test_scan_and_refresh_incremental...");
    run_test_scan_and_refresh_incremental();

    eprintln!("Running test_offset_adjustment_and_file_rewrite...");
    run_test_offset_adjustment_and_file_rewrite();

    eprintln!("Running test_batch_download_modal_lifecycle...");
    run_test_batch_download_modal_lifecycle();

    // Live provider traffic is opt-in: CI must stay deterministic and offline.
    if std::env::var("SLG_LIVE").as_deref() == Ok("1") {
        eprintln!("Running test_coldhart_live_batch...");
        run_test_coldhart_live_batch();
    } else {
        eprintln!("Skipping test_coldhart_live_batch (set SLG_LIVE=1 to run)");
    }

    eprintln!("Running test_health_preview_and_apply_safe_fixes...");
    run_test_health_preview_and_apply_safe_fixes();

    eprintln!("Running test_mark_lyrics_good_clears_suspicion...");
    run_test_mark_lyrics_good_clears_suspicion();

    eprintln!("Running test_track_identification_accept_and_ignore...");
    run_test_track_identification_accept_and_ignore();

    eprintln!("Running test_playback_transport_seek_volume...");
    run_test_playback_transport_seek_volume();

    eprintln!("Running test_queue_play_track...");
    run_test_queue_play_track();

    eprintln!("Running test_search_and_filter...");
    run_test_search_and_filter();

    eprintln!("Running test_album_and_artist_views...");
    run_test_album_and_artist_views();

    eprintln!("Running test_keyboard_shortcuts...");
    run_test_keyboard_shortcuts();

    eprintln!("Running test_now_playing_blocks_clicks_behind...");
    run_test_now_playing_blocks_clicks_behind();

    eprintln!("Running test_chooser_keyboard_and_preview...");
    run_test_chooser_keyboard_and_preview();

    eprintln!("Running test_scoped_batch_from_album_and_artist...");
    run_test_scoped_batch_from_album_and_artist();

    eprintln!("Running test_lyrics_editor_workflow...");
    run_test_lyrics_editor_workflow();

    eprintln!("Running test_favorite_heart_workflow...");
    run_test_favorite_heart_workflow();

    eprintln!("Running test_browse_and_smart_workflow...");
    run_test_browse_and_smart_workflow();

    eprintln!("Running test_delete_lyrics...");
    run_test_delete_lyrics();

    eprintln!("Running test_every_action_is_wired...");
    run_test_every_action_is_wired();

    eprintln!("Running test_view_snapshots...");
    run_test_view_snapshots();

    // The visual regression gate renders into the same process-wide Slint platform,
    // so it has to run here instead of from a `#[test]` of its own (a separate test
    // thread cannot create a second Slint context).
    eprintln!("Running ui_snapshot gate...");
    crate::ui_snapshot::run_snapshot_gate();
}

fn run_test_settings_persistence() {
    let h = TestHarness::new("settings");

    h.window.set_settings_enable_lrclib(true);
    h.window.set_settings_enable_musixmatch(false);
    h.window.set_settings_musixmatch_key("test_key_123".into());
    h.window
        .set_settings_acoustid_key("acoustid_test_key_456".into());
    h.window
        .set_settings_lastfm_key("lastfm_test_key_789".into());
    h.window
        .set_settings_spotify_client_id("spotify_test_id_abc".into());
    h.window
        .set_settings_spotify_client_secret("spotify_test_secret_def".into());
    h.window.set_settings_enable_netease(true);
    h.window.set_settings_request_interval(2.5);
    h.window.set_settings_cache_period_idx(2); // 30 days
    h.window.set_volume(0.82);
    h.window.set_settings_scan_on_startup(true);
    h.window.set_settings_backup_before_overwrite(false);
    // Appearance: flip both toggles away from their defaults so a save that
    // ignored them (as the old hard-coded literals did) fails this test.
    assert!(h.window.get_is_dark(), "dark mode must be the default");
    h.window.set_is_dark(false);
    h.window.set_settings_embed_lyrics_in_tags(true);

    h.window.invoke_save_settings();

    assert_eq!(h.window.get_settings_status().as_str(), "Saved");
    let saved = lyrics_core::load_settings().expect("load settings from temp dir");
    assert!(!saved.musixmatch_enabled);
    assert!(saved.netease_enabled);
    assert_eq!(saved.request_interval_secs, 2.5);
    assert_eq!(saved.retry_days, 30);
    assert!(saved.scan_on_startup);
    assert!(!saved.backup_lyrics_before_overwrite);
    assert!(!saved.is_dark, "light-mode choice must persist");
    assert!(saved.embed_lyrics_in_tags, "embed-tags choice must persist");
    // API keys must survive a save+load round-trip (credential store, or
    // the settings-file fallback when no store is available headless).
    // Regression: keyring without a platform feature silently used the
    // in-memory mock store and every key vanished on process exit.
    assert_eq!(saved.musixmatch_api_key, "test_key_123");
    assert_eq!(saved.acoustid_api_key, "acoustid_test_key_456");
    assert_eq!(saved.lastfm_api_key, "lastfm_test_key_789");
    assert_eq!(saved.spotify_client_id, "spotify_test_id_abc");
    assert_eq!(saved.spotify_client_secret, "spotify_test_secret_def");

    // Re-applying what was saved must restore the toggles into the UI.
    crate::settings_wiring::apply_settings_to_ui(&h.window, &saved);
    assert!(!h.window.get_is_dark());
    assert!(h.window.get_settings_embed_lyrics_in_tags());

    // Theme.is-dark is a process-wide global and the snapshot gate that runs
    // later in this test renders the dark theme, so put it back.
    h.window.set_is_dark(true);
    h.window.set_settings_embed_lyrics_in_tags(false);
}

fn run_test_directory_management_and_remove() {
    let h = TestHarness::new("directories");

    // Manage directories overlay toggle
    h.window.invoke_manage_directories();
    assert!(h.window.get_directories_open());
    h.window.invoke_close_directories();
    assert!(!h.window.get_directories_open());

    // Setup directories in DB. Clear whatever the platform seeded (on Windows
    // the first run adds the user's Music folder), so this test measures the
    // handler rather than the platform's default-directory policy.
    let db = open_database().expect("open db");
    for existing in db.directories().expect("directories") {
        db.remove_directory(&existing).expect("clear directories");
    }
    let dir1 = h.temp_dir.join("music_dir1");
    let dir2 = h.temp_dir.join("music_dir2");
    std::fs::create_dir_all(&dir1).unwrap();
    std::fs::create_dir_all(&dir2).unwrap();
    db.add_directory(dir1.to_str().unwrap()).unwrap();
    db.add_directory(dir2.to_str().unwrap()).unwrap();

    // Verify remove_directory handler
    h.window.invoke_remove_directory(0);
    let remaining = db.directories().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0], dir2.to_str().unwrap());
    assert_eq!(h.window.get_settings_music_dirs().row_count(), 1);

    // Loading the library refreshes the folder list but must not close the
    // dialog while the user is still managing directories.
    h.window.invoke_manage_directories();
    assert!(h.window.get_directories_open());
    load_library_into_ui(&h.window, &h.app_state, &h.art_loader);
    assert!(h.window.get_directories_open());
    assert_eq!(h.window.get_settings_music_dirs().row_count(), 1);
    assert_eq!(
        h.window.get_settings_music_dirs().row_data(0).unwrap(),
        dir2.to_str().unwrap()
    );
}

fn run_test_scan_and_refresh_incremental() {
    let h = TestHarness::new("scan_refresh");

    let music_dir = h.temp_dir.join("library");
    std::fs::create_dir_all(&music_dir).unwrap();
    let track1 = music_dir.join("Pink Floyd - Time.wav");
    let track2 = music_dir.join("Pink Floyd - Money.wav");
    write_test_wav(&track1, 8000, 1, 1.0);
    write_test_wav(&track2, 8000, 1, 1.0);

    let db = open_database().unwrap();
    for existing in db.directories().expect("directories") {
        db.remove_directory(&existing).expect("clear directories");
    }
    db.add_directory(music_dir.to_str().unwrap()).unwrap();

    // Trigger refresh scan
    h.window.invoke_refresh();
    drain_until(&h.window, Duration::from_secs(6), |w| {
        !w.get_is_refreshing() && w.get_tracks().row_count() == 2
    });

    assert_eq!(h.window.get_tracks().row_count(), 2);
    let tracks_in_db = db.tracks().unwrap();
    assert_eq!(tracks_in_db.len(), 2);

    // Add 3rd track and refresh again
    let track3 = music_dir.join("Pink Floyd - Us and Them.wav");
    write_test_wav(&track3, 8000, 1, 1.0);

    h.window.invoke_refresh();
    drain_until(&h.window, Duration::from_secs(6), |w| {
        !w.get_is_refreshing() && w.get_tracks().row_count() == 3
    });
    assert_eq!(h.window.get_tracks().row_count(), 3);
    assert_eq!(db.tracks().unwrap().len(), 3);
}

fn run_test_offset_adjustment_and_file_rewrite() {
    let h = TestHarness::new("offset");

    let music_dir = h.temp_dir.join("music");
    std::fs::create_dir_all(&music_dir).unwrap();
    let audio_path = music_dir.join("Radiohead - Creep.wav");
    let lrc_path = music_dir.join("Radiohead - Creep.lrc");
    write_test_wav(&audio_path, 8000, 1, 3.0);
    std::fs::write(
        &lrc_path,
        "[00:01.00]When you were here before\n[00:03.00]Couldn't look you in the eye\n",
    )
    .unwrap();

    let db = open_database().unwrap();
    let track = Track {
        audio_path: audio_path.to_str().unwrap().to_string(),
        lrc_path: lrc_path.to_str().unwrap().to_string(),
        artist: "Radiohead".into(),
        title: "Creep".into(),
        album: "Pablo Honey".into(),
        duration_seconds: Some(3.0),
        status: LyricsStatus::Synced,
        mtime: None,
        last_checked: None,
        suspicious_reason: None,
        lyrics_offset_ms: 0,
        audit_approved: false,
    };
    db.upsert_tracks(std::slice::from_ref(&track)).unwrap();
    h.app_state.lock().unwrap().all_tracks = vec![track];
    h.app_state.lock().unwrap().filtered_tracks = vec![0];

    // Select track into active playback
    h.window.invoke_select_track(0);
    crate::ui_snapshot::settle(50);

    // Adjust offset +400ms
    h.window.invoke_adjust_lyrics_offset(400);
    assert_eq!(h.window.get_lyrics_offset_ms(), 400);
    assert_eq!(
        db.get_track_offset(audio_path.to_str().unwrap()).unwrap(),
        400
    );

    // Set offset to -150ms
    h.window.invoke_set_lyrics_offset(-150);
    assert_eq!(h.window.get_lyrics_offset_ms(), -150);
    assert_eq!(
        db.get_track_offset(audio_path.to_str().unwrap()).unwrap(),
        -150
    );

    // Write offset tag to file
    h.window.invoke_write_lyrics_offset_to_file();
    crate::ui_snapshot::settle(50);
    let content = std::fs::read_to_string(&lrc_path).unwrap();
    assert!(
        content.contains("[offset: -150]") || content.contains("[offset:-150]"),
        "file should contain offset tag: {content}"
    );
    assert_eq!(h.window.get_lyrics_offset_ms(), 0);

    // Fix offset rewrite (shifts timestamps directly using estimated offset)
    h.window.set_lyrics_estimated_offset(-0.15);
    h.window.invoke_fix_offset_rewrite();
    crate::ui_snapshot::settle(50);
    let rewritten = std::fs::read_to_string(&lrc_path).unwrap();
    assert!(
        rewritten.contains("[00:01.15]"),
        "timestamp should be shifted: {rewritten}"
    );
}

fn run_test_batch_download_modal_lifecycle() {
    let h = TestHarness::new("batch");

    let t1 = Track {
        audio_path: "t1.wav".into(),
        lrc_path: "t1.lrc".into(),
        artist: "A".into(),
        title: "T1".into(),
        album: "".into(),
        duration_seconds: Some(10.0),
        status: LyricsStatus::Missing,
        mtime: None,
        last_checked: None,
        suspicious_reason: None,
        lyrics_offset_ms: 0,
        audit_approved: false,
    };
    let t2 = Track {
        audio_path: "t2.wav".into(),
        lrc_path: "t2.lrc".into(),
        artist: "A".into(),
        title: "T2".into(),
        album: "".into(),
        duration_seconds: Some(10.0),
        status: LyricsStatus::Plain,
        mtime: None,
        last_checked: None,
        suspicious_reason: None,
        lyrics_offset_ms: 0,
        audit_approved: false,
    };
    h.app_state.lock().unwrap().all_tracks = vec![t1, t2];

    // Open batch dialog
    h.window.invoke_download_all();
    assert!(h.window.get_batch_download_open());
    assert_eq!(h.window.get_batch_total_count(), 2);
    assert_eq!(h.window.get_batch_missing_count(), 1);
    assert_eq!(h.window.get_batch_plain_count(), 1);

    // Start mode 1 (MissingOnly)
    h.window.invoke_batch_start_mode(1);
    assert!(h.window.get_batch_is_running());
    assert_eq!(h.window.get_batch_download_stage(), 1);

    // Pause
    h.window.invoke_batch_pause_resume();
    assert!(h.window.get_batch_is_paused());

    // Resume
    h.window.invoke_batch_pause_resume();
    assert!(!h.window.get_batch_is_paused());

    // Stop: the bar must NOT jump to 100% and the summary must say
    // "stopped", not "completed" — the worker publishes the true
    // processed fraction when it winds down.
    h.window.invoke_batch_stop();
    assert!(!h.window.get_batch_is_running());
    assert!(h.window.get_batch_is_finished());
    // The worker publishes its finish report via the event loop, which
    // the headless platform only pumps through settle() — drain_until.
    drain_until(&h.window, std::time::Duration::from_secs(60), |w| {
        let t = w.get_batch_current_track().to_lowercase();
        t.contains("stopped") || t.contains("completed")
    });
    let current = h.window.get_batch_current_track().to_lowercase();
    // The bar and its "done / total" text must agree — a forced 100%
    // beside "0 / 1" is exactly the bug this guards.
    let text = h.window.get_batch_progress_text().to_string();
    let (done, total): (f32, f32) = {
        let parts: Vec<f32> = text
            .split('/')
            .map(|p| p.trim().parse::<f32>().unwrap_or(0.0))
            .collect();
        (
            parts.first().copied().unwrap_or(0.0),
            parts.get(1).copied().unwrap_or(0.0),
        )
    };
    let expect = if total > 0.0 { done / total } else { 0.0 };
    let progress = h.window.get_batch_progress();
    assert!(
        (progress - expect).abs() < 0.001,
        "progress {progress} must equal the reported fraction {expect} (text: {text})"
    );
    if current.contains("stopped") {
        assert!(
            !h.window
                .get_batch_phase_text()
                .to_lowercase()
                .contains("complete:"),
            "a stopped run must not claim 'complete' in its phase line"
        );
    }

    // Close
    h.window.invoke_batch_close();
    assert!(!h.window.get_batch_download_open());
}

fn run_test_coldhart_live_batch() {
    let h = TestHarness::new("coldhart_live_batch");
    let music_dir = h.temp_dir.join("music");
    std::fs::create_dir_all(&music_dir).unwrap();
    let audio_path = music_dir.join("Cold Hart - Anxiety.wav");
    write_test_wav(&audio_path, 8000, 1, 3.0);

    let db = open_database().unwrap();
    db.add_directory(music_dir.to_str().unwrap()).unwrap();

    let track = Track {
        audio_path: audio_path.to_str().unwrap().into(),
        lrc_path: music_dir
            .join("Cold Hart - Anxiety.lrc")
            .to_str()
            .unwrap()
            .into(),
        artist: "Cold Hart".into(),
        title: "Anxiety".into(),
        album: "anxious".into(),
        duration_seconds: Some(3.0),
        status: LyricsStatus::Missing,
        mtime: None,
        last_checked: None,
        suspicious_reason: None,
        lyrics_offset_ms: 0,
        audit_approved: false,
    };
    db.upsert_tracks(std::slice::from_ref(&track)).unwrap();
    h.app_state.lock().unwrap().all_tracks = vec![track];

    // Start live batch download in MissingOnly mode
    h.window.invoke_download_all();
    assert!(h.window.get_batch_download_open());
    h.window.invoke_batch_start_mode(1); // Missing Only mode

    // Allow the real live download worker to query live providers (LRCLIB, NetEase, Musixmatch, Genius)
    for _ in 0..100 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        crate::ui_snapshot::settle(50);
        if h.window.get_batch_is_finished() {
            break;
        }
    }

    assert!(
        h.window.get_batch_is_finished(),
        "live batch download should finish"
    );
    let stats = h.window.get_batch_stats();
    assert_eq!(stats.total, 1, "Only 1 track is missing");
    assert_eq!(stats.processed, 1, "Track was processed by live providers");
    h.window.invoke_batch_close();
}

/// Live end-to-end smoke run against a real album folder on disk.
///
/// Requires `SLG_ALBUM_DIR` (folder with real audio + `.lrc` files) and `SLG_LIVE=1`,
/// because it queries live providers and writes `.lrc` files into that folder. It
/// drives the production wiring headlessly: scan -> one Missing Only batch download.
#[test]
#[ignore = "needs SLG_ALBUM_DIR and SLG_LIVE=1; hits live providers and writes .lrc files"]
fn test_real_album_scan_and_live_batch() {
    let _guard = TEST_MUTEX.lock().unwrap();
    let album = PathBuf::from(
        std::env::var("SLG_ALBUM_DIR").expect("SLG_ALBUM_DIR must point at an album folder"),
    );
    assert!(album.is_dir(), "album dir missing: {}", album.display());
    assert_eq!(
        std::env::var("SLG_LIVE").as_deref(),
        Ok("1"),
        "set SLG_LIVE=1 to allow network access and lyric writes"
    );

    let h = TestHarness::new("real_album");
    let db = open_database().unwrap();
    db.add_directory(album.to_str().unwrap()).unwrap();

    let scan_started = std::time::Instant::now();
    h.window.invoke_refresh();
    drain_until(&h.window, Duration::from_secs(180), |w| {
        !w.get_is_refreshing() && w.get_tracks().row_count() > 0
    });
    let scan_ms = scan_started.elapsed().as_millis();
    let scanned = h.window.get_tracks().row_count();
    assert!(scanned > 0, "scan found no tracks in {}", album.display());
    eprintln!("scan: {scanned} tracks in {scan_ms} ms");
    eprintln!("summary: {}", h.window.get_tracks_summary());

    h.window.invoke_health_re_audit();
    drain_until(&h.window, Duration::from_secs(30), |w| {
        !w.get_health_is_running()
    });
    eprintln!(
        "audit: synced={} plain={} missing={} suspicious={}",
        h.window.get_health_synced_count(),
        h.window.get_health_plain_count(),
        h.window.get_health_missing_count(),
        h.window.get_health_suspicious_count()
    );
    crate::ui_snapshot::save_frame_png("real-album-tracks-1280", 1280, 820);

    let lrc_before = std::fs::read_dir(&album)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "lrc"))
        .count();

    h.window.invoke_download_all();
    assert!(h.window.get_batch_download_open());
    let to_download = h.window.get_batch_missing_count();
    eprintln!(
        "batch: missing={to_download} of {}",
        h.window.get_batch_total_count()
    );
    h.window.invoke_batch_start_mode(1); // Missing Only

    let batch_started = std::time::Instant::now();
    drain_until(&h.window, Duration::from_secs(600), |w| {
        w.get_batch_is_finished()
    });
    let batch_secs = batch_started.elapsed().as_secs_f64();
    assert!(
        h.window.get_batch_is_finished(),
        "live batch should finish within 600s"
    );
    let stats = h.window.get_batch_stats();
    let lrc_after = std::fs::read_dir(&album)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "lrc"))
        .count();
    eprintln!(
        "batch done in {batch_secs:.1}s: total={} processed={} remaining={} synced={} plain={} not_found={} errors={}",
        stats.total, stats.processed, stats.remaining, stats.synced, stats.plain, stats.not_found, stats.errors
    );
    eprintln!("lrc files: {lrc_before} -> {lrc_after}");
    for entry in h.window.get_batch_logs().iter() {
        eprintln!(
            "log [{}] {} - {}: {} ({})",
            entry.timestamp, entry.track_artist, entry.track_title, entry.details, entry.badge_type
        );
    }
    crate::ui_snapshot::save_frame_png("real-album-batch-1280", 1280, 820);
    h.window.invoke_batch_close();
}

fn run_test_mark_lyrics_good_clears_suspicion() {
    let h = TestHarness::new("mark_good");

    let music_dir = h.temp_dir.join("music");
    std::fs::create_dir_all(&music_dir).unwrap();
    let audio_path = music_dir.join("Artist - Backwards.wav");
    let lrc_path = music_dir.join("Artist - Backwards.lrc");
    write_test_wav(&audio_path, 8000, 1, 5.0);
    std::fs::write(
        &lrc_path,
        "[00:20.00]Line 2\n[00:10.00]Line 1\n[00:30.00]Line 3",
    )
    .unwrap();

    let audio = audio_path.to_str().unwrap().to_string();
    let track = Track {
        audio_path: audio.clone(),
        lrc_path: lrc_path.to_str().unwrap().to_string(),
        artist: "Artist".into(),
        title: "Backwards".into(),
        album: "Album".into(),
        duration_seconds: Some(5.0),
        status: LyricsStatus::Suspicious,
        mtime: None,
        last_checked: None,
        suspicious_reason: Some("Words or lines out of order".into()),
        lyrics_offset_ms: 0,
        audit_approved: false,
    };
    let db = open_database().unwrap();
    db.upsert_tracks(std::slice::from_ref(&track)).unwrap();
    load_library_into_ui(&h.window, &h.app_state, &h.art_loader);
    h.window.invoke_health_re_audit();
    assert_eq!(h.window.get_health_suspicious_count(), 1);

    // SideLyricsPanel path: load the song, then approve it from the panel.
    h.window.set_lyrics_visible(true);
    h.window.invoke_select_track(0);
    crate::ui_snapshot::settle(50);
    assert!(h.window.get_lyrics_is_suspicious());

    h.window.invoke_mark_current_lyrics_good();
    crate::ui_snapshot::settle(50);
    assert!(
        !h.window.get_lyrics_is_suspicious(),
        "the suspicious banner must clear immediately"
    );
    assert!(h.window.get_lyrics_visible(), "the panel must stay open");
    // `lyrics-action-status` auto-clears after a short read window; assert the
    // cleared banner and status here instead of the transient message.

    let stored = db.track(&audio).unwrap().unwrap();
    assert!(stored.audit_approved);
    assert_eq!(stored.status, LyricsStatus::Synced);
    assert_eq!(stored.suspicious_reason, None);
    assert_eq!(h.window.get_health_suspicious_count(), 0);

    // HealthView path: a second suspicious song approved straight from a row.
    let health_audio = music_dir.join("Artist - Another.wav");
    let health_lrc = music_dir.join("Artist - Another.lrc");
    write_test_wav(&health_audio, 8000, 1, 5.0);
    std::fs::write(
        &health_lrc,
        "[00:20.00]Line 2\n[00:10.00]Line 1\n[00:30.00]Line 3",
    )
    .unwrap();
    let health_track = Track {
        audio_path: health_audio.to_str().unwrap().to_string(),
        lrc_path: health_lrc.to_str().unwrap().to_string(),
        artist: "Artist".into(),
        title: "Another".into(),
        album: "Album".into(),
        duration_seconds: Some(5.0),
        status: LyricsStatus::Suspicious,
        mtime: None,
        last_checked: None,
        suspicious_reason: Some("Words or lines out of order".into()),
        lyrics_offset_ms: 0,
        audit_approved: false,
    };
    db.upsert_tracks(std::slice::from_ref(&health_track))
        .unwrap();
    load_library_into_ui(&h.window, &h.app_state, &h.art_loader);
    h.window.invoke_health_re_audit();
    assert_eq!(h.window.get_health_suspicious_count(), 1);

    h.window
        .invoke_health_mark_track_good(health_track.audio_path.clone().into());
    assert!(
        db.track(&health_track.audio_path)
            .unwrap()
            .unwrap()
            .audit_approved
    );
    assert_eq!(h.window.get_health_suspicious_count(), 0);
}

fn run_test_health_preview_and_apply_safe_fixes() {
    let h = TestHarness::new("health");

    let music_dir = h.temp_dir.join("music");
    std::fs::create_dir_all(&music_dir).unwrap();
    let audio_path = music_dir.join("Queen - Under Pressure.wav");
    let lrc_path = music_dir.join("Queen - Under Pressure.lrc");
    write_test_wav(&audio_path, 8000, 1, 5.0);
    std::fs::write(
        &lrc_path,
        "[00:01.00]Pressure pushing down on me\n[00:03.00]Pressing down on you\n",
    )
    .unwrap();

    let track = Track {
        audio_path: audio_path.to_str().unwrap().into(),
        lrc_path: lrc_path.to_str().unwrap().into(),
        artist: "Queen".into(),
        title: "Under Pressure".into(),
        album: "Hot Space".into(),
        duration_seconds: Some(5.0),
        status: LyricsStatus::Suspicious,
        mtime: None,
        last_checked: None,
        suspicious_reason: Some("Offset: +0.50s".into()),
        lyrics_offset_ms: 0,
        audit_approved: false,
    };
    let db = open_database().unwrap();
    db.upsert_tracks(std::slice::from_ref(&track)).unwrap();
    h.app_state.lock().unwrap().all_tracks = vec![track];

    // Re-audit
    h.window.invoke_health_re_audit();
    assert_eq!(h.window.get_health_suspicious_count(), 1);
    assert_eq!(h.window.get_health_safe_issues_count(), 1);

    // Preview safe fix
    h.window.invoke_health_fix_all_safe();
    drain_until(&h.window, Duration::from_secs(4), |w| {
        w.get_health_preview_modal_open() && !w.get_health_preview_is_loading()
    });
    assert!(h.window.get_health_preview_modal_open());
    assert_eq!(h.window.get_health_preview_items().row_count(), 1);

    // Apply fixes
    h.window.invoke_health_apply_fixes();
    drain_until(&h.window, Duration::from_secs(6), |w| {
        !w.get_health_is_running()
    });
    assert_eq!(
        h.window.get_health_current_track_text(),
        "Batch fix finished: 1 completed, 0 failed."
    );
    assert_eq!(h.window.get_health_progress_text(), "1 completed, 0 failed");

    // Verify backup .bak file was created and lrc file was modified
    let bak_path = music_dir.join("Queen - Under Pressure.lrc.bak");
    assert!(bak_path.exists(), "backup .bak file should exist");
    let fixed_lrc = std::fs::read_to_string(&lrc_path).unwrap();
    assert!(
        fixed_lrc.contains("[offset: 500]")
            || fixed_lrc.contains("[offset:500]")
            || fixed_lrc.contains("[00:01.50]"),
        "lrc should be fixed: {fixed_lrc}"
    );
}

fn run_test_track_identification_accept_and_ignore() {
    let h = TestHarness::new("identify");

    let music_dir = h.temp_dir.join("music");
    std::fs::create_dir_all(&music_dir).unwrap();
    let audio_path = music_dir.join("Track 01.wav");
    write_test_wav(&audio_path, 8000, 1, 2.0);

    let track = Track {
        audio_path: audio_path.to_str().unwrap().into(),
        lrc_path: music_dir.join("Track 01.lrc").to_str().unwrap().into(),
        artist: "Unknown Artist".into(),
        title: "Track 01".into(),
        album: "Unknown Album".into(),
        duration_seconds: Some(2.0),
        status: LyricsStatus::Missing,
        mtime: None,
        last_checked: None,
        suspicious_reason: None,
        lyrics_offset_ms: 0,
        audit_approved: false,
    };
    let db = open_database().unwrap();
    db.upsert_tracks(std::slice::from_ref(&track)).unwrap();
    h.app_state.lock().unwrap().all_tracks = vec![track];
    h.app_state.lock().unwrap().filtered_tracks = vec![0];
    h.app_state.lock().unwrap().current_filtered_row = Some(0);

    // Populate suggestion
    h.window.set_lyrics_suggested_artist("The Beatles".into());
    h.window.set_lyrics_suggested_title("Let It Be".into());
    h.window.set_lyrics_suggested_album("Let It Be".into());
    h.window.set_lyrics_has_identification_suggestion(true);

    // Test ignore
    h.window.invoke_ignore_current_identification();
    assert!(!h.window.get_lyrics_has_identification_suggestion());

    // Populate suggestion again and accept
    h.window.set_lyrics_suggested_artist("The Beatles".into());
    h.window.set_lyrics_suggested_title("Let It Be".into());
    h.window.set_lyrics_suggested_album("Let It Be".into());
    h.window.set_lyrics_has_identification_suggestion(true);

    h.window.invoke_accept_current_identification();
    drain_until(&h.window, Duration::from_secs(6), |w| {
        w.get_track_title() == "Let It Be"
    });

    assert_eq!(h.window.get_track_title(), "Let It Be");
    let tracks = db.tracks().unwrap();
    assert_eq!(tracks[0].title, "Let It Be");
    assert_eq!(tracks[0].artist, "The Beatles");
}

fn run_test_playback_transport_seek_volume() {
    let h = TestHarness::new("playback");

    // 1. Volume and Mute persistence
    h.window.invoke_volume_changed(0.85);
    assert!((h.window.get_volume() - 0.85).abs() < 1e-4);
    assert!((h.audio.lock().unwrap().volume - 0.85).abs() < 1e-4);
    assert!(!h.window.get_is_muted());
    let saved_settings = lyrics_core::load_settings().expect("load settings");
    assert!((saved_settings.volume - 0.85).abs() < 1e-4);
    assert!(!saved_settings.muted);

    // Mute toggle
    h.window.invoke_toggle_mute();
    assert!(h.window.get_is_muted());
    assert_eq!(h.audio.lock().unwrap().volume, 0.0);
    let muted_settings = lyrics_core::load_settings().expect("load settings");
    assert!(muted_settings.muted);

    // Unmute
    h.window.invoke_toggle_mute();
    assert!(!h.window.get_is_muted());
    assert!((h.audio.lock().unwrap().volume - 0.85).abs() < 1e-4);
    let unmuted_settings = lyrics_core::load_settings().expect("load settings");
    assert!(!unmuted_settings.muted);

    // 2. Lyrics seek & Click-to-seek
    let lines = vec![
        LrcLine {
            timestamp_seconds: 1.0,
            text: "Line 1".into(),
            words: vec![],
        },
        LrcLine {
            timestamp_seconds: 3.0,
            text: "Hello World".into(),
            words: vec![
                LrcWord {
                    text: "Hello".into(),
                    timestamp_seconds: 3.0,
                },
                LrcWord {
                    text: "World".into(),
                    timestamp_seconds: 4.0,
                },
            ],
        },
        LrcLine {
            timestamp_seconds: 5.0,
            text: "Line 3".into(),
            words: vec![],
        },
    ];
    *h.lyric_state.lock().unwrap() = lines;
    h.audio.lock().unwrap().duration = Some(10.0);

    // Seek to line 1 (index 1 -> 3.0s) via click-to-seek
    h.window.invoke_seek_to_line(1);
    assert_eq!(h.window.get_active_line_index(), 1);
    assert_eq!(h.window.get_position_text(), "0:03");
    assert!((h.window.get_seek_position() - 0.30).abs() < 1e-3);
    assert!(h.window.get_active_has_words());
    let row1 = h.window.get_active_words_row1();
    assert_eq!(row1.row_count(), 2);
    let w0 = row1.row_data(0).unwrap();
    let w1 = row1.row_data(1).unwrap();
    assert_eq!(w0.text, "Hello");
    assert!(w0.is_sung);
    assert!(w0.is_current);
    assert_eq!(w1.text, "World");
    assert!(!w1.is_sung);
    assert!(!w1.is_current);

    // 3. Drag-scrub waveform seeking
    h.window.invoke_seek(0.45); // 4.5s -> line 1 (3.0s), word 1 ("World" at 4.0s is now active!)
    assert_eq!(h.window.get_active_line_index(), 1);
    assert_eq!(h.window.get_position_text(), "0:04");
    assert!((h.window.get_seek_position() - 0.45).abs() < 1e-3);
    let row1_updated = h.window.get_active_words_row1();
    let w1_updated = row1_updated.row_data(1).unwrap();
    assert!(w1_updated.is_sung);
    assert!(w1_updated.is_current);

    // 4. Per-track offset buttons
    h.window.invoke_adjust_lyrics_offset(100);
    assert_eq!(h.window.get_lyrics_offset_ms(), 100);
    h.window.invoke_adjust_lyrics_offset(-500);
    assert_eq!(h.window.get_lyrics_offset_ms(), -400);
    h.window.invoke_set_lyrics_offset(0);
    assert_eq!(h.window.get_lyrics_offset_ms(), 0);

    // 5. Modes toggling: now-playing view, queue drawer, side lyrics, mini-player
    h.window.set_has_track(true);
    h.window.set_has_lyrics(true);
    assert!(!h.window.get_now_playing_visible());
    h.window.set_now_playing_visible(true);
    assert!(h.window.get_now_playing_visible());
    h.window.set_now_playing_visible(false);

    assert!(!h.window.get_mini_player_mode());
    h.window.set_mini_player_mode(true);
    assert!(h.window.get_mini_player_mode());
    h.window.set_mini_player_mode(false);

    assert!(!h.window.get_lyrics_visible());
    h.window.set_lyrics_visible(true);
    assert!(h.window.get_lyrics_visible());
    h.window.set_lyrics_visible(false);

    assert!(!h.window.get_queue_visible());
    h.window.set_queue_visible(true);
    assert!(h.window.get_queue_visible());
    h.window.set_queue_visible(false);
}

fn run_test_queue_play_track() {
    let h = TestHarness::new("queue");

    let t1 = Track {
        audio_path: "q1.wav".into(),
        lrc_path: "q1.lrc".into(),
        artist: "Queue Artist 1".into(),
        title: "Queue Title 1".into(),
        album: "Queue Album".into(),
        duration_seconds: Some(120.0),
        status: LyricsStatus::Synced,
        mtime: None,
        last_checked: None,
        suspicious_reason: None,
        lyrics_offset_ms: 0,
        audit_approved: false,
    };
    let t2 = Track {
        audio_path: "q2.wav".into(),
        lrc_path: "q2.lrc".into(),
        artist: "Queue Artist 2".into(),
        title: "Queue Title 2".into(),
        album: "Queue Album".into(),
        duration_seconds: Some(140.0),
        status: LyricsStatus::Synced,
        mtime: None,
        last_checked: None,
        suspicious_reason: None,
        lyrics_offset_ms: 0,
        audit_approved: false,
    };
    h.app_state.lock().unwrap().all_tracks = vec![t1.clone(), t2.clone()];
    h.app_state.lock().unwrap().filtered_tracks = vec![0, 1];

    let ui_t1 = crate::track_to_ui(&t1, None);
    let ui_t2 = crate::track_to_ui(&t2, None);
    h.window
        .set_queue_tracks(ModelRc::new(VecModel::from(vec![ui_t1, ui_t2])));

    h.window.invoke_play_queue_track(1);
    crate::ui_snapshot::settle(50);
    assert_eq!(h.window.get_track_title(), "Queue Title 2");
}

fn run_test_search_and_filter() {
    let h = TestHarness::new("search_filter");

    let t1 = Track {
        audio_path: "a.wav".into(),
        lrc_path: "a.lrc".into(),
        artist: "Coldplay".into(),
        title: "Yellow".into(),
        album: "Parachutes".into(),
        duration_seconds: Some(200.0),
        status: LyricsStatus::Synced,
        mtime: None,
        last_checked: None,
        suspicious_reason: None,
        lyrics_offset_ms: 0,
        audit_approved: false,
    };
    let t2 = Track {
        audio_path: "b.wav".into(),
        lrc_path: "b.lrc".into(),
        artist: "Coldplay".into(),
        title: "Clocks".into(),
        album: "A Rush of Blood".into(),
        duration_seconds: Some(200.0),
        status: LyricsStatus::Missing,
        mtime: None,
        last_checked: None,
        suspicious_reason: None,
        lyrics_offset_ms: 0,
        audit_approved: false,
    };
    let db = open_database().unwrap();
    db.upsert_tracks(&[t1, t2]).unwrap();
    load_library_into_ui(&h.window, &h.app_state, &h.art_loader);

    assert_eq!(h.window.get_tracks().row_count(), 2);

    // Search filter
    h.window.invoke_search_changed("Yellow".into());
    assert_eq!(h.window.get_tracks().row_count(), 1);

    // Status filter (status 1 = Missing)
    h.window.invoke_search_changed("".into());
    h.window.invoke_filter_changed(1);
    assert_eq!(h.window.get_tracks().row_count(), 1);
    assert_eq!(h.window.get_tracks().row_data(0).unwrap().title, "Clocks");

    // Status filter (status 3 = Synced)
    h.window.invoke_filter_changed(3);
    assert_eq!(h.window.get_tracks().row_count(), 1);
    assert_eq!(h.window.get_tracks().row_data(0).unwrap().title, "Yellow");
}

fn run_test_album_and_artist_views() {
    let h = TestHarness::new("album_artist");

    let t1 = Track {
        audio_path: "a.wav".into(),
        lrc_path: "a.lrc".into(),
        artist: "Nirvana".into(),
        title: "Smells Like Teen Spirit".into(),
        album: "Nevermind".into(),
        duration_seconds: Some(300.0),
        status: LyricsStatus::Synced,
        mtime: None,
        last_checked: None,
        suspicious_reason: None,
        lyrics_offset_ms: 0,
        audit_approved: false,
    };
    let db = open_database().unwrap();
    db.upsert_tracks(&[t1]).unwrap();
    load_library_into_ui(&h.window, &h.app_state, &h.art_loader);

    assert_eq!(h.window.get_albums().row_count(), 1);
    h.window.invoke_open_album(0);
    assert!(h.window.get_album_detail_mode());
    assert_eq!(h.window.get_album_tracks().row_count(), 1);

    h.window.invoke_back_to_album_grid();
    assert!(!h.window.get_album_detail_mode());

    assert_eq!(h.window.get_artists().row_count(), 1);
    h.window.invoke_select_artist(0);
    assert_eq!(h.window.get_artist_tracks().row_count(), 1);
}

fn run_test_keyboard_shortcuts() {
    let h = TestHarness::new("shortcuts");
    h.window.set_has_track(true);
    h.window.set_has_lyrics(true);

    // Initial state
    assert!(!h.window.get_now_playing_visible());
    assert!(!h.window.get_is_muted());

    // 'f' toggles now-playing (fullscreen)
    h.window
        .window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: "f".into() });
    assert!(h.window.get_now_playing_visible());

    // Escape exits now-playing
    h.window
        .window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed {
            text: slint::platform::Key::Escape.into(),
        });
    assert!(!h.window.get_now_playing_visible());

    // 'm' toggles mute
    h.window
        .window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: "m".into() });
    assert!(h.window.get_is_muted());
    h.window
        .window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: "m".into() });
    assert!(!h.window.get_is_muted());

    // 'p' toggles mini player
    assert!(!h.window.get_mini_player_mode());
    h.window
        .window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: "p".into() });
    assert!(h.window.get_mini_player_mode());
    // Escape exits mini player
    h.window
        .window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed {
            text: slint::platform::Key::Escape.into(),
        });
    assert!(!h.window.get_mini_player_mode());

    // 'l' toggles lyrics panel
    assert!(!h.window.get_lyrics_visible());
    h.window
        .window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: "l".into() });
    assert!(h.window.get_lyrics_visible());

    // 'q' toggles queue and closes lyrics
    h.window
        .window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: "q".into() });
    assert!(h.window.get_queue_visible());
    assert!(!h.window.get_lyrics_visible());

    // Escape closes queue
    h.window
        .window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed {
            text: slint::platform::Key::Escape.into(),
        });
    assert!(!h.window.get_queue_visible());

    // Offset shortcuts when lyrics panel is open
    h.window.set_lyrics_visible(true);
    h.window
        .window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: "]".into() });
    assert_eq!(h.window.get_lyrics_offset_ms(), 100);
    h.window
        .window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: "}".into() });
    assert_eq!(h.window.get_lyrics_offset_ms(), 600);
    h.window
        .window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: "[".into() });
    assert_eq!(h.window.get_lyrics_offset_ms(), 500);
    h.window
        .window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: "0".into() });
    assert_eq!(h.window.get_lyrics_offset_ms(), 0);

    // Media keys are available globally: stop, next and previous.
    press_key(&h.window, "s");
    assert!(!h.window.get_is_playing());
    press_key(&h.window, "n");
    press_key(&h.window, "b");
}

/// The Now Playing stage is a full-window overlay, so a click on empty stage
/// space must not reach the tracks list behind it. Before the stage had its own
/// input blocker, clicking the area left of the lyrics hit a track row and
/// started playing a different song.
fn run_test_now_playing_blocks_clicks_behind() {
    let h = TestHarness::new("now-playing-click-through");

    crate::ui_snapshot::window().set_size(slint::PhysicalSize::new(1280, 820));
    h.window
        .window()
        .dispatch_event(slint::platform::WindowEvent::Resized {
            size: slint::LogicalSize::new(1280.0, 820.0),
        });

    let tracks = crate::ui_snapshot::worst_case_tracks(6);
    // The point clicked below lands on the first visible track row. Park the
    // player on a *different* track so a successful row click is always
    // observable as a path change.
    let clicked_row_path = tracks[0].path.to_string();
    let parked_path = tracks[5].path.to_string();
    h.window
        .set_tracks(ModelRc::new(VecModel::from(tracks.clone())));
    h.window.set_has_track(true);
    h.window.set_has_lyrics(true);
    h.window.set_track_title("Parked Track".into());
    h.window.set_is_playing(false);
    h.window.set_volume(0.5);

    // `select-track` resolves the clicked row through `AppState`, which starts
    // empty in the harness, so give it the same rows the list shows.
    let state_tracks: Vec<Track> = tracks
        .iter()
        .map(|t| Track {
            audio_path: t.path.to_string(),
            lrc_path: String::new(),
            artist: t.artist.to_string(),
            title: t.title.to_string(),
            album: t.album.to_string(),
            duration_seconds: None,
            status: LyricsStatus::Missing,
            mtime: None,
            last_checked: None,
            suspicious_reason: None,
            lyrics_offset_ms: 0,
            audit_approved: false,
        })
        .collect();
    {
        let mut state = h.app_state.lock().unwrap();
        state.all_tracks = state_tracks;
        state.filtered_tracks = (0..tracks.len()).collect();
    }

    // Control: with the stage closed, this exact point is a track row and the
    // click must select it. This proves pointer dispatch reaches the UI, so the
    // "no change" assertion below means the stage blocked the click rather than
    // the test being inert.
    h.window.set_playing_path(parked_path.clone().into());
    h.window.set_now_playing_visible(false);
    crate::ui_snapshot::settle(200);
    click_at(&h.window, 200.0, 230.0);
    crate::ui_snapshot::settle(200);
    assert_eq!(
        h.window.get_playing_path().to_string(),
        clicked_row_path,
        "control click with the stage closed must select the row under the cursor; \
         pointer events are not reaching the UI"
    );

    // A/B: same point, stage open. The click must now hit the stage, not the row.
    h.window.set_playing_path(parked_path.clone().into());
    h.window.set_is_playing(false);
    h.window.set_volume(0.5);
    h.window.set_now_playing_visible(true);
    h.window.set_lyrics_lines(ModelRc::new(VecModel::from(
        crate::ui_snapshot::worst_case_lyrics(),
    )));
    crate::ui_snapshot::settle(300);

    // A point over the large cover tile (the cover spans ~140..440 vertically),
    // which is also firmly inside the first track row behind the stage.
    // TouchArea of its own, so without a stage-wide blocker the press lands on
    // the track row underneath it.
    click_at(&h.window, 200.0, 230.0);
    crate::ui_snapshot::settle(120);

    assert!(
        h.window.get_now_playing_visible(),
        "clicking empty stage space must not close Now Playing"
    );
    assert!(
        !h.window.get_is_playing(),
        "clicking empty stage space must not start playback of a track behind it"
    );
    assert_eq!(
        h.window.get_playing_path().to_string(),
        parked_path,
        "clicking stage space must not switch the current track"
    );
    assert!(
        (h.window.get_volume() - 0.5).abs() < 1e-4,
        "clicking empty stage space must not change the volume"
    );
}

fn chooser_candidate(provider: &str, first: &str) -> crate::ProviderCandidate {
    let synced = format!("[00:06.00]{first}\n[00:09.00]{first} (outro)");
    let plain = format!("{first}\n{first} (outro)");
    crate::ProviderCandidate {
        provider: provider.into(),
        kind: "synced".into(),
        score: 98,
        reason: "Exact title and duration match".into(),
        title: "Preview test".into(),
        artist: "Test Artist".into(),
        duration: "3:20".into(),
        body: synced.clone().into(),
        synced_body: synced.into(),
        plain_body: plain.into(),
        artist_mismatch: false,
        has_timestamps: true,
    }
}

/// The chooser is modal: its keyboard contract is Space = audition,
/// Up/Down = choose an answer, Enter = use it, Esc = close. The synced preview
/// must follow the selected answer on its own.
fn run_test_chooser_keyboard_and_preview() {
    let h = TestHarness::new("chooser_keyboard_preview");
    let rows = vec![
        chooser_candidate("LRCLib", "first line"),
        chooser_candidate("NetEase", "second line"),
    ];
    h.window.set_chooser_open(true);
    h.window.set_chooser_body_mode(0);
    h.window.set_chooser_selected_index(0);
    h.window
        .set_chooser_candidates(ModelRc::new(VecModel::from(rows)));

    drain_until(&h.window, Duration::from_secs(3), |w| {
        w.get_chooser_preview_lines().row_count() == 2
            && w.get_chooser_preview_lines()
                .row_data(0)
                .map(|line| line.text.as_str() == "first line")
                .unwrap_or(false)
    });

    press_key(&h.window, slint::platform::Key::DownArrow);
    assert_eq!(h.window.get_chooser_selected_index(), 1);
    drain_until(&h.window, Duration::from_secs(3), |w| {
        w.get_chooser_preview_lines()
            .row_data(0)
            .map(|line| line.text.as_str() == "second line")
            .unwrap_or(false)
    });

    // No chooser target exists in this isolated fixture, so audition reports a
    // status instead of panicking.
    press_key(&h.window, " ");
    assert!(!h.window.get_chooser_search_status().is_empty());

    press_key(&h.window, slint::platform::Key::Escape);
    assert!(!h.window.get_chooser_open());
}

/// Builds a two-album / two-artist library on disk plus DB rows, then loads it
/// into the UI so the album and artist models exist for the card buttons.
fn seed_two_album_library(h: &TestHarness) -> PathBuf {
    let root = h.temp_dir.join("library");
    std::fs::create_dir_all(&root).unwrap();
    let mk = |file: &str, artist: &str, album: &str, title: &str, status: LyricsStatus| {
        let audio = root.join(file);
        write_test_wav(&audio, 8000, 1, 1.0);
        // The batch worker rescans before it filters. A `None` mtime makes the
        // scanner treat the file as changed and re-derive artist/album from the
        // (tagless) WAV name, which would silently empty the album scope. Record
        // the real mtime so the rescan keeps the seeded metadata, exactly like a
        // library that was scanned normally.
        let mtime = std::fs::metadata(&audio)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64());
        Track {
            lrc_path: audio.with_extension("lrc").to_str().unwrap().into(),
            audio_path: audio.to_str().unwrap().into(),
            artist: artist.into(),
            title: title.into(),
            album: album.into(),
            duration_seconds: Some(1.0),
            status,
            mtime,
            last_checked: None,
            suspicious_reason: None,
            lyrics_offset_ms: 0,
            audit_approved: false,
        }
    };
    let tracks = vec![
        mk(
            "a1.wav",
            "Cold Hart",
            "anxious",
            "Anxiety",
            LyricsStatus::Missing,
        ),
        mk(
            "a2.wav",
            "Cold Hart",
            "anxious",
            "Heavy",
            LyricsStatus::Missing,
        ),
        mk(
            "b1.wav",
            "Other Act",
            "different",
            "Some Song",
            LyricsStatus::Missing,
        ),
    ];
    let db = open_database().unwrap();
    db.add_directory(root.to_str().unwrap()).unwrap();
    db.upsert_tracks(&tracks).unwrap();
    crate::library_model::load_library_into_ui(&h.window, &h.app_state, &h.art_loader);
    root
}

/// The album card and artist page each have a Download button. They used to only
/// reload the list, so the batch they were supposed to start never happened.
fn run_test_scoped_batch_from_album_and_artist() {
    let h = TestHarness::new("scoped_batch");
    seed_two_album_library(&h);

    let albums = h.window.get_albums();
    let album_idx = (0..albums.row_count())
        .find(|&i| {
            albums
                .row_data(i)
                .map(|a| a.name == "anxious")
                .unwrap_or(false)
        })
        .expect("the anxious album must be in the albums model");

    h.window.invoke_download_album(album_idx as i32);
    assert!(
        h.window.get_batch_download_open(),
        "the album Download button must open the batch dialog"
    );
    assert_eq!(
        h.window.get_batch_total_count(),
        2,
        "the album batch must only count that album's tracks"
    );
    assert_eq!(h.window.get_batch_missing_count(), 2);
    assert_eq!(
        h.window.get_batch_scope_label().to_string(),
        "Album: anxious",
        "the dialog has to say what it is limited to"
    );

    // Starting the run hands the scope to the worker and clears it, so the next
    // dialog cannot silently inherit this album.
    h.window.invoke_batch_start_mode(1);
    assert_eq!(
        h.window.get_batch_scope_label().to_string(),
        "",
        "the dialog must stop advertising a scope the running job now owns"
    );
    assert!(h.window.get_batch_is_running());
    // The worker's candidate count is the evidence that the filter applied: two
    // tracks in this album, not all three in the library.
    drain_until(&h.window, Duration::from_secs(20), |w| {
        w.get_batch_stats().total > 0 || w.get_batch_is_finished()
    });
    assert_eq!(
        h.window.get_batch_stats().total,
        2,
        "batch must download only the album's tracks"
    );
    h.window.invoke_batch_stop();
    drain_until(&h.window, Duration::from_secs(10), |w| {
        !w.get_batch_is_running()
    });
    h.window.invoke_batch_close();

    // And the scope does not leak into the next, library-wide run.
    h.window.invoke_download_all();
    assert_eq!(h.window.get_batch_scope_label().to_string(), "");
    assert_eq!(
        h.window.get_batch_total_count(),
        3,
        "the header button covers the whole library again"
    );
    h.window.invoke_batch_close();

    // Same for the artist page.
    let artists = h.window.get_artists();
    let artist_idx = (0..artists.row_count())
        .find(|&i| {
            artists
                .row_data(i)
                .map(|a| a.name == "Other Act")
                .unwrap_or(false)
        })
        .expect("the second artist must be in the artists model");
    h.window.invoke_download_artist(artist_idx as i32);
    assert!(h.window.get_batch_download_open());
    assert_eq!(
        h.window.get_batch_scope_label().to_string(),
        "Artist: Other Act"
    );
    assert_eq!(h.window.get_batch_total_count(), 1);
    h.window.invoke_batch_close();

    // Album auto-translate with no lyrics anywhere: every song is skipped
    // (no network involved) and the status line says so.
    h.window.invoke_translate_album(album_idx as i32);
    drain_until(&h.window, Duration::from_secs(15), |w| {
        w.get_lyrics_action_status().contains("0 translated")
    });
    assert!(
        h.window.get_lyrics_action_status().contains("2 skipped"),
        "both lyric-less songs are skipped: {}",
        h.window.get_lyrics_action_status()
    );
}

/// The player-bar heart must follow the playing track: favoriting the
/// playing song lights it (from the row action too), switching to another
/// song clears it, switching back restores it, and unfavoriting the
/// playing song clears it again. Regression coverage for the heart staying
/// lit for every song after one favorite.
/// Browse tab (genre/decade groups from stored metadata) and smart
/// playlists (dialog create → menu entry → live filter → delete).
fn run_test_browse_and_smart_workflow() {
    let h = TestHarness::new("browse-smart");
    let root = h.temp_dir.join("library");
    std::fs::create_dir_all(&root).unwrap();

    let mk_track = |file: &str, title: &str, status: LyricsStatus| {
        let audio = root.join(file);
        write_test_wav(&audio, 8000, 1, 6.0);
        Track {
            audio_path: audio.to_str().unwrap().into(),
            lrc_path: audio.with_extension("lrc").to_str().unwrap().into(),
            artist: "Browse Artist".into(),
            title: title.into(),
            album: "Browse Album".into(),
            duration_seconds: Some(6.0),
            status,
            mtime: None,
            last_checked: None,
            suspicious_reason: None,
            lyrics_offset_ms: 0,
            audit_approved: false,
        }
    };
    let rock_synced = mk_track("rock1.wav", "Rock One", LyricsStatus::Synced);
    let rock_plain = mk_track("rock2.wav", "Rock Two", LyricsStatus::Plain);
    let jazz_synced = mk_track("jazz1.wav", "Jazz One", LyricsStatus::Synced);
    for t in [&rock_synced, &jazz_synced] {
        std::fs::write(&t.lrc_path, "[00:01.00]Line one\n[00:03.00]Line two").unwrap();
    }

    let db = open_database().unwrap();
    db.add_directory(root.to_str().unwrap()).unwrap();
    db.upsert_tracks(&[rock_synced.clone(), rock_plain.clone(), jazz_synced.clone()])
        .unwrap();
    let meta = |t: &Track, genre: &str, year: i32| lyrics_core::TrackMetadata {
        audio_path: t.audio_path.clone(),
        genre: Some(genre.into()),
        year: Some(year),
        bitrate_kbps: Some(320),
        file_size_bytes: None,
        has_word_timings: false,
        loudness_lufs: Some(-12.5),
    };
    db.upsert_track_metadata(&[
        meta(&rock_synced, "Rock", 1991),
        meta(&rock_plain, "Rock", 1994),
        meta(&jazz_synced, "Jazz", 1965),
    ])
    .unwrap();
    db.record_play(&rock_synced.audio_path).unwrap();
    db.record_play(&rock_synced.audio_path).unwrap();
    drop(db);
    load_library_into_ui(&h.window, &h.app_state, &h.art_loader);

    // The loudness column data rides along on the rows.
    let loud_row = (0..h.window.get_tracks().row_count()).find(|&i| {
        h.window
            .get_tracks()
            .row_data(i)
            .map(|r| r.path.as_str() == rock_synced.audio_path && r.has_loudness)
            .unwrap_or(false)
    });
    assert!(
        loud_row.is_some(),
        "measured loudness is exposed on track rows"
    );

    // Play counts ride on the rows too (the PLAYS column).
    let played_row = (0..h.window.get_tracks().row_count()).find(|&i| {
        h.window
            .get_tracks()
            .row_data(i)
            .map(|r| r.path.as_str() == rock_synced.audio_path && r.play_count == 2)
            .unwrap_or(false)
    });
    assert!(
        played_row.is_some(),
        "play counts are exposed on track rows"
    );

    // Library health strip is populated.
    assert!(
        !h.window.get_tracks_health_text().trim().is_empty(),
        "Tracks page shows a library health summary"
    );

    // Genre mode: two groups (Jazz, Rock), Rock detail has both tracks.
    h.window.invoke_browse_mode_changed(0);
    assert_eq!(
        h.window.get_browse_groups().row_count(),
        2,
        "two genre groups"
    );
    let rock_idx = (0..h.window.get_browse_groups().row_count())
        .find(|&i| {
            h.window
                .get_browse_groups()
                .row_data(i)
                .map(|g| g.name.as_str() == "Rock")
                .unwrap_or(false)
        })
        .expect("Rock group exists");
    h.window.invoke_select_browse_group(rock_idx as i32);
    assert_eq!(
        h.window.get_browse_tracks().row_count(),
        2,
        "Rock group lists both rock tracks"
    );

    // Decade mode: 1960s + 1990s.
    h.window.invoke_browse_mode_changed(2);
    let decades: Vec<String> = (0..h.window.get_browse_groups().row_count())
        .filter_map(|i| h.window.get_browse_groups().row_data(i))
        .map(|g| g.name.to_string())
        .collect();
    assert!(
        decades.contains(&"1990s".to_string()),
        "1990s decade group: {decades:?}"
    );
    assert!(
        decades.contains(&"1960s".to_string()),
        "1960s decade group: {decades:?}"
    );

    // Smart playlist: synced rock only (1 track). Create via dialog props.
    h.window.set_smart_name("Synced 90s Rock".into());
    h.window.set_smart_genre("rock".into());
    h.window.set_smart_decade("1990".into());
    h.window.set_smart_status_idx(1);
    h.window.invoke_new_smart_playlist();
    assert!(h.window.get_smart_dialog_open(), "smart dialog opens");
    h.window.invoke_create_smart_playlist();
    assert!(
        !h.window.get_smart_dialog_open(),
        "dialog closes after create"
    );

    let smart_row = (0..h.window.get_playlists().row_count()).find_map(|i| {
        h.window
            .get_playlists()
            .row_data(i)
            .filter(|p| p.is_smart && p.name.as_str() == "Synced 90s Rock")
    });
    let smart = smart_row.expect("smart playlist appears in the playlist menu");
    assert_eq!(
        smart.track_count, 1,
        "exactly the synced 90s rock track matches"
    );
    assert!(smart.id < 0, "smart ids are encoded negative");

    h.window.invoke_playlist_changed(smart.id);
    assert_eq!(
        h.window.get_tracks().row_count(),
        1,
        "selecting the smart playlist filters to its matches"
    );
    assert_eq!(
        h.window
            .get_tracks()
            .row_data(0)
            .map(|r| r.title.to_string()),
        Some("Rock One".to_string())
    );

    // Delete: selection resets to the whole library.
    h.window.invoke_delete_smart_playlist(-smart.id);
    assert_eq!(
        h.window.get_selected_playlist(),
        -1,
        "selection resets after delete"
    );
    assert_eq!(
        h.window.get_tracks().row_count(),
        3,
        "whole library is visible again after deleting the smart playlist"
    );

    // Album tag editor: batch mode lists the album's songs, and picking a
    // song's tag button switches to editing only that song's metadata.
    let album_idx = (0..h.window.get_albums().row_count())
        .find(|&i| {
            h.window
                .get_albums()
                .row_data(i)
                .map(|a| a.name.as_str() == "Browse Album")
                .unwrap_or(false)
        })
        .expect("Browse Album must be in the albums model") as i32;
    h.window.invoke_edit_tags_for_album(album_idx);
    assert!(
        h.window.get_tag_editor_batch_mode(),
        "album edit opens in batch mode"
    );
    assert_eq!(
        h.window.get_tag_editor_batch_track_names().row_count(),
        3,
        "batch editor lists every song on the album"
    );
    h.window.invoke_tag_editor_edit_batch_track(1);
    assert!(
        !h.window.get_tag_editor_batch_mode(),
        "picking a song switches the editor to that song only"
    );
    assert_eq!(
        h.window.get_tag_editor_batch_track_names().row_count(),
        3,
        "the album rows now feed the in-context song picker"
    );

    // Album walk: Prev/Next move through the album's songs, stop at the
    // ends, refuse while edits are unsaved, and Back returns to batch.
    assert!(
        h.window.get_tag_editor_in_batch_context(),
        "a song opened from the album list carries batch context"
    );
    assert_eq!(h.window.get_tag_editor_batch_index(), 1);
    assert_eq!(h.window.get_tag_editor_batch_total(), 3);
    h.window.invoke_tag_editor_batch_next();
    assert_eq!(
        h.window.get_tag_editor_batch_index(),
        2,
        "Next walks forward"
    );
    h.window.invoke_tag_editor_batch_next();
    assert_eq!(
        h.window.get_tag_editor_batch_index(),
        2,
        "Next stops at the last song"
    );
    h.window.set_tag_editor_is_dirty(true);
    h.window.invoke_tag_editor_batch_prev();
    assert_eq!(
        h.window.get_tag_editor_batch_index(),
        2,
        "navigation refuses while edits are unsaved"
    );
    h.window.set_tag_editor_is_dirty(false);
    h.window.invoke_tag_editor_batch_back();
    assert!(
        h.window.get_tag_editor_batch_mode(),
        "Back returns to album batch mode"
    );

    // Song picker: rows carry full-album indices, the filter narrows by
    // title/artist without losing positions, and clicking a filtered row
    // jumps straight to that song (with the picker closing behind it).
    h.window.invoke_tag_editor_edit_batch_track(1);
    assert!(h.window.get_tag_editor_in_batch_context());
    let rows = h.window.get_tag_editor_batch_track_names();
    assert_eq!(rows.row_count(), 3, "picker lists every song on the album");
    assert!(
        rows.row_data(1).map(|r| r.current).unwrap_or(false),
        "the open song is marked current"
    );
    // Album order is the library's, not the fixture's insertion order, so
    // find the jazz row's full-album index before filtering.
    let jazz_idx = (0..rows.row_count())
        .find(|&i| {
            rows.row_data(i)
                .map(|r| r.label.to_lowercase().contains("jazz"))
                .unwrap_or(false)
        })
        .and_then(|i| rows.row_data(i).map(|r| r.index))
        .expect("jazz track is in the album list");
    h.window
        .invoke_tag_editor_batch_filter_changed("JAZZ".into());
    let rows = h.window.get_tag_editor_batch_track_names();
    assert_eq!(rows.row_count(), 1, "filter narrows to the jazz track");
    assert_eq!(
        rows.row_data(0).map(|r| r.index).unwrap_or(-1),
        jazz_idx,
        "filtered rows keep their full-album index"
    );
    h.window.set_tag_editor_batch_picker_open(true);
    h.window.invoke_tag_editor_batch_filter_changed("".into());
    assert_eq!(
        h.window.get_tag_editor_batch_track_names().row_count(),
        3,
        "clearing the filter restores the full album"
    );
    // Direct jump from inside the picker: the current row re-opens and
    // the picker closes behind it.
    let target = h
        .window
        .get_tag_editor_batch_track_names()
        .row_data(0)
        .map(|r| r.index)
        .unwrap_or(-1);
    h.window.invoke_tag_editor_edit_batch_track(target);
    assert_eq!(
        h.window.get_tag_editor_batch_index(),
        target,
        "jump lands on the picked song"
    );
    assert!(
        !h.window.get_tag_editor_batch_picker_open(),
        "jumping closes the picker"
    );
    // Return to batch mode so the assertions below (written for the
    // post-Back state) still hold.
    h.window.invoke_tag_editor_batch_back();
    assert!(!h.window.get_tag_editor_in_batch_context());
    assert_eq!(
        h.window.get_tag_editor_batch_track_names().row_count(),
        3,
        "batch list is back with every song"
    );

    // Browse detail: "Smart playlist" turns the Rock genre group into a
    // smart playlist and lands on Tracks filtered by it.
    h.window.invoke_browse_mode_changed(0);
    let rock_group_idx = (0..h.window.get_browse_groups().row_count())
        .find(|&i| {
            h.window
                .get_browse_groups()
                .row_data(i)
                .map(|g| g.name.as_str() == "Rock")
                .unwrap_or(false)
        })
        .expect("Rock group exists") as i32;
    h.window.invoke_select_browse_group(rock_group_idx);
    h.window.invoke_create_smart_from_browse();
    assert_eq!(h.window.get_active_tab(), 0, "lands on the Tracks tab");
    assert!(
        h.window.get_selected_playlist() < 0,
        "a smart playlist is the active filter"
    );
    assert_eq!(
        h.window.get_tracks().row_count(),
        2,
        "the genre smart playlist contains exactly the rock tracks"
    );
}

fn run_test_favorite_heart_workflow() {
    let h = TestHarness::new("favorite-heart");
    let root = h.temp_dir.join("library");
    std::fs::create_dir_all(&root).unwrap();

    let mk_track = |file: &str, title: &str| {
        let audio = root.join(file);
        write_test_wav(&audio, 8000, 1, 6.0);
        Track {
            audio_path: audio.to_str().unwrap().into(),
            lrc_path: audio.with_extension("lrc").to_str().unwrap().into(),
            artist: "Heart Artist".into(),
            title: title.into(),
            album: "Heart Album".into(),
            duration_seconds: Some(6.0),
            status: LyricsStatus::Synced,
            mtime: None,
            last_checked: None,
            suspicious_reason: None,
            lyrics_offset_ms: 0,
            audit_approved: false,
        }
    };
    let track_a = mk_track("a.wav", "Heart A");
    let track_b = mk_track("b.wav", "Heart B");
    for t in [&track_a, &track_b] {
        std::fs::write(&t.lrc_path, "[00:01.00]Line one\n[00:03.00]Line two").unwrap();
    }

    let db = open_database().unwrap();
    db.add_directory(root.to_str().unwrap()).unwrap();
    db.upsert_tracks(&[track_a.clone(), track_b.clone()])
        .unwrap();
    load_library_into_ui(&h.window, &h.app_state, &h.art_loader);

    let row_of = |path: &str| {
        (0..h.window.get_tracks().row_count())
            .find(|&i| {
                h.window
                    .get_tracks()
                    .row_data(i)
                    .map(|row| row.path.as_str() == path)
                    .unwrap_or(false)
            })
            .expect("track must be listed") as i32
    };
    let row_a = row_of(&track_a.audio_path);
    let row_b = row_of(&track_b.audio_path);

    h.window.invoke_play_track(row_a);
    assert!(!h.window.get_current_is_favorite(), "A starts unfavorited");

    h.window.invoke_toggle_favorite(row_a);
    assert!(
        h.window.get_current_is_favorite(),
        "favoriting the playing song lights the bottom-bar heart"
    );
    assert!(
        h.window
            .get_tracks()
            .row_data(row_a as usize)
            .map(|row| row.is_favorite)
            .unwrap_or(false),
        "the favorited row shows its heart"
    );

    h.window.invoke_play_track(row_b);
    assert!(
        !h.window.get_current_is_favorite(),
        "the heart must clear when another song plays"
    );
    assert!(
        !h.window
            .get_tracks()
            .row_data(row_b as usize)
            .map(|row| row.is_favorite)
            .unwrap_or(false),
        "the other row stays unfavorited"
    );

    h.window.invoke_play_track(row_a);
    assert!(
        h.window.get_current_is_favorite(),
        "the heart returns when the favorited song plays again"
    );

    h.window.invoke_toggle_favorite(row_a);
    assert!(
        !h.window.get_current_is_favorite(),
        "unfavoriting the playing song clears the bottom-bar heart"
    );
    assert!(
        !h.window
            .get_tracks()
            .row_data(row_a as usize)
            .map(|row| row.is_favorite)
            .unwrap_or(true),
        "unfavoriting also clears the heart on the track row itself"
    );

    // The unfavorite must persist: a reload reads favorites back from the
    // DB, catching writes that raced or never landed.
    load_library_into_ui(&h.window, &h.app_state, &h.art_loader);
    let row_a_reloaded = row_of(&track_a.audio_path);
    assert!(
        !h.window
            .get_tracks()
            .row_data(row_a_reloaded as usize)
            .map(|row| row.is_favorite)
            .unwrap_or(true),
        "an unfavorited song stays unfavorited after a library reload"
    );

    // Star ratings ride the same synchronous path: set on the playing
    // song's row, they light the player-bar stars, clear when another
    // song plays, and survive a library reload (db is the source of
    // truth). Clearing (0) removes the rating everywhere.
    let row_of = |path: &str| {
        (0..h.window.get_tracks().row_count())
            .find(|&i| {
                h.window
                    .get_tracks()
                    .row_data(i)
                    .map(|row| row.path.as_str() == path)
                    .unwrap_or(false)
            })
            .expect("track must be listed") as i32
    };
    let row_a = row_of(&track_a.audio_path);
    let row_b = row_of(&track_b.audio_path);

    assert_eq!(h.window.get_current_rating(), 0, "A starts unrated");
    h.window.invoke_set_rating(row_a, 5);
    assert_eq!(
        h.window.get_current_rating(),
        5,
        "rating the playing song lights the player-bar stars"
    );
    assert_eq!(
        h.window
            .get_tracks()
            .row_data(row_a as usize)
            .map(|row| row.rating)
            .unwrap_or(-1),
        5,
        "the rated row shows its stars"
    );

    h.window.invoke_play_track(row_b);
    assert_eq!(
        h.window.get_current_rating(),
        0,
        "stars clear when an unrated song plays"
    );
    h.window.invoke_set_rating(row_b, 2);

    // ★ Rated filter (index 10) shows only rated tracks.
    h.window.invoke_filter_changed(10);
    let listed: Vec<String> = (0..h.window.get_tracks().row_count())
        .filter_map(|i| {
            h.window
                .get_tracks()
                .row_data(i)
                .map(|r| r.path.to_string())
        })
        .collect();
    assert_eq!(listed.len(), 2, "both tracks are rated, so both list");
    h.window.invoke_filter_changed(0);

    // Rating must persist across a reload, like favorites.
    load_library_into_ui(&h.window, &h.app_state, &h.art_loader);
    let row_a_reloaded = row_of(&track_a.audio_path);
    assert_eq!(
        h.window
            .get_tracks()
            .row_data(row_a_reloaded as usize)
            .map(|row| row.rating)
            .unwrap_or(-1),
        5,
        "a 5-star rating survives a library reload"
    );

    // Clearing works: player-bar stars update too.
    h.window.invoke_play_track(row_a_reloaded);
    h.window.invoke_set_current_rating(0);
    assert_eq!(
        h.window.get_current_rating(),
        0,
        "clearing empties the stars"
    );
    assert_eq!(
        h.window
            .get_tracks()
            .row_data(row_a_reloaded as usize)
            .map(|row| row.rating)
            .unwrap_or(-1),
        0,
        "the row clears as well"
    );
    assert_eq!(
        open_database()
            .unwrap()
            .rating_of(&track_a.audio_path)
            .unwrap(),
        0,
        "the cleared rating persists in the database"
    );

    // Recently played strip: distinct songs, newest first, and a card
    // click (play by path) starts that song. Recents are seeded directly
    // (headless CI has no audio device, so the played_ok path that bumps
    // recents in-session never fires there); the strip builder itself is
    // what is exercised here.
    {
        let mut state = h.app_state.lock().unwrap();
        crate::library_model::note_track_played(&mut state, &track_a.audio_path);
        crate::library_model::note_track_played(&mut state, &track_b.audio_path);
        crate::library_model::refresh_recent_strip(&h.window, &state, &h.art_loader);
    }
    let recent_rows: Vec<(String, String)> = (0..h.window.get_recent_tracks().row_count())
        .filter_map(|i| {
            h.window
                .get_recent_tracks()
                .row_data(i)
                .map(|r| (r.path.to_string(), r.when.to_string()))
        })
        .collect();
    assert_eq!(
        recent_rows.len(),
        2,
        "the strip lists both played songs (got {recent_rows:?})"
    );
    assert_eq!(
        recent_rows[0].0, track_b.audio_path,
        "the most recently played song leads the strip"
    );
    assert!(
        !recent_rows[0].1.is_empty(),
        "cards carry a relative-time label"
    );

    // Playing a strip card by path re-stamps the now-playing state.
    h.window
        .invoke_play_by_path(track_a.audio_path.clone().into());
    assert_eq!(
        h.window.get_playing_path().as_str(),
        track_a.audio_path.as_str(),
        "play-by-path actually starts the picked song"
    );

    // Radio toggle flips both mirrors (player-bar pill + AppState the
    // auto-advance reads); the settings write happens on a worker.
    let before = h.window.get_radio_mode();
    h.window.invoke_toggle_radio();
    assert_eq!(
        h.window.get_radio_mode(),
        !before,
        "pill reflects the toggle"
    );
    assert_eq!(
        h.app_state.lock().unwrap().radio_mode,
        !before,
        "AppState mirrors the toggle for auto-advance"
    );
    h.window.invoke_toggle_radio();
    assert_eq!(h.window.get_radio_mode(), before, "toggling again restores");
}

/// Drives the Lyrics Editor end to end: both modes, every line action, the mode
/// round trip, and saving to disk. Visual-only bugs (a new blank line that never
/// appears, a save that quietly loses edits) can only be caught through the
/// same callbacks the UI invokes.
fn run_test_lyrics_editor_workflow() {
    let h = TestHarness::new("editor");
    let root = h.temp_dir.join("library");
    std::fs::create_dir_all(&root).unwrap();

    let mk_track = |file: &str, title: &str, status: LyricsStatus| {
        let audio = root.join(file);
        write_test_wav(&audio, 8000, 1, 6.0);
        let mtime = std::fs::metadata(&audio)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64());
        Track {
            audio_path: audio.to_str().unwrap().into(),
            lrc_path: audio.with_extension("lrc").to_str().unwrap().into(),
            artist: "Editor Artist".into(),
            title: title.into(),
            album: "Editor Album".into(),
            duration_seconds: Some(6.0),
            status,
            mtime,
            last_checked: None,
            suspicious_reason: None,
            lyrics_offset_ms: 0,
            audit_approved: false,
        }
    };

    let plain_track = mk_track("plain.wav", "Plain Song", LyricsStatus::Plain);
    let synced_track = mk_track("synced.wav", "Synced Song", LyricsStatus::Synced);
    std::fs::write(
        &plain_track.lrc_path,
        "First plain line\nSecond plain line\nThird plain line",
    )
    .unwrap();
    let initial_synced =
        "[00:01.00]First synced line\n[00:03.00]Second synced line\n[00:05.00]Third synced line";
    std::fs::write(&synced_track.lrc_path, initial_synced).unwrap();

    let db = open_database().unwrap();
    db.add_directory(root.to_str().unwrap()).unwrap();
    db.upsert_tracks(&[plain_track.clone(), synced_track.clone()])
        .unwrap();
    load_library_into_ui(&h.window, &h.app_state, &h.art_loader);

    let plain_row = (0..h.window.get_tracks().row_count())
        .find(|&i| {
            h.window
                .get_tracks()
                .row_data(i)
                .map(|row| row.path.as_str() == plain_track.audio_path)
                .unwrap_or(false)
        })
        .expect("the plain track must be listed") as i32;
    let synced_row = (0..h.window.get_tracks().row_count())
        .find(|&i| {
            h.window
                .get_tracks()
                .row_data(i)
                .map(|row| row.path.as_str() == synced_track.audio_path)
                .unwrap_or(false)
        })
        .expect("the synced track must be listed") as i32;

    // --- Plain track: every line action -------------------------------
    h.window.invoke_edit_lyrics_for_track(plain_row);
    assert!(h.window.get_editor_open());
    assert_eq!(
        h.window.get_editor_mode(),
        0,
        "plain lyrics open in Plain mode"
    );
    assert!(!h.window.get_editor_is_dirty());
    assert!(!h.window.get_editor_status_is_error());
    assert_eq!(h.window.get_editor_plain_lines().row_count(), 3);

    // "+ Add Line" used to append text that `str::lines()` dropped, so the list
    // never grew. Both the text and the row model must gain that blank line.
    h.window.invoke_editor_add_plain_line();
    assert!(h.window.get_editor_is_dirty());
    assert_eq!(h.window.get_editor_plain_lines().row_count(), 4);
    assert_eq!(
        h.window.get_editor_plain_text().to_string(),
        "First plain line\nSecond plain line\nThird plain line\n"
    );
    let added = h.window.get_editor_plain_lines().row_data(3).unwrap();
    assert_eq!(added.line_number, 4);
    assert_eq!(added.text.as_str(), "");

    h.window
        .invoke_editor_edit_plain_line(3, "Fourth plain line".into());
    assert_eq!(
        h.window.get_editor_plain_text().to_string(),
        "First plain line\nSecond plain line\nThird plain line\nFourth plain line"
    );

    h.window.invoke_editor_delete_plain_line(1);
    assert_eq!(h.window.get_editor_plain_lines().row_count(), 3);
    assert_eq!(
        h.window
            .get_editor_plain_lines()
            .row_data(1)
            .unwrap()
            .text
            .as_str(),
        "Third plain line"
    );

    h.window
        .invoke_editor_plain_text_changed("Alpha\nBeta".into());
    assert_eq!(h.window.get_editor_plain_lines().row_count(), 2);
    assert_eq!(h.window.get_editor_plain_text().to_string(), "Alpha\nBeta");

    h.window
        .invoke_editor_apply_freeform_text("Alpha\nBeta\n".into());
    // The trailing empty line is a real line the user can type into.
    assert_eq!(h.window.get_editor_plain_lines().row_count(), 3);
    assert_eq!(
        h.window
            .get_editor_plain_lines()
            .row_data(2)
            .unwrap()
            .text
            .as_str(),
        ""
    );

    // --- Mode round trip: Synced -> Plain -> edit -> Synced ------------
    h.window.invoke_editor_convert_mode(1);
    assert_eq!(h.window.get_editor_mode(), 1);
    let converted = h.window.get_editor_synced_lines();
    assert_eq!(
        converted.row_count(),
        2,
        "blank lines never become timed lines"
    );
    assert_eq!(converted.row_data(0).unwrap().timestamp, 0.0);
    assert_eq!(converted.row_data(1).unwrap().timestamp, 3.0);

    // Retime and rewrite in Synced mode. There is no audition engine in a
    // headless run, so Set time stamps from the seeked playhead.
    h.window.invoke_editor_seek(1.5);
    h.window.invoke_editor_set_line_time(0);
    h.window.invoke_editor_nudge_line_time(0, 2.0);
    h.window.invoke_editor_shift_all(0.5);
    h.window
        .invoke_editor_edit_line_text(1, "Beta edited".into());
    let retimed = h.window.get_editor_synced_lines();
    let first_ts = retimed.row_data(0).unwrap().timestamp;
    let second_ts = retimed.row_data(1).unwrap().timestamp;
    // Set time -> 1.5, nudge +2.0 -> 3.5, shift all +0.5 -> 4.0.
    assert!(
        (first_ts - 4.0).abs() < 1e-4,
        "unexpected first timestamp {first_ts}"
    );
    assert!(
        (second_ts - 3.5).abs() < 1e-4,
        "shift-all must move every line"
    );

    // Back to Plain: the text edit must be visible in the plain view.
    h.window.invoke_editor_convert_mode(0);
    assert_eq!(h.window.get_editor_mode(), 0);
    assert_eq!(
        h.window.get_editor_plain_text().to_string(),
        "Alpha\nBeta edited"
    );

    // Plain edit, then back to Synced: the retimed line keeps its timestamp.
    h.window
        .invoke_editor_edit_plain_line(0, "Alpha edited".into());
    h.window.invoke_editor_convert_mode(1);
    let round_trip = h.window.get_editor_synced_lines();
    assert_eq!(round_trip.row_count(), 2);
    assert_eq!(
        round_trip.row_data(0).unwrap().text.as_str(),
        "Alpha edited"
    );
    assert_eq!(round_trip.row_data(1).unwrap().text.as_str(), "Beta edited");
    assert!(
        (round_trip.row_data(0).unwrap().timestamp - first_ts).abs() < 1e-4,
        "converting Plain -> Synced must preserve the timestamps that already exist"
    );
    assert!((round_trip.row_data(1).unwrap().timestamp - second_ts).abs() < 1e-4);

    // Save, then switch back and forth: a no-op conversion must not claim the
    // file is dirty again.
    h.window.invoke_editor_save();
    assert!(!h.window.get_editor_is_dirty());
    assert!(!h.window.get_editor_status_is_error());
    let saved_synced = std::fs::read_to_string(&plain_track.lrc_path).unwrap();
    assert!(saved_synced.contains("] Alpha edited"));
    assert!(saved_synced.contains("] Beta edited"));

    h.window.invoke_editor_convert_mode(0);
    h.window.invoke_editor_convert_mode(1);
    let post_save = h.window.get_editor_synced_lines();
    assert_eq!(post_save.row_data(0).unwrap().text.as_str(), "Beta edited");
    assert_eq!(post_save.row_data(0).unwrap().timestamp, second_ts);
    assert_eq!(post_save.row_data(1).unwrap().text.as_str(), "Alpha edited");
    assert_eq!(post_save.row_data(1).unwrap().timestamp, first_ts);
    assert!(
        !h.window.get_editor_is_dirty(),
        "a no-op mode switch must not mark the editor dirty"
    );

    // --- Synced track: line actions and chronological save -------------
    h.window.invoke_editor_close();
    h.window.invoke_edit_lyrics_for_track(synced_row);
    assert_eq!(h.window.get_editor_mode(), 1);
    assert_eq!(h.window.get_editor_synced_lines().row_count(), 3);

    h.window.invoke_editor_seek(2.0);
    assert!((h.window.get_editor_current_time() - 2.0).abs() < 1e-4);

    h.window
        .invoke_editor_edit_line_text(0, "First synced line (edited)".into());
    h.window.invoke_editor_add_line();
    assert_eq!(h.window.get_editor_synced_lines().row_count(), 4);
    h.window.invoke_editor_delete_line(3);
    assert_eq!(h.window.get_editor_synced_lines().row_count(), 3);

    // Stamp the first line at the very end of the song: the working order is now
    // [6.0, 2.0, 3.0] and saving has to write it chronologically.
    h.window.invoke_editor_seek(6.0);
    h.window.invoke_editor_set_line_time(0);
    h.window.invoke_editor_save();
    assert!(!h.window.get_editor_is_dirty());
    assert!(!h.window.get_editor_status_is_error());
    let saved = std::fs::read_to_string(&synced_track.lrc_path).unwrap();
    let saved_lines: Vec<&str> = saved.lines().collect();
    assert_eq!(saved_lines.len(), 3);
    assert!(
        saved_lines[0].starts_with("[00:02.00]"),
        "the earliest timestamp must be written first: {saved_lines:?}"
    );
    assert!(saved_lines[2].ends_with("First synced line (edited)"));
    let saved_timestamps: Vec<f64> = lyrics_core::parse_timestamps(&saved);
    assert_eq!(saved_timestamps, vec![2.0, 3.0, 6.0]);
    assert!(
        saved_timestamps.windows(2).all(|pair| pair[0] <= pair[1]),
        "saved LRC must be chronological: {saved_timestamps:?}"
    );
    let rows = h.window.get_editor_synced_lines();
    assert_eq!(
        rows.row_data(0).unwrap().text.as_str(),
        "New lyric line",
        "the editor list must be resorted to match the saved file order"
    );
    assert_eq!(
        rows.row_data(2).unwrap().text.as_str(),
        "First synced line (edited)"
    );

    let stored = db.track(&synced_track.audio_path).unwrap().unwrap();
    assert_eq!(stored.status, LyricsStatus::Synced);

    // --- The current playing track refreshes its lyrics panel ----------
    h.audio.lock().unwrap().current_path = Some(synced_track.audio_path.clone());
    h.window.invoke_editor_save();
    assert!(!h.window.get_editor_is_dirty());
    assert!(!h.window.get_editor_status_is_error());
    match h.window.get_lyrics_status().as_str() {
        "synced" => {}
        other => panic!("the lyrics panel must show the saved lyrics, got {other:?}"),
    }
    let panel: Vec<String> = (0..h.window.get_lyrics_lines().row_count())
        .filter_map(|i| h.window.get_lyrics_lines().row_data(i))
        .map(|line| line.text.to_string())
        .collect();
    assert!(
        panel
            .iter()
            .any(|line| line.contains("First synced line (edited)")),
        "the refreshed lyrics panel must show the edited line: {panel:?}"
    );

    // --- Save failures are reported as errors --------------------------
    h.window.invoke_editor_close();
    h.window.invoke_edit_lyrics_for_track(synced_row);
    h.window.invoke_editor_close();

    // Saving with no open track is the only reachable failure here: the editor
    // must say so in red instead of the green "Saved" styling.
    h.window.invoke_editor_save();
    assert!(h.window.get_editor_status_is_error());
    assert!(h
        .window
        .get_editor_status_message()
        .to_string()
        .contains("No track"));

    // --- Plain save keeps the plain text verbatim ----------------------
    h.window.invoke_editor_close();
    h.window.invoke_edit_lyrics_for_track(plain_row);
    h.window.invoke_editor_convert_mode(0);
    h.window
        .invoke_editor_apply_freeform_text("Line one\n\nLine three".into());
    h.window.invoke_editor_save();
    assert!(!h.window.get_editor_is_dirty());
    assert!(!h.window.get_editor_status_is_error());
    assert_eq!(
        std::fs::read_to_string(&plain_track.lrc_path).unwrap(),
        "Line one\n\nLine three"
    );
    let stored_plain = db.track(&plain_track.audio_path).unwrap().unwrap();
    assert_eq!(stored_plain.status, LyricsStatus::Plain);

    h.window.invoke_editor_close();
    assert!(!h.window.get_editor_open());
}

fn run_test_delete_lyrics() {
    let h = TestHarness::new("delete_lyrics");

    let music_dir = h.temp_dir.join("music");
    std::fs::create_dir_all(&music_dir).unwrap();

    let mut tracks = Vec::new();
    for (stem, approved, offset) in [
        ("Alpha", true, 500i64),
        ("Beta", false, 0),
        ("Gamma", false, 0),
    ] {
        let audio_path = music_dir.join(format!("Artist - {stem}.wav"));
        let lrc_path = music_dir.join(format!("Artist - {stem}.lrc"));
        write_test_wav(&audio_path, 8000, 1, 5.0);
        std::fs::write(
            &lrc_path,
            "[00:00.00]First line\n[00:02.00]Second line\n[00:04.00]Third line",
        )
        .unwrap();
        tracks.push(Track {
            audio_path: audio_path.to_str().unwrap().to_string(),
            lrc_path: lrc_path.to_str().unwrap().to_string(),
            artist: "Artist".into(),
            title: stem.into(),
            album: "Album".into(),
            duration_seconds: Some(5.0),
            status: LyricsStatus::Synced,
            mtime: None,
            last_checked: None,
            suspicious_reason: None,
            lyrics_offset_ms: offset,
            audit_approved: approved,
        });
    }

    let db = open_database().unwrap();
    db.upsert_tracks(&tracks).unwrap();
    load_library_into_ui(&h.window, &h.app_state, &h.art_loader);
    assert_eq!(h.window.get_health_missing_count(), 0);

    // Row index of a track in the list the views are actually showing.
    let row_of = |audio_path: &str| -> i32 {
        let s = h.app_state.lock().unwrap();
        s.filtered_tracks
            .iter()
            .position(|&idx| s.all_tracks[idx].audio_path == audio_path)
            .expect("track is in the filtered list") as i32
    };

    // TracksView: delete the approved song with an offset straight from its row.
    let alpha = &tracks[0];
    h.window
        .invoke_delete_track_lyrics(row_of(&alpha.audio_path));
    crate::ui_snapshot::settle(30);
    assert!(
        !Path::new(&alpha.lrc_path).exists(),
        "the .lrc file must be removed from disk"
    );
    let stored = db.track(&alpha.audio_path).unwrap().unwrap();
    assert_eq!(stored.status, LyricsStatus::Missing);
    assert!(
        !stored.audit_approved,
        "deleting lyrics clears the approval"
    );
    assert_eq!(
        stored.lyrics_offset_ms, 0,
        "deleting lyrics clears the offset"
    );
    assert_eq!(h.window.get_health_missing_count(), 1);
    let action_status = h.window.get_lyrics_action_status();
    assert!(action_status.as_str().starts_with("Deleted lyrics for"));
    let track_rows = h.window.get_tracks();
    let ui_alpha = (0..track_rows.row_count())
        .find(|&i| track_rows.row_data(i).unwrap().path.as_str() == alpha.audio_path)
        .and_then(|i| track_rows.row_data(i))
        .expect("the track is still listed");
    assert_eq!(ui_alpha.status.as_str(), "missing");

    let health_rows = h.window.get_health_issues();
    let ui_health = (0..health_rows.row_count())
        .find(|&i| health_rows.row_data(i).unwrap().path.as_str() == alpha.audio_path)
        .and_then(|i| health_rows.row_data(i))
        .expect("the deleted song is still listed in Health");
    assert_eq!(ui_health.status.as_str(), "missing");

    // HealthView: delete a second song by path, like the row action does.
    let beta = &tracks[1];
    h.window
        .invoke_health_delete_lyrics_by_path(beta.audio_path.clone().into());
    crate::ui_snapshot::settle(30);
    assert!(!Path::new(&beta.lrc_path).exists());
    assert_eq!(
        db.track(&beta.audio_path).unwrap().unwrap().status,
        LyricsStatus::Missing
    );
    assert_eq!(h.window.get_health_missing_count(), 2);

    // SideLyricsPanel: load the third song, then delete what the panel shows.
    let gamma = &tracks[2];
    h.window.set_lyrics_visible(true);
    h.window.invoke_select_track(row_of(&gamma.audio_path));
    crate::ui_snapshot::settle(50);
    assert_eq!(h.window.get_lyrics_status().as_str(), "synced");

    h.window.invoke_delete_current_lyrics();
    crate::ui_snapshot::settle(30);
    assert!(!Path::new(&gamma.lrc_path).exists());
    assert_eq!(
        h.window.get_lyrics_status().as_str(),
        "missing",
        "the open panel must switch to missing"
    );
    assert!(h.window.get_lyrics_visible(), "the panel must stay open");
    assert_eq!(h.window.get_health_missing_count(), 3);

    let stored = db.track(&gamma.audio_path).unwrap().unwrap();
    assert_eq!(stored.status, LyricsStatus::Missing);
    assert_eq!(stored.lyrics_offset_ms, 0);
    assert!(!stored.audit_approved);
}

/// Every remaining top-level callback must be wired and must survive being fired
/// without a display, without a network and without a playing track. Dead handlers
/// are exactly what a user hits first: buttons that do nothing, or buttons that
/// take the process down.
fn run_test_every_action_is_wired() {
    let h = TestHarness::new("all_actions");
    let root = seed_two_album_library(&h);

    // Transport with nothing loaded: must be inert, not fatal.
    h.window.invoke_play_pause();
    h.window.invoke_forward();
    h.window.invoke_rewind();
    h.window.invoke_fetch_current_lyrics();
    assert!(!h.window.get_lyrics_action_is_busy());
    h.window.invoke_identify_current_track();
    assert!(!h.window.get_lyrics_is_identifying());
    assert!(!h.window.get_lyrics_action_is_busy());
    h.window.invoke_replace_lyrics();
    assert!(!h.window.get_lyrics_action_is_busy());
    assert!(!h.window.get_lyrics_action_status().is_empty());
    h.window.set_chooser_open(true);
    h.window.invoke_chooser_identify_track();
    assert!(!h.window.get_chooser_open());
    assert!(h.window.get_lyrics_visible());
    assert!(!h.window.get_lyrics_is_identifying());
    assert!(!h.window.get_lyrics_action_is_busy());
    h.window.set_lyrics_visible(false);
    h.window.invoke_next_track();
    h.window.invoke_prev_track();

    // Copy lyrics with an empty lyric list, then with real lines. The clipboard
    // itself is unavailable in headless CI, so this asserts the handler runs and
    // reports failure instead of panicking.
    h.window.invoke_copy_lyrics();
    let lines = lyrics_core::parse_lines("[00:01.00]first line\n[00:02.00]second line");
    h.window.set_lyrics_lines(ModelRc::new(VecModel::from(
        lines
            .iter()
            .map(|l| crate::LyricLine {
                timestamp: l.timestamp_seconds as f32,
                text: l.text.clone().into(),
                translation: "".into(),
            })
            .collect::<Vec<_>>(),
    )));
    h.window.invoke_copy_lyrics();

    // Row-level actions on populated models.
    h.window.invoke_play_track(0);
    // Use a deterministic high-confidence filename/tag swap so Identify exercises
    // its async completion path without depending on the network.
    {
        let mut state = h.app_state.lock().expect("lock app state");
        let track_idx = state.filtered_tracks[0];
        let track = &mut state.all_tracks[track_idx];
        track.audio_path = root
            .join("Cold Hart - Passion.mp3")
            .to_string_lossy()
            .into_owned();
        track.lrc_path = root
            .join("Cold Hart - Passion.lrc")
            .to_string_lossy()
            .into_owned();
        track.artist = "Passion".to_string();
        track.title = "Cold Hart".to_string();
    }
    h.window.invoke_identify_track(0);
    drain_until(&h.window, Duration::from_secs(5), |w| {
        !w.get_lyrics_is_identifying() && !w.get_lyrics_action_is_busy()
    });
    let identify_status = h.window.get_lyrics_action_status().to_string();
    assert!(
        identify_status.starts_with("Match found:")
            || identify_status.starts_with("Tags already look correct"),
        "unexpected Identify result: {identify_status}"
    );
    // Invalid row is a deterministic terminal Fetch path and still proves the
    // populated-table callback cannot leave the shared busy state stuck.
    h.window.invoke_fetch_track(999);
    assert!(!h.window.get_lyrics_action_is_busy());
    assert_eq!(
        h.window.get_lyrics_action_status().to_string(),
        "No track selected."
    );

    h.window.invoke_choose_lyrics_for_track(0);
    assert!(h.window.get_chooser_open());
    // Auditioning must be inert-but-safe even without an audio device.
    h.window.invoke_chooser_toggle_preview();
    h.window.invoke_chooser_seek_preview(0.5);
    h.window.invoke_chooser_toggle_preview();
    h.window.invoke_chooser_custom_search(
        "Test Title".into(),
        "Test Artist".into(),
        "Test Album".into(),
        "lrclib".into(),
    );
    assert_eq!(h.window.get_chooser_track_title().as_str(), "Test Title");
    h.window.invoke_chooser_close();
    assert!(!h.window.get_chooser_open());

    h.window.invoke_health_choose_lyrics_by_path(
        root.join("Cold Hart - Passion.mp3")
            .to_string_lossy()
            .to_string()
            .into(),
    );
    assert!(h.window.get_chooser_open());
    h.window.invoke_chooser_close();
    assert!(!h.window.get_chooser_open());

    // Lyrics Editor invocation
    h.window.invoke_edit_lyrics_for_track(0);
    assert!(h.window.get_editor_open());
    h.window.invoke_editor_close();
    assert!(!h.window.get_editor_open());

    h.window.invoke_edit_lyrics_by_path(
        root.join("Cold Hart - Passion.mp3")
            .to_string_lossy()
            .to_string()
            .into(),
    );
    assert!(h.window.get_editor_open());
    h.window.invoke_editor_close();
    assert!(!h.window.get_editor_open());

    // Health view controls.
    h.window.invoke_health_view_tab_changed(1);
    assert_eq!(h.window.get_health_active_view_tab(), 1);
    h.window.invoke_health_view_tab_changed(0);
    h.window.invoke_health_filter_changed(1);
    assert_eq!(h.window.get_health_issue_filter(), 1);
    h.window.invoke_health_filter_changed(0);
    h.window.invoke_health_search_changed("anxiety".into());
    h.window.invoke_health_search_changed("".into());
    h.window.invoke_health_re_audit();
    drain_until(&h.window, Duration::from_secs(20), |w| {
        !w.get_health_is_running()
    });
    h.window.invoke_health_toggle_backup(false);
    assert!(!h.window.get_settings_backup_before_overwrite());
    h.window.invoke_health_toggle_backup(true);
    assert!(h.window.get_settings_backup_before_overwrite());
    h.window.invoke_health_cancel_preview();
    assert!(!h.window.get_health_preview_modal_open());
    h.window.invoke_health_pause_resume_batch();
    h.window.invoke_health_resume_batch();
    h.window.invoke_health_stop_batch();
    h.window.invoke_health_dismiss_resumable();
    assert!(!h.window.get_health_has_resumable_job());
    h.window.invoke_health_select_preview_item(0);

    // Approving lyrics must be safe from a row path and with nothing loaded.
    h.window.invoke_health_mark_track_good(
        root.join("Cold Hart - Passion.mp3")
            .to_string_lossy()
            .to_string()
            .into(),
    );
    assert_eq!(
        h.window.get_lyrics_action_status().to_string(),
        "Marked lyrics as good."
    );
    h.window
        .invoke_health_mark_track_good("not-in-the-library.mp3".into());
    assert!(h.window.get_lyrics_action_is_error());
    h.window.invoke_mark_current_lyrics_good();
    assert!(!h.window.get_lyrics_action_is_error());

    // Settings / update plumbing. The update check needs the network; offline it
    // must still leave the "checking" state instead of spinning forever.
    h.window.invoke_check_updates();
    drain_until(&h.window, Duration::from_secs(30), |w| {
        !w.get_updates_checking()
    });
    assert!(
        !h.window.get_updates_checking(),
        "the update check must always finish"
    );

    // Every file the library references is still where the scan found it, and no
    // handler above may have silently deleted or rewritten one.
    assert!(root.exists());
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 3);
}

fn run_test_view_snapshots() {
    let h = TestHarness::new("view_snapshots");
    h.window.set_has_track(true);
    h.window.set_track_title("Cruel Angel's Thesis".into());
    h.window
        .set_track_subtitle("Yoko Takahashi - Evangelion".into());
    h.window.set_duration_text("4:05".into());
    h.window.set_position_text("1:24".into());
    h.window.set_seek_position(0.34);
    h.window.set_volume(0.75);
    h.window.set_is_muted(false);

    h.window.set_lyrics_lines(ModelRc::new(VecModel::from(
        crate::ui_snapshot::worst_case_lyrics(),
    )));
    h.window.set_has_lyrics(true);
    h.window.set_lyrics_status("synced".into());
    h.window.set_active_line_index(2);
    h.window.set_lyrics_offset_ms(100);

    // Populate waveform with 100 sample bars
    let bars: Vec<f32> = (0..100)
        .map(|i| {
            let x = i as f32 / 100.0;
            0.15 + 0.7 * (x * std::f32::consts::PI * 4.0).sin().abs()
        })
        .collect();
    h.window
        .set_waveform_data(ModelRc::new(VecModel::from(bars)));

    // View 1: Now Playing Fullscreen with Synced Lyrics
    h.window.set_now_playing_visible(true);
    h.window.set_queue_visible(false);
    h.window.set_lyrics_visible(false);
    h.window.set_mini_player_mode(false);
    crate::ui_snapshot::save_frame_png("view-08-now-playing-synced-1280", 1280, 820);
    h.window.set_now_playing_visible(false);

    // Setup queue
    h.window.set_queue_tracks(ModelRc::new(VecModel::from(
        crate::ui_snapshot::worst_case_tracks(5),
    )));
    h.window.set_current_queue_index(0);

    // View 2: Queue Drawer
    h.window.set_queue_visible(true);
    crate::ui_snapshot::save_frame_png("view-09-queue-drawer-1280", 1280, 820);
    h.window.set_queue_visible(false);

    // View 3: Side Lyrics Panel
    h.window.set_lyrics_visible(true);
    crate::ui_snapshot::save_frame_png("view-10-lyrics-synced-1280", 1280, 820);
    h.window.set_lyrics_visible(false);

    // View 4: Mini-Player Floating Mode
    h.window.set_mini_player_mode(true);
    crate::ui_snapshot::save_frame_png("view-13-mini-player-1280", 1280, 820);
    h.window.set_mini_player_mode(false);
}
