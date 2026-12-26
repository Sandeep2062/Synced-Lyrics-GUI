//! Headless UI snapshot harness — the app's visual regression gate.
//!
//! Renders the real Slint window with representative sample data using the
//! software renderer, writes a PNG per screen to `target/ui-snapshots/` (so a
//! human can look at what the test saw), and then *asserts* on the rendered
//! pixels via [`crate::ui_audit`].
//!
//! Because CI runs `cargo test --workspace`, every assertion here is a build
//! gate: an unthemed widget or a drifted layout fails the build instead of
//! shipping quietly.
//!
//! Slint's global platform can only be created once per process and only from the
//! thread that initialised it, so this gate is driven from the single window-owning
//! test in `headless_tests` rather than from its own `#[test]`.
//!
//! Run with: `cargo test -p lyrics-desktop test_all_headless_features -- --nocapture`

#![allow(dead_code)]

use crate::ui_audit::{Frame, Island, Rect, Report, FAINT_LUMA};
use crate::{
    ActionListRow, AlbumData, ArtistData, BatchLogEntry, BatchStats, EditorSyncedLine,
    HealthResultLog, HealthTrackRow, LogEntry, LyricLine, MainWindow, MissingTracksLogEntry,
    MissingTracksStats, PreviewDiffItem, ProviderCandidate, ProviderSearchState, TrackData,
};
use slint::platform::software_renderer::{
    MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType,
};
use slint::platform::{Platform, PlatformError, WindowAdapter};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

const WIDTH: u32 = 1280;
const HEIGHT: u32 = 820;
const W: usize = WIDTH as usize;
const H: usize = HEIGHT as usize;

pub(crate) fn assert_stable_lyric_typography() {
    let side = include_str!("../ui/side_lyrics_panel.slint");
    let now = include_str!("../ui/now_playing_view.slint");

    assert!(
        side.matches("font-size: 17px;").count() >= 3,
        "sidebar synchronized lyric rows must use fixed 17px typography"
    );
    assert!(
        now.matches("font-size: 22px;").count() >= 3,
        "Now Playing synchronized lyric rows must use fixed 22px typography"
    );
    assert!(
        side.matches("font-weight: 600;").count() >= 3,
        "sidebar synchronized lyric rows must retain weight 600"
    );
    assert!(
        now.matches("font-weight: 600;").count() >= 3,
        "Now Playing synchronized lyric rows must retain weight 600"
    );

    for (name, source) in [("sidebar", side), ("Now Playing", now)] {
        assert!(
            !source.contains("font-size: idx == root.active-line-index"),
            "{name} must not change synchronized lyric size for the active line"
        );
        assert!(
            !source.contains("animate color, font-size"),
            "{name} must not animate synchronized lyric font size"
        );
    }
}

thread_local! {
    static WINDOW: RefCell<Option<Rc<MinimalSoftwareWindow>>> = const { RefCell::new(None) };
}

pub(crate) fn window() -> Rc<MinimalSoftwareWindow> {
    WINDOW.with(|w| {
        let mut b = w.borrow_mut();
        if b.is_none() {
            *b = Some(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer));
        }
        b.as_ref().unwrap().clone()
    })
}

/// Virtual "time since start" so animation frames can be sampled deterministically.
static NOW_MS: AtomicU64 = AtomicU64::new(0);

static EVENT_QUEUE: Mutex<VecDeque<Box<dyn FnOnce() + Send>>> = Mutex::new(VecDeque::new());

#[derive(Clone)]
struct TestEventLoopProxy;

impl slint::platform::EventLoopProxy for TestEventLoopProxy {
    fn quit_event_loop(&self) -> Result<(), slint::EventLoopError> {
        Ok(())
    }

    fn invoke_from_event_loop(
        &self,
        event: Box<dyn FnOnce() + Send>,
    ) -> Result<(), slint::EventLoopError> {
        if let Ok(mut q) = EVENT_QUEUE.lock() {
            q.push_back(event);
        }
        Ok(())
    }
}

pub(crate) struct SnapshotPlatform;

impl Platform for SnapshotPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(window())
    }

    fn duration_since_start(&self) -> Duration {
        Duration::from_millis(NOW_MS.load(Ordering::Relaxed))
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn slint::platform::EventLoopProxy>> {
        Some(Box::new(TestEventLoopProxy))
    }
}

pub(crate) fn ensure_test_platform() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ = slint::platform::set_platform(Box::new(SnapshotPlatform));
    });
}

pub(crate) fn drain_events() {
    loop {
        let ev = {
            let mut q = match EVENT_QUEUE.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            q.pop_front()
        };
        match ev {
            Some(f) => f(),
            None => break,
        }
    }
}

/// Advances the virtual clock so running animations reach (or approach) their
/// target value before the next capture, and drains queued event loop tasks.
pub(crate) fn settle(ms: u64) {
    drain_events();
    NOW_MS.fetch_add(ms, Ordering::Relaxed);
    for _ in 0..4 {
        slint::platform::update_timers_and_animations();
        drain_events();
    }
}

/// Renders the window, writes the PNG for human inspection, audits the frame for
/// unthemed widgets, and hands the frame back for layout assertions.
fn capture_sized(name: &str, width: u32, height: u32, report: &mut Report) -> Frame {
    let window = window();
    window.set_size(slint::PhysicalSize::new(width, height));
    window.dispatch_event(slint::platform::WindowEvent::Resized {
        size: slint::LogicalSize::new(width as f32, height as f32),
    });
    window.request_redraw();
    settle(300);
    slint::platform::update_timers_and_animations();
    let opaque_black = PremultipliedRgbaColor {
        red: 0,
        green: 0,
        blue: 0,
        alpha: 255,
    };
    let mut buffer = vec![opaque_black; (width * height) as usize];

    slint::platform::update_timers_and_animations();
    let rendered = window.draw_if_needed(|renderer| {
        renderer.render(&mut buffer, width as usize);
    });
    assert!(rendered, "{name}: window had no dirty region to render");

    let mut img = image::RgbaImage::new(width, height);
    for (i, px) in buffer.iter().enumerate() {
        img.put_pixel(
            (i as u32) % width,
            (i as u32) / width,
            image::Rgba([px.red, px.green, px.blue, 255]),
        );
    }
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/ui-snapshots");
    std::fs::create_dir_all(&dir).expect("create snapshot dir");
    let path = dir.join(format!("{name}.png"));
    img.save(&path).expect("write snapshot");
    println!("wrote {}", path.display());

    let frame = Frame::new(&buffer, width as usize, height as usize);

    // Every screen, in every state, must be drawn with the app's own theme. A
    // large uniform light-grey region means a platform-themed widget (LineEdit,
    // Slider, CheckBox, ...) leaked through — the defect class this catches.
    if !name.contains("light") {
        let blocks = frame.unthemed_blocks();
        report.require(
            blocks.is_empty(),
            format!(
                "[{name}] {} unthemed light block(s) — a platform-themed widget is bypassing the app theme: {}",
                blocks.len(),
                blocks
                    .iter()
                    .map(|block| block.to_string())
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        );
    }

    frame
}

pub(crate) fn save_frame_png(name: &str, width: u32, height: u32) {
    let window = window();
    window.set_size(slint::PhysicalSize::new(width, height));
    window.dispatch_event(slint::platform::WindowEvent::Resized {
        size: slint::LogicalSize::new(width as f32, height as f32),
    });
    window.request_redraw();
    settle(300);
    slint::platform::update_timers_and_animations();
    let opaque_black = PremultipliedRgbaColor {
        red: 0,
        green: 0,
        blue: 0,
        alpha: 255,
    };
    let mut buffer = vec![opaque_black; (width * height) as usize];
    slint::platform::update_timers_and_animations();
    let rendered = window.draw_if_needed(|renderer| {
        renderer.render(&mut buffer, width as usize);
    });
    if rendered {
        let mut img = image::RgbaImage::new(width, height);
        for (i, px) in buffer.iter().enumerate() {
            img.put_pixel(
                (i as u32) % width,
                (i as u32) / width,
                image::Rgba([px.red, px.green, px.blue, 255]),
            );
        }
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/ui-snapshots");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("{name}.png"));
        let _ = img.save(&path);
        println!("wrote {}", path.display());
    }
}

fn capture(name: &str, report: &mut Report) -> Frame {
    capture_sized(name, WIDTH, HEIGHT, report)
}

pub(crate) fn worst_case_tracks(count: usize) -> Vec<TrackData> {
    let templates: [(&str, &str, &str, &str, &str); 4] = [
        (
            // Exactly 90 chars: CJK + Emoji + Multilingual stress title
            "🎵🔥 殘響散歌 / 鬼滅の刃 遊郭編 音楽鑑賞用超長尺曲名テスト 90-Character Multilingual Extreme Stress Test Title 123456789",
            "Aimer (エメ) & International Symphony Orchestra featuring Koto & Sarangi Ensemble Multilingual 90",
            "Zankyo Sanka / Asa ga Kuru Deluxe Extended Edition with 100 Remastered Bonus Tracks Worldwide 90",
            "04:12",
            "synced",
        ),
        (
            // Exactly 90 chars: Devanagari + Emoji + Folk classical title
            "ॐ नमो भगवते वासुदेवाय - रेशम फिरिरी आधुनिक नेपाली साङ्गीतिक सिर्जना 🎧🚀 90-Character Title 123456789",
            "Narayan Gopal & Aruna Lama / Classical Nepali Folk Ensemble with Traditional Madal Instrument",
            "Geeti Yatra: Golden Memories of Nepali Classic Music - Complete 50th Anniversary Edition",
            "05:43",
            "plain",
        ),
        (
            // Exactly 90 chars: Classical European Long Movement
            "Supercalifragilisticexpialidocious Ultra Symphonic Movement No. 9 in D Minor 90-Chars 1234",
            "Ludwig van Beethoven conducted by Herbert von Karajan with Berlin Philharmonic Orchestra",
            "Beethoven: The Complete 9 Symphonies & Missa Solemnis Legendary Collector's Box Set 1977",
            "03:28",
            "missing",
        ),
        (
            // Exactly 90 chars: Japanese Pop / Light Novel Adaptation
            "🎉💥💖 夜に駆ける (Racing into the Night) YOASOBI Full Novel Music Extended Adaptation 90-Chars 123",
            "YOASOBI (Ayase & ikura) / Sony Music Entertainment Japan High-Resolution Audio Mastering",
            "THE BOOK (Limited Complete Production Edition with Special Binder and Lyrics Illustration)",
            "04:21",
            "suspicious",
        ),
    ];

    (0..count)
        .map(|idx| {
            let (t_title, t_artist, t_album, t_dur, t_status) = templates[idx % templates.len()];
            TrackData {
                path: SharedString::from(format!(
                    "C:\\Music\\{idx:05} - {t_artist} - {t_title}.mp3"
                )),
                artist: SharedString::from(t_artist),
                title: SharedString::from(t_title),
                album: SharedString::from(t_album),
                duration: SharedString::from(t_dur),
                status: SharedString::from(t_status),
                has_lyrics: t_status != "missing",
                cover: if idx < COVERED_ROWS {
                    sample_cover()
                } else {
                    slint::Image::default()
                },
                has_cover: idx < COVERED_ROWS,
                is_favorite: false,
                is_selected: false,
                genre: SharedString::default(),
                year: 0,
                bitrate_kbps: 0,
                has_word_timings: false,
                loudness_lufs: 0.0,
                has_loudness: false,
                play_count: 0,
                rating: 0,
            }
        })
        .collect()
}

fn sample_tracks() -> Vec<TrackData> {
    worst_case_tracks(12)
}

/// Colour of the stand-in artwork. Deliberately unlike any theme colour, so
/// "is a cover painted here?" is a pixel test rather than a guess.
pub const COVER_TINT: [u8; 3] = [219, 39, 119];

/// How many rows of each list get stand-in artwork.
const COVERED_ROWS: usize = 8;

/// A solid-colour image standing in for embedded artwork.
fn sample_cover() -> slint::Image {
    let mut pixels = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(2, 2);
    for pixel in pixels.make_mut_slice() {
        *pixel = slint::Rgba8Pixel {
            r: COVER_TINT[0],
            g: COVER_TINT[1],
            b: COVER_TINT[2],
            a: 255,
        };
    }
    slint::Image::from_rgba8(pixels)
}

fn worst_case_albums() -> Vec<AlbumData> {
    let seeds = [
        (
            "🎵🔥 殘響散歌 / 鬼滅の刃 遊郭編 Deluxe Extended 90-Char Long Album Title Name 1234567890",
            "Aimer (エメ) & International Symphony Orchestra Multilingual 90",
            16,
            14,
        ),
        (
            "ॐ रेशम फिरिरी: नेपाली परम्परागत लोकभाका तथा आधुनिक धुन सङ्ग्रह स्वर्ण जयन्ती 90",
            "Narayan Gopal & Nepali Folk Ensemble with Traditional Madal Instrument",
            12,
            12,
        ),
        (
            "Supercalifragilisticexpialidocious Ultra Symphonic Movement No. 9 in D Minor 90-Chars 1234",
            "Ludwig van Beethoven / Herbert von Karajan Berlin Philharmonic",
            24,
            20,
        ),
        (
            "THE BOOK: Complete Novel-to-Music Audio Production Edition with Lyrics Collection 90-Chars",
            "YOASOBI (Ayase & ikura) / Sony Music Entertainment Japan Mastering",
            10,
            8,
        ),
    ];

    (0..24)
        .map(|idx| {
            let (name, artist, count, synced) = seeds[idx % seeds.len()];
            AlbumData {
                path: SharedString::from(format!("C:\\Music\\{artist}\\{name}\\01.mp3")),
                name: SharedString::from(name),
                artist: SharedString::from(artist),
                track_count: count,
                synced_count: synced,
                cover: if idx < COVERED_ROWS {
                    sample_cover()
                } else {
                    slint::Image::default()
                },
                has_cover: idx < COVERED_ROWS,
            }
        })
        .collect()
}

fn sample_albums() -> Vec<AlbumData> {
    worst_case_albums()
}

fn worst_case_artists() -> Vec<ArtistData> {
    let seeds = [
        (
            "🎵🔥 Aimer (エメ) & International Symphony Orchestra Multilingual Artist Name 90-Chars 1234",
            32,
            4,
            30,
        ),
        (
            "ॐ नारायण गोपाल (Narayan Gopal) - स्वर सम्राट तथा आधुनिक नेपाली साङ्गीतिक स्रष्टा 90",
            48,
            6,
            45,
        ),
        (
            "Ludwig van Beethoven & The Legendary Berlin Philharmonic Orchestra Under Karajan 90-Chars",
            120,
            15,
            110,
        ),
        (
            "YOASOBI (Ayase & ikura) / Sony Music Entertainment High-Resolution Master Audio 90-Chars",
            28,
            3,
            26,
        ),
    ];

    (0..10)
        .map(|idx| {
            let (name, tracks, albums, synced) = seeds[idx % seeds.len()];
            ArtistData {
                name: SharedString::from(name),
                track_count: tracks,
                album_count: albums,
                synced_count: synced,
            }
        })
        .collect()
}

fn sample_artists() -> Vec<ArtistData> {
    worst_case_artists()
}

pub(crate) fn worst_case_lyrics() -> Vec<LyricLine> {
    [
        "🎵 [00:00] 誰が袖に咲く幻花 ただそこに咲く幻花 殘響散歌 鬼滅の刃 遊郭編 90-Chars Title Line 1234",
        "ॐ [00:04] रेशम फिरिरी रेशम फिरिरी उडेर जाउँ कि डाँडामा भञ्ज्याङ रेशम फिरिरी आधुनिक नेपाली धुन",
        "★ [00:08] Supercalifragilisticexpialidocious Ultra Long Wrapped Symphonic Verse Lyric Line 90",
        "💖 [00:12] 沈むように溶けてゆくように 二人だけの空が広がる夜に 夜に駆ける YOASOBI Full Novel",
        "🚀 [00:16] Active Line: Multilingual High-Stress Lyric Line with Emoji 🎵🔥✨ and Devanagari ॐ",
        "🎶 [00:20] The rhythm flows through deep orchestral melodies and ancient Nepalese Sarangi songs",
        "🌟 [00:24] Continuing into the next movement of the composition with extended harmonious chords",
        "🔥 [00:28] Final cadence approaching with vibrant choral voices echoing across the stadium hall",
    ]
    .iter()
    .enumerate()
    .map(|(i, text)| LyricLine {
        timestamp: i as f32 * 4.0,
        text: SharedString::from(*text),
        translation: SharedString::default(),
    })
    .collect()
}

fn sample_lyrics() -> Vec<LyricLine> {
    worst_case_lyrics()
}

fn worst_case_health_issues() -> Vec<HealthTrackRow> {
    vec![
        HealthTrackRow {
            path: SharedString::from("C:\\Music\\01.mp3"),
            title: SharedString::from("🎵🔥 殘響散歌 / 鬼滅の刃 遊郭編 音楽鑑賞用超長尺曲名テスト 90-Character Multilingual Extreme Stress Test Title 123456789"),
            artist: SharedString::from("Aimer (エメ) & International Symphony Orchestra Multilingual 90"),
            album: SharedString::from("Zankyo Sanka Deluxe Extended Edition with 100 Bonus Tracks 90"),
            duration: SharedString::from("04:12"),
            status: SharedString::from("suspicious"),
            category: SharedString::from("wrong_song"),
            category_label: SharedString::from("Wrong Song"),
            reason: SharedString::from("Title mismatch: Tag '殘響散歌' vs LRCLib 'Zankyou Sanka' (Score 72)"),
            is_safe: true,
            suggested_offset_ms: 0,
            cover: sample_cover(),
            has_cover: true,
        },
        HealthTrackRow {
            path: SharedString::from("C:\\Music\\02.mp3"),
            title: SharedString::from("ॐ नमो भगवते वासुदेवाय - रेशम फिरिरी आधुनिक नेपाली साङ्गीतिक सिर्जना 🎧🚀 90-Character Title 123456789"),
            artist: SharedString::from("Narayan Gopal & Classical Nepali Folk Ensemble"),
            album: SharedString::from("Geeti Yatra: Golden Memories Complete 50th Edition"),
            duration: SharedString::from("05:43"),
            status: SharedString::from("suspicious"),
            category: SharedString::from("offset"),
            category_label: SharedString::from("Offset Discrepancy"),
            reason: SharedString::from("LRC timestamps lead audio by ~1450ms across first 8 lyric lines"),
            is_safe: true,
            suggested_offset_ms: 1450,
            cover: sample_cover(),
            has_cover: true,
        },
    ]
}

fn healthy_health_row() -> HealthTrackRow {
    HealthTrackRow {
        path: SharedString::from("C:\\Music\\healthy.mp3"),
        title: SharedString::from("Everything in Its Right Place"),
        artist: SharedString::from("Radiohead"),
        album: SharedString::from("Kid A"),
        duration: SharedString::from("04:11"),
        status: SharedString::from("synced"),
        category: SharedString::from("other"),
        category_label: SharedString::from("Healthy"),
        reason: SharedString::from("Time-synced lyrics ready to play"),
        is_safe: false,
        suggested_offset_ms: 0,
        cover: sample_cover(),
        has_cover: true,
    }
}

fn healthy_preview_item() -> PreviewDiffItem {
    PreviewDiffItem {
        path: SharedString::from("C:\\Music\\healthy.mp3"),
        title: SharedString::from("Everything in Its Right Place"),
        artist: SharedString::from("Radiohead"),
        issue_category: SharedString::from("Healthy"),
        action_label: SharedString::from("View Lyrics"),
        provider: SharedString::from("Local file"),
        score_text: SharedString::from("--"),
        selection_reason: SharedString::from("Time-synced lyrics — no repair needed"),
        diff_text: SharedString::from(
            "[00:12.40]Everything\n[00:16.20]Everything\n[00:19.80]In its right place",
        ),
    }
}

fn worst_case_health_logs() -> Vec<HealthResultLog> {
    vec![
        HealthResultLog {
            timestamp: SharedString::from("14:22:05"),
            title: SharedString::from("🎵🔥 殘響散歌 / 鬼滅の刃 遊郭編 音楽鑑賞用超長尺曲名テスト 90-Character Multilingual Extreme Stress Test Title 123456789"),
            artist: SharedString::from("Aimer (エメ)"),
            provider: SharedString::from("LRCLib"),
            score_text: SharedString::from("98%"),
            selection_reason: SharedString::from("Exact matched duration (04:12) with high-confidence synced timestamp coverage"),
            status_text: SharedString::from("FIXED (SYNCED)"),
            status_type: SharedString::from("synced"),
        },
        HealthResultLog {
            timestamp: SharedString::from("14:22:08"),
            title: SharedString::from("ॐ नमो भगवते वासुदेवाय - रेशम फिरिरी 🎧🚀 90-Character Multilingual Extreme Stress Test Title 123456789"),
            artist: SharedString::from("Narayan Gopal"),
            provider: SharedString::from("Musixmatch"),
            score_text: SharedString::from("91%"),
            selection_reason: SharedString::from("Verified audio fingerprint and matching verse structure"),
            status_text: SharedString::from("FIXED (PLAIN)"),
            status_type: SharedString::from("plain"),
        },
    ]
}

fn worst_case_diff_items() -> Vec<PreviewDiffItem> {
    vec![
        PreviewDiffItem {
            path: SharedString::from("C:\\Music\\01.mp3"),
            title: SharedString::from("🎵🔥 殘響散歌 / 鬼滅の刃 90-Character Multilingual Title 123456789"),
            artist: SharedString::from("Aimer (エメ)"),
            issue_category: SharedString::from("Wrong Song"),
            action_label: SharedString::from("Replace with Verified Synced Lyrics"),
            provider: SharedString::from("LRCLib"),
            score_text: SharedString::from("98%"),
            selection_reason: SharedString::from("Exact duration and metadata alignment"),
            diff_text: SharedString::from("--- Existing Lyrics (Mismatch)\n+++ Proposed Lyrics (LRCLib)\n@@ -1,5 +1,5 @@\n-[00:01.00] Wrong intro line\n+[00:01.20] 誰が袖に咲く幻花\n-[00:05.00] Incorrect chorus\n+[00:04.85] ただそこに咲く幻花\n"),
        }
    ]
}

fn chooser_searching_states() -> Vec<ProviderSearchState> {
    [
        ("LRCLib", "found", "Synced found"),
        ("Musixmatch", "searching", "Searching"),
        ("NetEase", "retrying", "Retrying in 2s"),
        ("Megalobiz", "empty", "No match"),
        ("Genius", "error", "Authentication failed"),
        ("Local cache", "queued", "Waiting"),
    ]
    .into_iter()
    .map(|(provider, state, detail)| ProviderSearchState {
        provider: provider.into(),
        state: state.into(),
        detail: detail.into(),
    })
    .collect()
}

fn chooser_terminal_states() -> Vec<ProviderSearchState> {
    [
        ("LRCLib", "empty", "No match"),
        ("Musixmatch", "empty", "No match"),
        ("NetEase", "empty", "No match"),
        ("Megalobiz", "error", "Request timed out"),
        ("Genius", "error", "Authentication failed"),
    ]
    .into_iter()
    .map(|(provider, state, detail)| ProviderSearchState {
        provider: provider.into(),
        state: state.into(),
        detail: detail.into(),
    })
    .collect()
}

fn chooser_candidates() -> Vec<ProviderCandidate> {
    let synced = "[00:06.41] All the things she said\n[00:07.06] All the things she said\n\
                  [00:08.00] Running through my head\n[00:09.50] Running through my head\n\
                  [00:12.66] This is not enough\n\
                  [00:13.50] I'm all mixed up, feeling cornered and rushed\n\
                  [00:16.93] They say it's my fault, but I want her so much\n\
                  [00:19.66] Wanna fly her away where the sun and rain";
    let plain = "All the things she said\nAll the things she said\nRunning through my head\n\
                 Running through my head\nThis is not enough\n\
                 I'm all mixed up, feeling cornered and rushed\n\
                 They say it's my fault, but I want her so much\n\
                 Wanna fly her away where the sun and rain";
    vec![
        ProviderCandidate {
            provider: "LRCLib".into(),
            kind: "SYNCED".into(),
            score: 98,
            reason: "Exact title, artist, and duration match".into(),
            title: "All the Things She Said".into(),
            artist: "t.A.T.u.".into(),
            duration: "3:32".into(),
            body: synced.into(),
            synced_body: synced.into(),
            plain_body: plain.into(),
            artist_mismatch: false,
            has_timestamps: true,
        },
        ProviderCandidate {
            provider: "Megalobiz".into(),
            kind: "SYNCED".into(),
            score: 55,
            reason: "Different artist — verify before using".into(),
            title: "All the Things She Said".into(),
            artist: "Tatu".into(),
            duration: "3:32".into(),
            body: synced.into(),
            synced_body: synced.into(),
            plain_body: plain.into(),
            artist_mismatch: true,
            has_timestamps: true,
        },
        ProviderCandidate {
            provider: "NetEase".into(),
            kind: "SYNCED".into(),
            score: 96,
            reason: "Title and duration match; artist spelling differs".into(),
            title: "All The Things She Said".into(),
            artist: "t.A.T.u.".into(),
            duration: "3:30".into(),
            body: synced.into(),
            synced_body: synced.into(),
            plain_body: plain.into(),
            artist_mismatch: false,
            has_timestamps: true,
        },
        ProviderCandidate {
            provider: "Genius".into(),
            kind: "PLAIN".into(),
            score: 64,
            reason: "Title match; provider duration unavailable".into(),
            title: "All the Things She Said".into(),
            artist: "t.A.T.u.".into(),
            duration: SharedString::new(),
            body: plain.into(),
            synced_body: SharedString::new(),
            plain_body: plain.into(),
            artist_mismatch: false,
            has_timestamps: false,
        },
    ]
}

fn chooser_preview_lyrics() -> Vec<LyricLine> {
    [
        (6.41, "All the things she said"),
        (7.06, "All the things she said"),
        (8.0, "Running through my head"),
        (9.5, "Running through my head"),
        (12.66, "This is not enough"),
        (13.5, "I'm all mixed up, feeling cornered and rushed"),
        (16.93, "They say it's my fault, but I want her so much"),
        (19.66, "Wanna fly her away where the sun and rain"),
        (22.4, "Come over me, over me"),
        (25.1, "All the things she said"),
    ]
    .iter()
    .map(|(timestamp, text)| LyricLine {
        timestamp: *timestamp as f32,
        text: SharedString::from(*text),
        translation: SharedString::default(),
    })
    .collect()
}

fn worst_case_logs_entries() -> Vec<LogEntry> {
    vec![
        LogEntry {
            status: SharedString::from("Error"),
            track_info: SharedString::from("🎵🔥 殘響散歌 / 鬼滅の刃 遊郭編 音楽鑑賞用超長尺曲名テスト 90-Character Multilingual Extreme Stress Test Title 123456789"),
            details: SharedString::from("Failed to retrieve lyrics from provider: RateLimit 429 on lrclib.net with 10 concurrent requests"),
        },
        LogEntry {
            status: SharedString::from("Synced"),
            track_info: SharedString::from("ॐ नमो भगवते वासुदेवाय - रेशम फिरिरी आधुनिक नेपाली साङ्गीतिक सिर्जना 🎧🚀 90-Character Title 123456789"),
            details: SharedString::from("Successfully downloaded and embedded synchronized lyrics from Musixmatch API token"),
        },
    ]
}

fn worst_case_directories() -> Vec<SharedString> {
    vec![
        SharedString::from("C:\\Music\\🎵 Library\\日本語フォルダー\\नेपाली सङ्ग्रह\\Supercalifragilisticexpialidocious Ultra Long Directory Path 90"),
        SharedString::from("D:\\Audio\\Lossless\\High-Resolution 24bit 192kHz FLAC Master Collection With Deeply Nested Subdirectories 90"),
    ]
}

fn worst_case_batch_logs() -> Vec<BatchLogEntry> {
    vec![
        BatchLogEntry {
            timestamp: SharedString::from("14:22:05"),
            track_title: SharedString::from("🎵🔥 殘響散歌 / 鬼滅の刃 遊郭編 音楽鑑賞用超長尺曲名テスト 90-Character Multilingual Extreme Stress Test Title 123456789"),
            track_artist: SharedString::from("Aimer (エメ)"),
            details: SharedString::from("✓ LRCLib (synced)  •  ✓ Musixmatch (synced)"),
            action_text: SharedString::from("→ Saved synced lyrics from LRCLib"),
            badge_text: SharedString::from("SYNCED"),
            badge_type: SharedString::from("synced"),
            audio_path: SharedString::from("/music/aimer-zankyosanka.flac"),
        },
        BatchLogEntry {
            timestamp: SharedString::from("14:22:07"),
            track_title: SharedString::from("ॐ नमो भगवते वासुदेवाय - रेशम फिरिरी आधुनिक नेपाली साङ्गीतिक सिर्जना 🎧🚀 90-Character Title 123456789"),
            track_artist: SharedString::from("Narayan Gopal"),
            details: SharedString::from("✗ LRCLib  •  ✓ Genius (plain)"),
            action_text: SharedString::from("→ Saved plain lyrics from Genius"),
            badge_text: SharedString::from("PLAIN"),
            badge_type: SharedString::from("plain"),
            audio_path: SharedString::from("/music/narayan-gopal-resham-firiri.mp3"),
        },
    ]
}

fn sample_missing_tracks_logs() -> Vec<MissingTracksLogEntry> {
    vec![
        MissingTracksLogEntry {
            timestamp: SharedString::from("11:00:43"),
            album: SharedString::from("Killstation — Broken"),
            result: SharedString::from("1 track"),
            catalog: SharedString::from("Deezer"),
            badge_text: SharedString::from("COMPLETE"),
            badge_type: SharedString::from("synced"),
        },
        MissingTracksLogEntry {
            timestamp: SharedString::from("11:00:45"),
            album: SharedString::from("Cigarettes After Sex — Bubblegum"),
            result: SharedString::from("2 tracks"),
            catalog: SharedString::from("Deezer"),
            badge_text: SharedString::from("COMPLETE"),
            badge_type: SharedString::from("synced"),
        },
        MissingTracksLogEntry {
            timestamp: SharedString::from("11:00:48"),
            album: SharedString::from("LIL NORZZA — Bye Bhannu La"),
            result: SharedString::from("No release on any catalog"),
            catalog: SharedString::from("—"),
            badge_text: SharedString::from("NOT FOUND"),
            badge_type: SharedString::from("missing"),
        },
        MissingTracksLogEntry {
            timestamp: SharedString::from("11:00:50"),
            album: SharedString::from("Lil Peep — CALIFORNIA GIRLS"),
            result: SharedString::from("3 missing of 6"),
            catalog: SharedString::from("MusicBrainz"),
            badge_text: SharedString::from("MISSING"),
            badge_type: SharedString::from("missing"),
        },
        MissingTracksLogEntry {
            timestamp: SharedString::from("11:00:52"),
            album: SharedString::from("MusicBrainz unavailable"),
            result: SharedString::from("Switching to Deezer/iTunes"),
            catalog: SharedString::from("—"),
            badge_text: SharedString::from("FALLBACK"),
            badge_type: SharedString::from("scan"),
        },
        MissingTracksLogEntry {
            timestamp: SharedString::from("11:00:53"),
            album: SharedString::from("Horse Head — Dating in the 90s"),
            result: SharedString::from("1 track"),
            catalog: SharedString::from("QQ Music"),
            badge_text: SharedString::from("COMPLETE"),
            badge_type: SharedString::from("synced"),
        },
        MissingTracksLogEntry {
            timestamp: SharedString::from("11:00:54"),
            album: SharedString::from("Karan Aujla — 2 AM"),
            result: SharedString::from("1 track"),
            catalog: SharedString::from("JioSaavn"),
            badge_text: SharedString::from("COMPLETE"),
            badge_type: SharedString::from("synced"),
        },
        MissingTracksLogEntry {
            timestamp: SharedString::from("11:00:55"),
            album: SharedString::from("🎵🔥 殘響散歌 / 鬼滅の刃 遊郭編 音楽鑑賞用超長尺曲名テスト 90-Character Multilingual Extreme Stress Test Title 123456789"),
            result: SharedString::from("12 tracks"),
            catalog: SharedString::from("MusicBrainz"),
            badge_text: SharedString::from("COMPLETE"),
            badge_type: SharedString::from("synced"),
        },
    ]
}

fn sample_missing_tracks_rows() -> Vec<ActionListRow> {
    vec![
        ActionListRow {
            title: SharedString::from("2 · Second Song"),
            subtitle: SharedString::from("Disc 1 · 3:45 · Example Artist"),
        },
        ActionListRow {
            title: SharedString::from("3 · Third Song"),
            subtitle: SharedString::from("Disc 1 · 4:12 · Example Artist"),
        },
        ActionListRow {
            title: SharedString::from("Matched local tracks (1)"),
            subtitle: SharedString::from("Local files matched to this release"),
        },
        ActionListRow {
            title: SharedString::from("✓ First Song"),
            subtitle: SharedString::from("→ First Song · disc 1 track 1"),
        },
    ]
}

/// Boots the headless platform, fills the window with sample data, and lets the
/// caller capture screenshots. Only call this once per test binary.
fn with_app(time_ms: u64, f: impl FnOnce(&MainWindow)) {
    NOW_MS.fetch_max(time_ms, Ordering::Relaxed);
    ensure_test_platform();

    let ui = MainWindow::new().expect("create MainWindow");
    ui.set_tracks(ModelRc::new(VecModel::from(worst_case_tracks(10_000))));
    ui.set_albums(ModelRc::new(VecModel::from(worst_case_albums())));
    ui.set_album_rows(ModelRc::new(VecModel::from(crate::album_rows(
        worst_case_albums().len(),
    ))));
    ui.set_artists(ModelRc::new(VecModel::from(worst_case_artists())));
    ui.set_tracks_summary("10000 tracks | 5000 synced | 2000 plain | 3000 missing".into());
    ui.set_app_version(env!("CARGO_PKG_VERSION").into());
    ui.set_settings_music_dirs(ModelRc::new(VecModel::from(worst_case_directories())));
    ui.set_settings_musixmatch_key("9f3a1c77b204e5d8".into());
    ui.set_settings_enable_lrclib(true);
    ui.set_settings_enable_musixmatch(true);
    ui.set_settings_enable_netease(true);
    ui.set_settings_cache_period_idx(1);
    ui.set_lyrics_lines(ModelRc::new(VecModel::from(worst_case_lyrics())));
    ui.set_active_line_index(4);
    ui.set_lyrics_status("synced".into());
    ui.set_track_title("🎵🔥 殘響散歌 / 鬼滅の刃 遊郭編 音楽鑑賞用超長尺曲名テスト 90-Character Multilingual Extreme Stress Test Title 123456789".into());
    ui.set_track_subtitle("Aimer (エメ) & International Symphony Orchestra featuring Koto & Sarangi Ensemble Multilingual 90".into());
    ui.set_track_album("Zankyo Sanka / Asa ga Kuru Deluxe Extended Edition with 100 Remastered Bonus Tracks Worldwide 90".into());
    ui.set_has_track(true);
    ui.set_has_lyrics(true);
    ui.set_is_playing(true);
    ui.set_position_text("1:24".into());
    ui.set_duration_text("4:17".into());
    ui.set_seek_position(0.33);
    ui.set_volume(0.7);
    ui.set_waveform_data(ModelRc::new(VecModel::from(
        (0..crate::WAVEFORM_BARS)
            .map(|i| 0.2 + 0.7 * ((i as f32 * 0.2).sin().abs()))
            .collect::<Vec<f32>>(),
    )));

    ui.show().expect("show window");
    window().set_size(slint::PhysicalSize::new(WIDTH, HEIGHT));
    window().dispatch_event(slint::platform::WindowEvent::Resized {
        size: slint::LogicalSize::new(WIDTH as f32, HEIGHT as f32),
    });
    f(&ui);
}

fn audit_frame(frame: &Frame, name: &str, report: &mut Report) {
    let w = frame.width();
    let h = frame.height();

    // 1. Unthemed platform widget leaks
    if !name.contains("light") {
        let blocks = frame.unthemed_blocks();
        report.require(
            blocks.is_empty(),
            format!(
                "[{name}] {} unthemed light block(s) — a platform-themed widget is bypassing the app theme: {}",
                blocks.len(),
                blocks
                    .iter()
                    .map(|block| block.to_string())
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        );
    }

    // 2. Window boundary safety (clipping without elide)
    let window_rect = Rect::new(0, w, 0, h);
    frame.check_not_clipped_at_boundary(window_rect, &format!("[{name}] window boundary"), report);

    // 3. PlayerBar layout (when player bar is visible and full now-playing stage is not)
    if !name.contains("mini") && !name.contains("now-playing") {
        let player_top = h.saturating_sub(PLAYER_HEIGHT);
        // Player bar left column (0..320) vs center transport
        let left_col = Rect::new(0, 320, player_top, h);
        let center_col = Rect::new(340, w.saturating_sub(330), player_top, h);
        frame.check_regions_no_overlap(
            left_col,
            center_col,
            10,
            &format!("[{name}] PlayerBar left vs center transport"),
            report,
        );
        // Center transport vs right actions
        let right_col = Rect::new(w.saturating_sub(320), w, player_top, h);
        frame.check_regions_no_overlap(
            center_col,
            right_col,
            10,
            &format!("[{name}] PlayerBar center vs right actions"),
            report,
        );
    }

    // 4. Header regions (when header tabs 0..4 are visible and not occluded by full modals)
    if (name.starts_with("view-01")
        || name.starts_with("view-02")
        || name.starts_with("view-03")
        || name.starts_with("view-04")
        || name.starts_with("view-05"))
        && !name.contains("now-playing")
        && !name.contains("mini")
        && !name.contains("directories")
        && !name.contains("batch")
        && !name.contains("health-diff")
        && !name.contains("health-read-only")
    {
        check_header_regions_no_overlap(frame, name, report);
    }
}

const SIZES: [(u32, u32); 3] = [(960, 600), (1280, 820), (1920, 1080)];

pub(crate) fn run_snapshot_gate() {
    let mut report = Report::default();

    with_app(5_000, |ui| {
        for &(width, height) in &SIZES {
            let w = width as usize;
            let h = height as usize;

            // ---------------------------------------------------------------
            // View 1: Tracks (10,000 tracks stress test & worst-case titles)
            // ---------------------------------------------------------------
            ui.set_active_tab(0);
            ui.set_lyrics_visible(false);
            ui.set_queue_visible(false);
            ui.set_now_playing_visible(false);
            ui.set_directories_open(false);
            ui.set_batch_download_open(false);
            ui.set_mini_player_mode(false);
            ui.set_tracks(ModelRc::new(VecModel::from(worst_case_tracks(10_000))));
            ui.set_tracks_summary("10000 tracks | 5000 synced | 2000 plain | 3000 missing".into());
            let name_tracks = format!("view-01-tracks-{width}");
            let f_tracks = capture_sized(&name_tracks, width, height, &mut report);
            audit_frame(&f_tracks, &name_tracks, &mut report);
            if width == 1280 {
                check_tracks_columns_line_up(&f_tracks, &mut report);
                check_player_bar_is_centred(&f_tracks, &mut report);
                check_status_markers_are_centred(&f_tracks, &mut report);
                check_header_action_icons_are_centred(&f_tracks, &mut report);
            }
            // Check that row title column does not overlap status column
            let row_y0 = 140;
            let row_y1 = 200.min(h - PLAYER_HEIGHT);
            let col1 = Rect::new(0, w - 310, row_y0, row_y1);
            let col2 = Rect::new(w - 305, w - 180, row_y0, row_y1);
            f_tracks.check_regions_no_overlap(
                col1,
                col2,
                4,
                &format!("[{name_tracks}] tracks title vs status column"),
                &mut report,
            );

            // View 1b: Tracks Empty
            ui.set_tracks(ModelRc::new(VecModel::from(Vec::<TrackData>::new())));
            ui.set_tracks_summary(SharedString::new());
            let name_tracks_empty = format!("view-01b-tracks-empty-{width}");
            let f_tracks_empty = capture_sized(&name_tracks_empty, width, height, &mut report);
            audit_frame(&f_tracks_empty, &name_tracks_empty, &mut report);
            let empty_y0 = 260;
            let empty_y1 = h.saturating_sub(100);
            check_region_centred(
                &f_tracks_empty,
                &mut report,
                &name_tracks_empty,
                0,
                w,
                empty_y0,
                empty_y1,
            );
            // Restore 10k tracks
            ui.set_tracks(ModelRc::new(VecModel::from(worst_case_tracks(10_000))));
            ui.set_tracks_summary("10000 tracks | 5000 synced | 2000 plain | 3000 missing".into());

            // ---------------------------------------------------------------
            // View 2: Albums (worst-case titles & CJK/Devanagari)
            // ---------------------------------------------------------------
            ui.set_active_tab(1);
            ui.set_album_detail_mode(false);
            ui.set_albums(ModelRc::new(VecModel::from(worst_case_albums())));
            ui.set_album_rows(ModelRc::new(VecModel::from(crate::album_rows(24))));
            let name_albums = format!("view-02-albums-{width}");
            let f_albums = capture_sized(&name_albums, width, height, &mut report);
            audit_frame(&f_albums, &name_albums, &mut report);
            if width == 1280 {
                check_album_grid(&f_albums, &mut report);
            }

            // View 2b: Albums Empty
            ui.set_albums(ModelRc::new(VecModel::from(Vec::<AlbumData>::new())));
            ui.set_album_rows(ModelRc::new(VecModel::from(Vec::<i32>::new())));
            let name_albums_empty = format!("view-02b-albums-empty-{width}");
            let f_albums_empty = capture_sized(&name_albums_empty, width, height, &mut report);
            audit_frame(&f_albums_empty, &name_albums_empty, &mut report);
            let empty_y0 = 260;
            let empty_y1 = h.saturating_sub(100);
            check_region_centred(
                &f_albums_empty,
                &mut report,
                &name_albums_empty,
                0,
                w,
                empty_y0,
                empty_y1,
            );
            ui.set_albums(ModelRc::new(VecModel::from(worst_case_albums())));
            ui.set_album_rows(ModelRc::new(VecModel::from(crate::album_rows(24))));

            // View 2c: Albums Detail
            ui.set_album_detail_mode(true);
            ui.set_selected_album_index(0);
            ui.set_album_tracks(ModelRc::new(VecModel::from(worst_case_tracks(12))));
            let name_album_detail = format!("view-02c-albums-detail-{width}");
            let f_album_detail = capture_sized(&name_album_detail, width, height, &mut report);
            audit_frame(&f_album_detail, &name_album_detail, &mut report);
            ui.set_album_detail_mode(false);

            // ---------------------------------------------------------------
            // View 3: Artists (worst-case names & multilingual text)
            // ---------------------------------------------------------------
            ui.set_active_tab(2);
            ui.set_selected_artist_index(0);
            ui.set_artists(ModelRc::new(VecModel::from(worst_case_artists())));
            ui.set_artist_tracks(ModelRc::new(VecModel::from(worst_case_tracks(12))));
            let name_artists = format!("view-03-artists-{width}");
            let f_artists = capture_sized(&name_artists, width, height, &mut report);
            audit_frame(&f_artists, &name_artists, &mut report);

            // View 3b: Artists Empty
            ui.set_selected_artist_index(-1);
            ui.set_artists(ModelRc::new(VecModel::from(Vec::<ArtistData>::new())));
            ui.set_artist_tracks(ModelRc::new(VecModel::from(Vec::<TrackData>::new())));
            let name_artists_empty = format!("view-03b-artists-empty-{width}");
            let f_artists_empty = capture_sized(&name_artists_empty, width, height, &mut report);
            audit_frame(&f_artists_empty, &name_artists_empty, &mut report);
            ui.set_artists(ModelRc::new(VecModel::from(worst_case_artists())));
            ui.set_selected_artist_index(0);
            ui.set_artist_tracks(ModelRc::new(VecModel::from(worst_case_tracks(12))));

            // ---------------------------------------------------------------
            // View 4: Health (Issues tab, Result Log tab, Diff Modal, Empty)
            // ---------------------------------------------------------------
            ui.set_active_tab(3);
            ui.set_health_active_view_tab(0);
            ui.set_health_total_count(10000);
            ui.set_health_synced_count(5000);
            ui.set_health_missing_count(3000);
            ui.set_health_suspicious_count(450);
            ui.set_health_plain_count(2000);
            ui.set_health_safe_issues_count(345);
            ui.set_health_issues(ModelRc::new(VecModel::from(worst_case_health_issues())));
            let name_health_issues = format!("view-04-health-issues-{width}");
            let f_health_issues = capture_sized(&name_health_issues, width, height, &mut report);
            audit_frame(&f_health_issues, &name_health_issues, &mut report);

            // View 4a: Healthy filter selected. Healthy songs are browsable but
            // never presented as automatic repair targets.
            ui.set_health_issue_filter(5);
            ui.set_health_issues(ModelRc::new(VecModel::from(vec![healthy_health_row()])));
            let name_health_synced = format!("view-04a-health-synced-{width}");
            let f_health_synced = capture_sized(&name_health_synced, width, height, &mut report);
            audit_frame(&f_health_synced, &name_health_synced, &mut report);
            ui.set_health_issue_filter(0);
            ui.set_health_issues(ModelRc::new(VecModel::from(worst_case_health_issues())));

            // View 4b: Health Result Logs
            ui.set_health_active_view_tab(1);
            ui.set_health_result_logs(ModelRc::new(VecModel::from(worst_case_health_logs())));
            let name_health_logs = format!("view-04b-health-logs-{width}");
            let f_health_logs = capture_sized(&name_health_logs, width, height, &mut report);
            audit_frame(&f_health_logs, &name_health_logs, &mut report);
            ui.set_health_active_view_tab(0);

            // View 4c: Health Diff Preview Modal
            ui.set_health_preview_modal_open(true);
            ui.set_health_preview_items(ModelRc::new(VecModel::from(worst_case_diff_items())));
            ui.set_health_preview_selected_index(0);
            let name_health_diff = format!("view-04c-health-diff-{width}");
            let f_health_diff = capture_sized(&name_health_diff, width, height, &mut report);
            audit_frame(&f_health_diff, &name_health_diff, &mut report);
            let modal_w = 880.min(w - 40);
            let modal_x0 = (w - modal_w) / 2;
            let modal_x1 = modal_x0 + modal_w;
            // The preview dialog is a window-level overlay, so it is centred in
            // the whole window rather than in the tab content area.
            let modal_h = 640.min(h.saturating_sub(40));
            let modal_y0 = (h.saturating_sub(modal_h)) / 2;
            let modal_y1 = modal_y0 + modal_h;
            f_health_diff.check_text_outside_container(
                Rect::new(modal_x0, modal_x1, modal_y0, modal_y1),
                20,
                &format!("[{name_health_diff}] health diff modal bounds"),
                &mut report,
            );
            ui.set_health_preview_modal_open(false);

            // View 4cc: read-only local lyrics preview for a healthy song.
            ui.set_health_preview_modal_open(true);
            ui.set_health_preview_items(ModelRc::new(VecModel::from(vec![healthy_preview_item()])));
            let name_health_read_only = format!("view-04cc-health-read-only-{width}");
            let f_health_read_only =
                capture_sized(&name_health_read_only, width, height, &mut report);
            audit_frame(&f_health_read_only, &name_health_read_only, &mut report);
            ui.set_health_preview_modal_open(false);

            // View 4d: Health Empty
            ui.set_health_issues(ModelRc::new(VecModel::from(Vec::<HealthTrackRow>::new())));
            let name_health_empty = format!("view-04d-health-empty-{width}");
            let f_health_empty = capture_sized(&name_health_empty, width, height, &mut report);
            audit_frame(&f_health_empty, &name_health_empty, &mut report);
            ui.set_health_issues(ModelRc::new(VecModel::from(worst_case_health_issues())));

            // View 4e: a terminal batch outcome remains visible after the live
            // progress controls close, including partial-failure counts.
            ui.set_health_is_running(false);
            ui.set_health_current_track_text("Batch fix finished: 7 completed, 2 failed.".into());
            let name_health_terminal = format!("view-04e-health-terminal-{width}");
            let f_health_terminal =
                capture_sized(&name_health_terminal, width, height, &mut report);
            audit_frame(&f_health_terminal, &name_health_terminal, &mut report);
            ui.set_health_current_track_text(SharedString::new());

            // ---------------------------------------------------------------
            // View 5: Settings
            // ---------------------------------------------------------------
            ui.set_active_tab(4);
            let name_settings = format!("view-05-settings-{width}");
            let f_settings = capture_sized(&name_settings, width, height, &mut report);
            audit_frame(&f_settings, &name_settings, &mut report);

            // View 5b: Settings with an update found. The row gains a second
            // button, which has to fit next to the status text at 960px.
            ui.set_update_available(true);
            ui.set_updates_status("Version v1.8.1 is available".into());
            let name_settings_update = format!("view-05b-settings-update-{width}");
            let f_settings_update =
                capture_sized(&name_settings_update, width, height, &mut report);
            audit_frame(&f_settings_update, &name_settings_update, &mut report);
            ui.set_update_available(false);
            ui.set_updates_status(SharedString::new());

            // ---------------------------------------------------------------
            // View 6: Logs
            // ---------------------------------------------------------------
            ui.set_active_tab(5);
            ui.set_logs_total_count(10000);
            ui.set_logs_missing_count(3000);
            ui.set_logs_suspicious_count(450);
            ui.set_logs_synced_count(5000);
            ui.set_logs_entries(ModelRc::new(VecModel::from(worst_case_logs_entries())));
            let name_logs = format!("view-07-logs-{width}");
            let f_logs = capture_sized(&name_logs, width, height, &mut report);
            audit_frame(&f_logs, &name_logs, &mut report);

            // View 7b: Logs Empty
            ui.set_logs_entries(ModelRc::new(VecModel::from(Vec::<LogEntry>::new())));
            let name_logs_empty = format!("view-07b-logs-empty-{width}");
            let f_logs_empty = capture_sized(&name_logs_empty, width, height, &mut report);
            audit_frame(&f_logs_empty, &name_logs_empty, &mut report);
            ui.set_logs_entries(ModelRc::new(VecModel::from(worst_case_logs_entries())));

            // ---------------------------------------------------------------
            // View 8: Now Playing Fullscreen Stage Overlay
            // ---------------------------------------------------------------
            ui.set_active_tab(0);
            ui.set_now_playing_visible(true);
            let name_now_playing = format!("view-08-now-playing-{width}");
            let f_now_playing = capture_sized(&name_now_playing, width, height, &mut report);
            audit_frame(&f_now_playing, &name_now_playing, &mut report);
            // Left column (28..408) vs right lyrics column (430..w-28)
            let left_np = Rect::new(28, 408, 60, h.saturating_sub(30));
            let lyrics_np = Rect::new(430, w.saturating_sub(28), 60, h.saturating_sub(30));
            f_now_playing.check_regions_no_overlap(
                left_np,
                lyrics_np,
                10,
                &format!("[{name_now_playing}] now-playing left vs lyrics"),
                &mut report,
            );
            ui.set_now_playing_visible(false);

            // View 8b: Now Playing with a per-track offset. The offset controls
            // now live in their own row under the split instead of floating over
            // the lyric lines, so this catches them being clipped or overlapping.
            ui.set_now_playing_visible(true);
            ui.set_lyrics_offset_ms(-350);
            let name_np_offset = format!("view-08b-now-playing-offset-{width}");
            let f_np_offset = capture_sized(&name_np_offset, width, height, &mut report);
            audit_frame(&f_np_offset, &name_np_offset, &mut report);
            f_np_offset.check_regions_no_overlap(
                left_np,
                lyrics_np,
                10,
                &format!("[{name_np_offset}] now-playing left vs lyrics"),
                &mut report,
            );
            ui.set_lyrics_offset_ms(0);
            ui.set_now_playing_visible(false);

            // ---------------------------------------------------------------
            // View 9: Queue Drawer
            // ---------------------------------------------------------------
            ui.set_queue_visible(true);
            ui.set_queue_tracks(ModelRc::new(VecModel::from(worst_case_tracks(12))));
            ui.set_current_queue_index(0);
            let name_queue = format!("view-09-queue-drawer-{width}");
            let f_queue = capture_sized(&name_queue, width, height, &mut report);
            audit_frame(&f_queue, &name_queue, &mut report);
            let queue_rect = Rect::new(w.saturating_sub(340), w, 0, h);
            f_queue.check_not_clipped_at_boundary(
                queue_rect,
                &format!("[{name_queue}] queue drawer right boundary"),
                &mut report,
            );
            let q_item_y0 = 150;
            let q_item_y1 = 200;
            let q_title_rect = Rect::new(
                w.saturating_sub(340) + 50,
                w.saturating_sub(70),
                q_item_y0,
                q_item_y1,
            );
            let q_dur_rect = Rect::new(
                w.saturating_sub(60),
                w.saturating_sub(10),
                q_item_y0,
                q_item_y1,
            );
            f_queue.check_regions_no_overlap(
                q_title_rect,
                q_dur_rect,
                4,
                &format!("[{name_queue}] queue item title vs duration"),
                &mut report,
            );

            // View 9b: Queue Drawer Empty
            ui.set_queue_tracks(ModelRc::new(VecModel::from(Vec::<TrackData>::new())));
            let name_queue_empty = format!("view-09b-queue-empty-{width}");
            let f_queue_empty = capture_sized(&name_queue_empty, width, height, &mut report);
            audit_frame(&f_queue_empty, &name_queue_empty, &mut report);
            ui.set_queue_visible(false);

            // ---------------------------------------------------------------
            // View 10: Lyrics Drawers (Synced, Plain, None, Suggest, Suspicious)
            // ---------------------------------------------------------------
            ui.set_lyrics_visible(true);
            ui.set_lyrics_status("synced".into());
            ui.set_lyrics_lines(ModelRc::new(VecModel::from(worst_case_lyrics())));
            ui.set_active_line_index(4);
            let name_lyrics_synced = format!("view-10-lyrics-synced-{width}");
            let f_lyrics_synced = capture_sized(&name_lyrics_synced, width, height, &mut report);
            audit_frame(&f_lyrics_synced, &name_lyrics_synced, &mut report);
            let lyrics_rect = Rect::new(w.saturating_sub(390), w, 0, h);
            f_lyrics_synced.check_not_clipped_at_boundary(
                lyrics_rect,
                &format!("[{name_lyrics_synced}] lyrics panel right boundary"),
                &mut report,
            );

            // View 10b: Lyrics Plain Text
            ui.set_lyrics_status("plain".into());
            ui.set_lyrics_lines(ModelRc::new(VecModel::from(Vec::<LyricLine>::new())));
            ui.set_lyrics_plain_text("🎵 誰が袖に咲く幻花 ただそこに咲く幻花 殘響散歌\nॐ रेशम फिरिरी रेशम फिरिरी उडेर जाउँ कि डाँडामा भञ्ज्याङ\nSupercalifragilisticexpialidocious Ultra Long Wrapped Plain Lyric Text That Must Not Clip\n沈むように溶けてゆくように 二人だけの空が広がる夜に".into());
            let name_lyrics_plain = format!("view-10b-lyrics-plain-{width}");
            let f_lyrics_plain = capture_sized(&name_lyrics_plain, width, height, &mut report);
            audit_frame(&f_lyrics_plain, &name_lyrics_plain, &mut report);

            // View 10c: Lyrics None
            ui.set_lyrics_status("missing".into());
            ui.set_lyrics_plain_text(SharedString::new());
            let name_lyrics_none = format!("view-10c-lyrics-none-{width}");
            let f_lyrics_none = capture_sized(&name_lyrics_none, width, height, &mut report);
            audit_frame(&f_lyrics_none, &name_lyrics_none, &mut report);

            // View 10d: Lyrics Identification Suggestion
            ui.set_lyrics_status("missing".into());
            ui.set_lyrics_has_identification_suggestion(true);
            ui.set_lyrics_suggested_title("🎵🔥 殘響散歌 / 鬼滅の刃 遊郭編 音楽鑑賞用超長尺曲名テスト 90-Character Multilingual Extreme Stress Test Title 123456789".into());
            ui.set_lyrics_suggested_artist(
                "Aimer (エメ) & International Symphony Orchestra Multilingual 90".into(),
            );
            ui.set_lyrics_suggested_album(
                "Zankyo Sanka Deluxe Extended Edition with 100 Bonus Tracks 90".into(),
            );
            ui.set_lyrics_suggestion_confidence(98);
            ui.set_lyrics_suggestion_reason(
                "Exact acoustic fingerprint match from audio characteristics".into(),
            );
            let name_lyrics_suggest = format!("view-10d-lyrics-suggest-{width}");
            let f_lyrics_suggest = capture_sized(&name_lyrics_suggest, width, height, &mut report);
            audit_frame(&f_lyrics_suggest, &name_lyrics_suggest, &mut report);
            ui.set_lyrics_has_identification_suggestion(false);

            // View 10e: Lyrics Suspicious
            ui.set_lyrics_status("suspicious".into());
            ui.set_lyrics_is_suspicious(true);
            ui.set_lyrics_suspicious_reason("LRC timestamps lead audio by ~1450ms across first 8 lyric lines with 90-char title discrepancy".into());
            ui.set_lyrics_has_offset(true);
            ui.set_lyrics_estimated_offset(-1.45);
            let name_lyrics_suspicious = format!("view-10e-lyrics-suspicious-{width}");
            let f_lyrics_suspicious =
                capture_sized(&name_lyrics_suspicious, width, height, &mut report);
            audit_frame(&f_lyrics_suspicious, &name_lyrics_suspicious, &mut report);
            ui.set_lyrics_is_suspicious(false);
            ui.set_lyrics_has_offset(false);
            ui.set_lyrics_visible(false);

            // View 10f: shared row-action failures remain visible when neither
            // lyric surface is open.
            ui.set_lyrics_action_status(
                "Could not save lyrics: the destination file is read-only.".into(),
            );
            ui.set_lyrics_action_is_error(true);
            ui.set_lyrics_action_is_busy(false);
            let name_action_error = format!("view-10f-lyrics-action-error-{width}");
            let f_action_error = capture_sized(&name_action_error, width, height, &mut report);
            audit_frame(&f_action_error, &name_action_error, &mut report);
            ui.set_lyrics_action_status(SharedString::new());
            ui.set_lyrics_action_is_error(false);

            // View 10g-i: provider comparison searching, terminal empty/error,
            // and successful result layouts.
            ui.set_chooser_track_title("All the Things She Said".into());
            ui.set_chooser_track_artist("t.A.T.u.".into());
            ui.set_chooser_track_album("200 KM/H In The Wrong Lane".into());
            ui.set_chooser_search_title("All the Things She Said".into());
            ui.set_chooser_search_artist("t.A.T.u.".into());
            ui.set_chooser_search_album("200 KM/H In The Wrong Lane".into());
            ui.set_chooser_provider_states(ModelRc::new(
                VecModel::from(chooser_searching_states()),
            ));
            ui.set_chooser_candidates(ModelRc::new(
                VecModel::from(Vec::<ProviderCandidate>::new()),
            ));
            ui.set_chooser_search_status("Searching enabled providers…".into());
            ui.set_chooser_is_searching(true);
            ui.set_chooser_open(true);
            let name_chooser_searching = format!("view-10g-chooser-searching-{width}");
            let f_chooser_searching =
                capture_sized(&name_chooser_searching, width, height, &mut report);
            audit_frame(&f_chooser_searching, &name_chooser_searching, &mut report);

            ui.set_chooser_provider_states(ModelRc::new(VecModel::from(chooser_terminal_states())));
            ui.set_chooser_search_status(
                "No matching lyrics found; two providers could not complete.".into(),
            );
            ui.set_chooser_is_searching(false);
            let name_chooser_empty = format!("view-10h-chooser-empty-error-{width}");
            let f_chooser_empty = capture_sized(&name_chooser_empty, width, height, &mut report);
            audit_frame(&f_chooser_empty, &name_chooser_empty, &mut report);

            ui.set_chooser_provider_states(ModelRc::new(VecModel::from(vec![
                ProviderSearchState {
                    provider: "LRCLib".into(),
                    state: "found".into(),
                    detail: "Synced found".into(),
                },
                ProviderSearchState {
                    provider: "Genius".into(),
                    state: "found".into(),
                    detail: "Plain found".into(),
                },
            ])));
            ui.set_chooser_candidates(ModelRc::new(VecModel::from(chooser_candidates())));
            ui.set_chooser_search_status(SharedString::new());
            ui.set_chooser_selected_index(0);
            ui.set_chooser_body_mode(0);
            ui.set_chooser_preview_lines(ModelRc::new(VecModel::from(chooser_preview_lyrics())));
            ui.set_chooser_preview_position(12.66);
            ui.set_chooser_preview_duration(212.0);
            ui.set_chooser_preview_playing(true);
            ui.set_chooser_preview_active_line(4);
            let name_chooser_results = format!("view-10i-chooser-results-{width}");
            let f_chooser_results =
                capture_sized(&name_chooser_results, width, height, &mut report);
            audit_frame(&f_chooser_results, &name_chooser_results, &mut report);
            ui.set_chooser_body_mode(1);
            let name_chooser_plain = format!("view-10j-chooser-plain-{width}");
            let f_chooser_plain = capture_sized(&name_chooser_plain, width, height, &mut report);
            audit_frame(&f_chooser_plain, &name_chooser_plain, &mut report);
            ui.set_chooser_open(false);

            // ---------------------------------------------------------------
            // View 11: Manage Directories Dialog
            // ---------------------------------------------------------------
            ui.set_directories_open(true);
            ui.set_settings_music_dirs(ModelRc::new(VecModel::from(worst_case_directories())));
            let name_directories = format!("view-11-manage-directories-{width}");
            let f_directories = capture_sized(&name_directories, width, height, &mut report);
            audit_frame(&f_directories, &name_directories, &mut report);
            let dir_card_w = 540;
            let dir_cx0 = (w.saturating_sub(dir_card_w)) / 2;
            let dir_cx1 = dir_cx0 + dir_card_w;
            let dir_card_h = 480.min(h.saturating_sub(72));
            let dir_cy0 = (h.saturating_sub(dir_card_h)) / 2;
            let dir_cy1 = dir_cy0 + dir_card_h;
            f_directories.check_text_outside_container(
                Rect::new(dir_cx0, dir_cx1, dir_cy0, dir_cy1),
                30,
                &format!("[{name_directories}] directories dialog card"),
                &mut report,
            );

            // View 11b: Manage Directories Empty
            ui.set_settings_music_dirs(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
            let name_directories_empty = format!("view-11b-manage-directories-empty-{width}");
            let f_directories_empty =
                capture_sized(&name_directories_empty, width, height, &mut report);
            audit_frame(&f_directories_empty, &name_directories_empty, &mut report);
            ui.set_directories_open(false);

            // ---------------------------------------------------------------
            // View 11c: Lyrics Editor
            // ---------------------------------------------------------------
            ui.set_editor_track_title("Bohemian Rhapsody".into());
            ui.set_editor_track_artist("Queen".into());
            ui.set_editor_mode(1);
            ui.set_editor_synced_lines(ModelRc::new(VecModel::from(vec![
                EditorSyncedLine {
                    line_number: 1,
                    timestamp: 0.0,
                    timestamp_str: "00:00.00".into(),
                    text: "Is this the real life?".into(),
                },
                EditorSyncedLine {
                    line_number: 2,
                    timestamp: 18.4,
                    timestamp_str: "00:18.40".into(),
                    text: "Is this just fantasy?".into(),
                },
                EditorSyncedLine {
                    line_number: 3,
                    timestamp: 24.1,
                    timestamp_str: "00:24.10".into(),
                    text: "Caught in a landslide, no escape from reality".into(),
                },
            ])));
            ui.set_editor_current_time(18.4);
            ui.set_editor_total_duration(354.0);
            ui.set_editor_is_playing(false);
            ui.set_editor_is_dirty(true);
            ui.set_editor_active_line_index(1);
            ui.set_editor_status_message("Saved".into());
            ui.set_editor_open(true);
            let name_editor = format!("view-11c-lyrics-editor-{width}");
            let f_editor = capture_sized(&name_editor, width, height, &mut report);
            audit_frame(&f_editor, &name_editor, &mut report);
            let editor_card_w = 1080.min(w.saturating_sub(40));
            let editor_cx0 = (w.saturating_sub(editor_card_w)) / 2;
            let editor_cx1 = editor_cx0 + editor_card_w;
            let editor_card_h = 760.min(h.saturating_sub(40));
            let editor_cy0 = (h.saturating_sub(editor_card_h)) / 2;
            let editor_cy1 = editor_cy0 + editor_card_h;
            f_editor.check_text_outside_container(
                Rect::new(editor_cx0, editor_cx1, editor_cy0, editor_cy1),
                30,
                &format!("[{name_editor}] lyrics editor card"),
                &mut report,
            );
            ui.set_editor_open(false);

            // ---------------------------------------------------------------
            // View 11d: Tag Editor (Mp3tag-style fields + cover)
            // ---------------------------------------------------------------
            ui.set_tag_editor_file_name("07 All Melody.mp3".into());
            ui.set_tag_editor_file_path(
                "C:\\Music\\Nils Frahm\\All Melody\\07 All Melody.mp3".into(),
            );
            ui.set_tag_editor_file_info("MP3 · 17.5 MB · 9:31".into());
            ui.set_tag_editor_title("All Melody".into());
            ui.set_tag_editor_artist("Nils Frahm".into());
            ui.set_tag_editor_album("All Melody".into());
            ui.set_tag_editor_album_artist("Nils Frahm".into());
            ui.set_tag_editor_composer("Nils Frahm".into());
            ui.set_tag_editor_genre("Modern Classical".into());
            ui.set_tag_editor_year("2018".into());
            ui.set_tag_editor_track("7/12".into());
            ui.set_tag_editor_disc("1/1".into());
            ui.set_tag_editor_comment("Visit http://nilsfrahm.bandcamp.com".into());
            ui.set_tag_editor_compilation(false);
            ui.set_tag_editor_musicbrainz_track_id("a4ec6700-5ddb-4d4f-98b0-f82a480c50e0".into());
            ui.set_tag_editor_musicbrainz_release_id("9c2b8f10-4d3e-4a1b-8f2a-1c2d3e4f5a6b".into());
            ui.set_tag_editor_musicbrainz_artist_id("".into());
            ui.set_tag_editor_musicbrainz_album_artist_id("".into());
            ui.set_tag_editor_acoustid_id("".into());
            ui.set_tag_editor_embedded_lyrics_info("Embedded synced lyrics · 4.1 KB".into());
            ui.set_tag_editor_embedded_lyrics_preview("[00:01.00]Solenni in this …".into());
            ui.set_tag_editor_cover(sample_cover());
            ui.set_tag_editor_has_cover(true);
            ui.set_tag_editor_cover_info("700x700, 77 KB, image/jpeg, Front Cover".into());
            ui.set_tag_editor_is_dirty(true);
            ui.set_tag_editor_status_message("Saved successfully! ✓".into());
            ui.set_tag_editor_status_is_error(false);
            ui.set_tag_editor_open(true);
            let name_tags = format!("view-11d-tag-editor-{width}");
            let f_tags = capture_sized(&name_tags, width, height, &mut report);
            audit_frame(&f_tags, &name_tags, &mut report);
            let tags_card_w = 900.min(w.saturating_sub(40));
            let tags_cx0 = (w.saturating_sub(tags_card_w)) / 2;
            let tags_cx1 = tags_cx0 + tags_card_w;
            let tags_card_h = 640.min(h.saturating_sub(40));
            let tags_cy0 = (h.saturating_sub(tags_card_h)) / 2;
            let tags_cy1 = tags_cy0 + tags_card_h;
            f_tags.check_text_outside_container(
                Rect::new(tags_cx0, tags_cx1, tags_cy0, tags_cy1),
                30,
                &format!("[{name_tags}] tag editor card"),
                &mut report,
            );
            ui.set_tag_editor_open(false);

            // ---------------------------------------------------------------
            // View 12: Batch Download Dialog (Stage 0 & Stage 1)
            // ---------------------------------------------------------------
            ui.set_batch_download_open(true);
            ui.set_batch_download_stage(0);
            ui.set_batch_total_count(10000);
            ui.set_batch_missing_count(3000);
            ui.set_batch_plain_count(2000);
            ui.set_batch_suspicious_count(450);
            let name_batch_stage0 = format!("view-12-batch-stage0-{width}");
            let f_batch_stage0 = capture_sized(&name_batch_stage0, width, height, &mut report);
            audit_frame(&f_batch_stage0, &name_batch_stage0, &mut report);
            let batch_card_w = 720.min(w.saturating_sub(32));
            let batch_cx0 = (w.saturating_sub(batch_card_w)) / 2;
            let batch_cx1 = batch_cx0 + batch_card_w;
            let batch_card_h = 620.min(h.saturating_sub(48));
            let batch_cy0 = (h.saturating_sub(batch_card_h)) / 2;
            let batch_cy1 = batch_cy0 + batch_card_h;
            f_batch_stage0.check_text_outside_container(
                Rect::new(batch_cx0, batch_cx1, batch_cy0, batch_cy1),
                20,
                &format!("[{name_batch_stage0}] batch dialog card stage 0"),
                &mut report,
            );

            // View 12b: Batch Download Dialog Stage 1
            ui.set_batch_download_stage(1);
            ui.set_batch_mode_title("Download Only for Missing (3000 Tracks)".into());
            ui.set_batch_phase_text("Downloading track 6500 of 10000...".into());
            ui.set_batch_current_track("🎵🔥 殘響散歌 / 鬼滅の刃 遊郭編 音楽鑑賞用超長尺曲名テスト 90-Character Multilingual Extreme Stress Test Title 123456789".into());
            ui.set_batch_progress(0.65);
            ui.set_batch_progress_text("6500 / 10000 (65%)".into());
            ui.set_batch_stats(BatchStats {
                total: 10000,
                processed: 6500,
                remaining: 3500,
                synced: 5000,
                plain: 1200,
                not_found: 200,
                errors: 100,
            });
            ui.set_batch_logs(ModelRc::new(VecModel::from(worst_case_batch_logs())));
            ui.set_batch_is_running(true);
            let name_batch_stage1 = format!("view-12b-batch-stage1-{width}");
            let f_batch_stage1 = capture_sized(&name_batch_stage1, width, height, &mut report);
            audit_frame(&f_batch_stage1, &name_batch_stage1, &mut report);
            f_batch_stage1.check_text_outside_container(
                Rect::new(batch_cx0, batch_cx1, 0, h),
                20,
                &format!("[{name_batch_stage1}] batch dialog card stage 1"),
                &mut report,
            );
            ui.set_batch_download_open(false);

            // ---------------------------------------------------------------
            // View 13: Missing Tracks Dialog (catalog lookup table & results)
            // ---------------------------------------------------------------
            ui.set_missing_tracks_open(true);
            ui.set_missing_tracks_running(true);
            ui.set_missing_tracks_paused(false);
            ui.set_missing_tracks_finished(false);
            ui.set_missing_tracks_scan_mode(true);
            ui.set_missing_tracks_progress(0.23);
            ui.set_missing_tracks_progress_text("95 / 416 albums".into());
            ui.set_missing_tracks_elapsed_text("Elapsed: 01:12".into());
            ui.set_missing_tracks_eta_text("Remaining: ~04:30".into());
            ui.set_missing_tracks_stats(MissingTracksStats {
                total: 416,
                processed: 95,
                remaining: 321,
                complete: 88,
                missing: 5,
                not_found: 2,
                errors: 0,
            });
            ui.set_missing_tracks_phase_text("Checking albums…".into());
            ui.set_missing_tracks_current_album("Ghostemane — DÆMON EP".into());
            ui.set_missing_tracks_title("Missing tracks — whole library".into());
            ui.set_missing_tracks_subtitle("Checking 416 album(s) against online catalogs…".into());
            ui.set_missing_tracks_sources_label(
                "MusicBrainz, Deezer, iTunes, QQ Music, JioSaavn, Discogs and Last.fm".into(),
            );
            ui.set_missing_tracks_logs(ModelRc::new(VecModel::from(sample_missing_tracks_logs())));
            let name_missing_log = format!("view-13-missing-tracks-log-{width}");
            let f_missing_log = capture_sized(&name_missing_log, width, height, &mut report);
            audit_frame(&f_missing_log, &name_missing_log, &mut report);
            let missing_card_w = 760.min(w.saturating_sub(32));
            let missing_cx0 = (w.saturating_sub(missing_card_w)) / 2;
            let missing_cx1 = missing_cx0 + missing_card_w;
            let missing_card_h = 680.min(h.saturating_sub(32));
            let missing_cy0 = (h.saturating_sub(missing_card_h)) / 2;
            let missing_cy1 = missing_cy0 + missing_card_h;
            f_missing_log.check_text_outside_container(
                Rect::new(missing_cx0, missing_cx1, missing_cy0, missing_cy1),
                20,
                &format!("[{name_missing_log}] missing tracks dialog card"),
                &mut report,
            );

            ui.set_missing_tracks_paused(true);
            let name_missing_paused = format!("view-13a-missing-tracks-paused-{width}");
            let f_missing_paused = capture_sized(&name_missing_paused, width, height, &mut report);
            audit_frame(&f_missing_paused, &name_missing_paused, &mut report);
            f_missing_paused.check_text_outside_container(
                Rect::new(missing_cx0, missing_cx1, missing_cy0, missing_cy1),
                20,
                &format!("[{name_missing_paused}] missing tracks dialog card"),
                &mut report,
            );
            ui.set_missing_tracks_paused(false);

            ui.set_missing_tracks_running(false);
            ui.set_missing_tracks_finished(true);
            ui.set_missing_tracks_progress(1.0);
            ui.set_missing_tracks_progress_text("416 / 416 albums".into());
            ui.set_missing_tracks_elapsed_text("Elapsed: 05:42".into());
            ui.set_missing_tracks_eta_text("Remaining: 00:00".into());
            ui.set_missing_tracks_stats(MissingTracksStats {
                total: 416,
                processed: 416,
                remaining: 0,
                complete: 412,
                missing: 2,
                not_found: 1,
                errors: 1,
            });
            ui.set_missing_tracks_phase_text(
                "Done — 2 album(s) incomplete, 5 song(s) missing.".into(),
            );
            ui.set_missing_tracks_current_album("".into());
            ui.set_missing_tracks_subtitle("416 of 416 album(s) checked · 2 with missing tracks · 5 missing song(s) · 1 not found on any catalog".into());
            ui.set_missing_tracks_rows(ModelRc::new(VecModel::from(sample_missing_tracks_rows())));
            ui.set_missing_tracks_row_queries(ModelRc::new(VecModel::from(vec![
                SharedString::from("Second Song Example Artist"),
                SharedString::from("Third Song Example Artist"),
                SharedString::from(""),
                SharedString::from(""),
            ])));
            let name_missing_results = format!("view-13b-missing-tracks-results-{width}");
            let f_missing_results =
                capture_sized(&name_missing_results, width, height, &mut report);
            audit_frame(&f_missing_results, &name_missing_results, &mut report);
            f_missing_results.check_text_outside_container(
                Rect::new(missing_cx0, missing_cx1, missing_cy0, missing_cy1),
                20,
                &format!("[{name_missing_results}] missing tracks dialog card"),
                &mut report,
            );
            ui.set_missing_tracks_open(false);
        }
    });

    report.finish();
}

// ---------------------------------------------------------------------------
// Layout invariants
//
// The bugs that actually shipped were geometric, not logical: a fixed-size
// child of a layout is start-aligned, and a stretch spacer collapses under
// `alignment: start`. Neither is visible to a type checker, so they are pinned
// here against the real rendered pixels.
// ---------------------------------------------------------------------------

/// Mirrors `Theme.header-height` and `Theme.player-height`.
const HEADER_HEIGHT: usize = 54;
const PLAYER_HEIGHT: usize = 92;

/// Mirrors the tab geometry declared in `header.slint`.
const TAB_WIDTH: f64 = 96.0;
const TAB_GAP: f64 = 6.0;
const TAB_COUNT: f64 = 5.0;
/// The indicator is `tab-width - 40px` wide.
const TAB_INDICATOR_WIDTH: usize = 56;

const TAB_WIDTH_SHRUNK: f64 = 56.0;
const TAB_GAP_SHRUNK: f64 = 6.0;
const TAB_INDICATOR_WIDTH_SHRUNK: usize = 38;

/// Fixed-size elements are placed by the layout engine, so they must be exact.
/// Text is deliberately not measured this precisely: its width depends on the
/// font stack of the machine running the test.
const EXACT_CENTRE: f64 = 2.0;

/// The tab row is centred in the window and the indicator sits under the first
/// tab. Catches a tab row that drifts off centre as well as a stray indicator.
fn check_header_tabs_centred(frame: &Frame, report: &mut Report) {
    let islands = frame.violet_islands(0, frame.width(), HEADER_HEIGHT - 12, HEADER_HEIGHT);
    let Some(indicator) = islands.first() else {
        report.require(
            false,
            "[01-tracks] header: active-tab indicator was not painted",
        );
        return;
    };

    let tab_width = if frame.width() < 1100 {
        TAB_WIDTH_SHRUNK
    } else {
        TAB_WIDTH
    };
    let tab_gap = if frame.width() < 1100 {
        TAB_GAP_SHRUNK
    } else {
        TAB_GAP
    };
    let tabs_width = TAB_COUNT * (tab_width + tab_gap) - tab_gap;

    // Center tabs in the remaining space between left logo and right actions
    let logo_right = frame
        .ink_extent_x(0, 250, 0, HEADER_HEIGHT - 2)
        .map(|(_, x1)| x1 as f64)
        .unwrap_or(201.0);
    let actions_left = if frame.width() < 1440 {
        frame.width() as f64 - 130.0
    } else {
        frame.width() as f64 - 423.0
    };

    let remaining_width = actions_left - logo_right;
    let expected_tabs_left = logo_right + (remaining_width - tabs_width) / 2.0;

    report.close_to(
        "[01-tracks] header: active-tab indicator centre",
        indicator.centre_x(),
        expected_tabs_left + tab_width / 2.0,
        5.0,
    );
    let expected_indicator_width = if frame.width() < 1100 {
        TAB_INDICATOR_WIDTH_SHRUNK
    } else {
        TAB_INDICATOR_WIDTH
    };
    report.require(
        indicator.width().abs_diff(expected_indicator_width) <= 2,
        format!(
            "[01-tracks] header: active-tab indicator is {}px wide, expected {expected_indicator_width}px",
            indicator.width()
        ),
    );
}

/// Locates the table header and its TRACK / STATUS / LUFS / PLAYS /
/// RATING / ACTIONS column groups. The toolbar sits above, so the first
/// painted band below it is the header.
fn table_header_columns(frame: &Frame) -> Option<Vec<Island>> {
    let (top, bottom) = frame.first_ink_band(0, W, 148, 230)?;
    let columns = frame.ink_islands(0, W, top, bottom + 1);
    (columns.len() == 6).then_some(columns)
}

/// Table header labels and body cells must share one column geometry, otherwise
/// the list looks subtly broken no matter how good the colours are.
fn check_tracks_columns_line_up(frame: &Frame, report: &mut Report) {
    let Some(header_columns) = table_header_columns(frame) else {
        report.require(
            false,
            "[01-tracks] table header TRACK/STATUS/LUFS/PLAYS/RATING/ACTIONS columns were not painted",
        );
        return;
    };
    let header = frame
        .first_ink_band(0, W, 148, 230)
        .expect("table_header_columns found a header band");
    let Some(row) = frame.first_ink_band(0, W, header.1 + 10, header.1 + 90) else {
        report.require(false, "[01-tracks] no track row was painted");
        return;
    };

    // Faint, so the row's right-alignment is measured at the edge of the action
    // buttons' boxes rather than at the 13px glyph inside them.
    let row_columns = frame.faint_islands(0, W, row.0, row.1 + 1);
    if row_columns.is_empty() {
        report.require(false, "[01-tracks] the first track row painted nothing");
        return;
    }

    // A row paints several groups (cover, title, status, duration and one per
    // action button), so match the header labels to the row by position instead
    // of by index.
    let status = header_columns[1].centre_x();
    let nearest = row_columns
        .iter()
        .min_by(|a, b| {
            (a.centre_x() - status)
                .abs()
                .total_cmp(&(b.centre_x() - status).abs())
        })
        .expect("row has at least one painted group");
    report.close_to(
        "[01-tracks] STATUS column centre (header vs row)",
        status,
        nearest.centre_x(),
        EXACT_CENTRE,
    );

    // ACTIONS is right-aligned, so the header label must end exactly where the
    // row's rightmost group does.
    let actions_right = row_columns.last().expect("row is non-empty").x1;
    report.require(
        header_columns[5].x1.abs_diff(actions_right) <= 3,
        format!(
            "[01-tracks] ACTIONS right edge: header x{} vs row x{}",
            header_columns[5].x1, actions_right
        ),
    );
}

/// The transport cluster and the waveform/scrubber both sit in the player's
/// centre column, so their centres must agree with each other.
fn check_player_bar_is_centred(frame: &Frame, report: &mut Report) {
    let top = H - PLAYER_HEIGHT;
    // The 44px play/pause disc is the widest violet element in the upper half.
    let play = frame
        .violet_islands(0, W, top, top + 44)
        .into_iter()
        .find(|island| island.width() >= 40);
    // Measured with the faint threshold: the unplayed waveform bars are dimmer
    // than ordinary content, and they share the centre column with the disc.
    let waveform = frame
        .faint_islands(0, W, top + 44, H)
        .into_iter()
        .max_by_key(Island::width);

    let (Some(play), Some(waveform)) = (play, waveform) else {
        report.require(
            false,
            "[01-tracks] player bar: transport or waveform was not painted",
        );
        return;
    };

    report.close_to(
        "[01-tracks] player bar: transport centre vs waveform centre",
        play.centre_x(),
        waveform.centre_x(),
        EXACT_CENTRE,
    );
}

/// The current lyric line must be scrolled into the middle of the panel. Before
/// the panel laid its lines out explicitly, the built-in scroll view owned
/// `content-y` and this silently never happened.
///
/// The line list itself starts below the panel's own track header: 14px padding,
/// a 44px header row, a 12px gap, a 1px divider and another 12px gap.
const LYRICS_VIEWPORT_TOP: usize = HEADER_HEIGHT + 14 + 44 + 12 + 1 + 12;
/// The panel keeps its 14px bottom padding inside the player bar's height.
const LYRICS_VIEWPORT_BOTTOM: usize = H - PLAYER_HEIGHT - 14;

fn check_lyrics_auto_scrolls(frame: &Frame, report: &mut Report) {
    let panel_left = W - 390;

    // The active line carries its emphasis in the type itself: it is the only
    // near-white text in the list. There is no highlight box painted behind it,
    // which is also what keeps a long line from being clipped by its own frame.
    let Some(highlight) = frame
        .bright_islands(panel_left, W, LYRICS_VIEWPORT_TOP, LYRICS_VIEWPORT_BOTTOM)
        .into_iter()
        .max_by_key(|island| island.pixels)
    else {
        report.require(
            false,
            "[08-lyrics-scrolled] no near-white active lyric line was painted",
        );
        return;
    };

    let viewport_centre = (LYRICS_VIEWPORT_TOP + LYRICS_VIEWPORT_BOTTOM) as f64 / 2.0;
    report.close_to(
        "[08-lyrics-scrolled] active lyric line centre (auto-scroll)",
        highlight.centre_y(),
        viewport_centre,
        // The glyph band sits inside a line box that is centred exactly; the
        // slack is for font metrics differing between machines.
        40.0,
    );
}

/// The directory picker is a modal overlay covering the whole window. Its only
/// always-present control is the violet "Add Music Folder" pill, so finding that
/// pill where the card's footer belongs proves the overlay rendered on top of
/// everything else — and that its geometry follows the declared card size.
fn check_directories_dialog(frame: &Frame, report: &mut Report) {
    // Mirrors `ManageDirectoriesDialog`: a 540x480 card centred in the window,
    // with a 168x34 pill in its 20px-padded footer.
    const CARD_WIDTH: usize = 540;
    const CARD_HEIGHT: usize = 480;
    const PADDING: usize = 20;
    const PILL_WIDTH: usize = 168;

    let card_left = (W - CARD_WIDTH) / 2;
    let card_right = card_left + CARD_WIDTH;
    let card_bottom = (H + CARD_HEIGHT) / 2;

    let Some(add) = frame
        .violet_islands(
            card_left,
            card_right,
            card_bottom - PADDING - 34,
            card_bottom - PADDING,
        )
        .into_iter()
        .max_by_key(|island| island.width())
    else {
        report.require(
            false,
            "[16-directories] the dialog's \"Add Music Folder\" button was not painted",
        );
        return;
    };

    report.close_to(
        "[16-directories] \"Add Music Folder\" width",
        add.width() as f64,
        PILL_WIDTH as f64,
        2.0,
    );
    report.close_to(
        "[16-directories] \"Add Music Folder\" right edge",
        add.x1 as f64,
        (card_right - PADDING) as f64,
        3.0,
    );
}

/// A lyric long enough to wrap must be drawn in full. When the active line was a
/// fixed-height box, a second line fell outside it, was clipped, and simply
/// disappeared — the text looked broken in exactly the way the user saw.
fn check_active_line_is_not_clipped(frame: &Frame, report: &mut Report) {
    let Some(highlight) = frame
        .bright_islands(W - 390, W, LYRICS_VIEWPORT_TOP, LYRICS_VIEWPORT_BOTTOM)
        .into_iter()
        .max_by_key(|island| island.pixels)
    else {
        report.require(
            false,
            "[08b-lyrics-wrapped] the active lyric line was not painted",
        );
        return;
    };

    // One line of 19px text paints a glyph band around 15px tall; two lines
    // paint roughly 38px. A clipped second line leaves this near 15px.
    report.require(
        highlight.height() >= 26,
        format!(
            "[08b-lyrics-wrapped] the wrapped active lyric is only {}px tall — its second line was cut off",
            highlight.height()
        ),
    );
}

/// Each status pill pairs a coloured marker with a label. The marker is a 6px
/// square inside a 22px pill, so when a layout start-aligns it the marker rides
/// ~7px high and the pill reads as broken while every other check still passes.
/// Measured as asymmetry of the pill's *interior* ink about its centre line.
fn check_status_markers_are_centred(frame: &Frame, report: &mut Report) {
    let Some(header_columns) = table_header_columns(frame) else {
        report.require(
            false,
            "[01-tracks] cannot measure status markers without the table header",
        );
        return;
    };
    let status_centre = header_columns[1].centre_x();

    // One band per visible track row.
    let rows = frame.ink_bands(0, W, 190, H - PLAYER_HEIGHT);
    let mut measured = 0;
    for (band_top, band_bottom) in rows {
        // The pill is the row's column group sitting under the STATUS header. The
        // row's own card border spans the whole list width and is faintly painted,
        // so it has to be excluded by bound, or it becomes "the pill".
        let Some(pill) = frame
            .ink_islands(0, W, band_top, band_bottom + 1)
            .into_iter()
            .filter(|island| (40..=200).contains(&island.width()))
            .min_by(|a, b| {
                (a.centre_x() - status_centre)
                    .abs()
                    .total_cmp(&(b.centre_x() - status_centre).abs())
            })
        else {
            continue;
        };

        let Some((pill_top, pill_bottom)) =
            frame.ink_extent_y(pill.x0, pill.x1 + 1, band_top, band_bottom + 1)
        else {
            continue;
        };
        let centre = (pill_top + pill_bottom) as f64 / 2.0;

        // The marker sits 5px clear of the label, so grouping the pill's interior
        // with a 3px gap isolates the marker from the text. Measuring marker and
        // label together made the result depend on the platform's glyph metrics:
        // the same layout passes on Linux and lands 4px off on macOS.
        let Some(marker) = frame
            .islands(
                pill.x0 + 3,
                pill.x1.saturating_sub(2),
                pill_top + 2,
                pill_bottom,
                FAINT_LUMA,
                3,
            )
            .into_iter()
            .find(|island| island.width() <= 10)
        else {
            continue;
        };
        let Some((marker_top, marker_bottom)) =
            frame.ink_extent_y(marker.x0, marker.x1 + 1, pill_top + 2, pill_bottom)
        else {
            continue;
        };

        let marker_centre = (marker_top + marker_bottom) as f64 / 2.0;
        report.close_to(
            &format!("[01-tracks] status marker centre (row at y{band_top})"),
            marker_centre,
            centre,
            EXACT_CENTRE,
        );
        measured += 1;
    }

    report.require(
        measured > 0,
        "[01-tracks] no status pills were measured in the track list",
    );
}

/// Artwork has to reach the list. This is the regression the views originally
/// shipped with: a `cover` field nothing ever populated, so every row drew its
/// placeholder forever. The harness gives the first rows a solid stand-in colour,
/// so "is a cover painted here?" is exactly a pixel test.
fn check_cover_art_is_painted(
    frame: &Frame,
    report: &mut Report,
    name: &str,
    region: (usize, usize, usize, usize),
) {
    let (x0, x1, y0, y1) = region;
    let painted = (y0..y1.min(frame.height()))
        .any(|y| (x0..x1.min(frame.width())).any(|x| frame.pixel(x, y) == COVER_TINT));
    report.require(
        painted,
        format!("[{name}] no cover artwork was painted in {region:?}"),
    );
}

/// The album tab is a card grid, and the grid is geometry the type checker
/// cannot see: a broken `grid-columns`/`album-rows` pairing silently drops cards
/// off the end of a row or stacks them in one column.
fn check_album_grid(frame: &Frame, report: &mut Report) {
    // A cover card is at least this wide at the narrowest supported window; text
    // runs and the floating batch pill are not, which keeps merged text bands from
    // being mistaken for a row of artwork.
    const MIN_CARD_W: usize = 100;

    // Artwork bands are the ones whose ink groups are tall (the cover art, or its
    // placeholder glyph); the name/artist/status bands are one text line each, so
    // this skips them without needing to know the card's internal spacing.
    let mut artwork_rows: Vec<Vec<Island>> = Vec::new();
    for (top, bottom) in frame.ink_bands(0, W, 120, H - PLAYER_HEIGHT) {
        let islands = frame.ink_islands(0, W, top, bottom + 1);
        if islands.len() >= crate::ALBUM_GRID_COLUMNS
            && islands
                .iter()
                .all(|i| i.height() >= 24 && i.width() >= MIN_CARD_W)
        {
            artwork_rows.push(islands);
        }
    }

    let Some(first) = artwork_rows.first() else {
        report.require(
            false,
            "[02-albums] found no row of album artwork — the grid did not render",
        );
        return;
    };

    report.close_to(
        &format!(
            "[02-albums] covers per row (grid-columns = {})",
            crate::ALBUM_GRID_COLUMNS
        ),
        first.len() as f64,
        crate::ALBUM_GRID_COLUMNS as f64,
        0.5,
    );

    // Evenly spaced cards: consecutive centre-to-centre gaps must match.
    let centres: Vec<f64> = first.iter().map(|i| i.centre_x()).collect();
    let gaps: Vec<f64> = centres.windows(2).map(|w| w[1] - w[0]).collect();
    if let (Some(min), Some(max)) = (
        gaps.iter()
            .cloned()
            .fold(None, |a: Option<f64>, b| Some(a.map_or(b, |a| a.min(b)))),
        gaps.iter()
            .cloned()
            .fold(None, |a: Option<f64>, b| Some(a.map_or(b, |a| a.max(b)))),
    ) {
        report.close_to("[02-albums] cards are evenly spaced", max, min, 2.0);
    }

    // Rows share their columns: the second row's covers sit under the first's.
    report.require(
        artwork_rows.len() >= 2,
        format!(
            "[02-albums] expected a multi-row grid, measured {} artwork row(s)",
            artwork_rows.len()
        ),
    );
    for (row_idx, row) in artwork_rows.iter().enumerate().skip(1) {
        let centres: Vec<f64> = row.iter().map(|i| i.centre_x()).collect();
        for (col, centre) in centres.iter().enumerate().take(crate::ALBUM_GRID_COLUMNS) {
            let Some(expected) = first.get(col).map(|i| i.centre_x()) else {
                continue;
            };
            report.close_to(
                &format!("[02-albums] row {row_idx} column {col} aligns with row 0"),
                *centre,
                expected,
                2.0,
            );
        }
    }
}

/// A labelled button centres its icon on its label. The icon is drawn with a
/// fixed size inside a horizontal layout, so it needs the same explicit `y`.
fn check_button_icon_is_centred(frame: &Frame, report: &mut Report, name: &str, button: Island) {
    // The icon occupies the button's 12px left padding plus its 16px box; the
    // label follows at the 7px spacing.
    let icon = frame.centroid_y(button.x0 + 8, button.x0 + 32, button.y0, button.y1 + 1);
    let label = frame.centroid_y(
        button.x0 + 36,
        button.x1.saturating_sub(4),
        button.y0,
        button.y1 + 1,
    );

    match (icon, label) {
        (Some((icon, _)), Some((label, _))) => report.close_to(
            &format!("[{name}] button icon centre vs label centre"),
            icon,
            label,
            EXACT_CENTRE,
        ),
        _ => report.require(
            false,
            format!("[{name}] could not measure the button at {button:?} — icon or label missing"),
        ),
    }
}

/// The header's labelled actions (Add Folder, Download All) sit at the right of
/// the app header.
fn check_header_action_icons_are_centred(frame: &Frame, report: &mut Report) {
    if frame.width() >= 1440 {
        let buttons: Vec<Island> = frame
            .islands(
                frame.width() - 450,
                frame.width(),
                0,
                HEADER_HEIGHT - 2,
                FAINT_LUMA,
                2,
            )
            .into_iter()
            .filter(|island| island.width() > 60)
            .collect();

        report.require(
            !buttons.is_empty(),
            format!(
                "[{}] no labelled header actions were painted",
                frame.width()
            ),
        );
        for (index, button) in buttons.iter().enumerate() {
            check_button_icon_is_centred(frame, report, &format!("header action {index}"), *button);
        }
    } else {
        // Below 1440px: ToolbarButtons are icon-only (34px wide)
        let buttons: Vec<Island> = frame
            .islands(
                frame.width() - 160,
                frame.width(),
                0,
                HEADER_HEIGHT - 2,
                FAINT_LUMA,
                2,
            )
            .into_iter()
            .filter(|island| island.width() >= 28 && island.width() <= 45)
            .collect();

        report.require(
            buttons.len() == 3,
            format!(
                "[{}] expected 3 icon-only header actions, found {}",
                frame.width(),
                buttons.len()
            ),
        );
        for (index, button) in buttons.iter().enumerate() {
            let icon = frame.centroid_y(button.x0, button.x1 + 1, button.y0, button.y1 + 1);
            if let Some((icon_y, _)) = icon {
                report.close_to(
                    &format!("[header action {index}] button vertical centre"),
                    icon_y,
                    HEADER_HEIGHT as f64 / 2.0,
                    2.0,
                );
            }
        }
    }
}

/// Asserts that none of the three header regions (Left logo, Center tabs, Right actions)
/// overlap each other at the given resolution.
fn check_header_regions_no_overlap(frame: &Frame, name: &str, report: &mut Report) {
    let w = frame.width();

    let tab_idx = if name.starts_with("view-01") {
        0
    } else if name.starts_with("view-02") {
        1
    } else if name.starts_with("view-03") {
        2
    } else if name.starts_with("view-04") {
        3
    } else if name.starts_with("view-05") {
        4
    } else {
        return;
    };

    // 1. Left logo + title region
    let Some(logo_extent) = frame.ink_extent_x(0, 250, 0, HEADER_HEIGHT - 2) else {
        report.record_failure(format!("[{name}] left logo and title must be painted"));
        return;
    };
    let logo_right = logo_extent.1;

    // 2. Center nav tabs region
    //
    // The violet-accented Download button lives in the same bottom band of the header
    // and is wider than the tab underline, so the search has to stop at the action
    // cluster instead of scanning the whole header (otherwise the button is picked up
    // as "the indicator" and the tabs appear to sit next to the window edge).
    let search_start = if w < 1440 {
        w.saturating_sub(160)
    } else {
        w.saturating_sub(450)
    };
    let violet = frame.violet_islands(
        logo_extent.1,
        search_start,
        HEADER_HEIGHT - 12,
        HEADER_HEIGHT,
    );
    let Some(indicator) = violet.first() else {
        // Tab indicator only exists when one of the tabs 0..5 is active
        return;
    };
    let tab_width = if w < 1100 {
        TAB_WIDTH_SHRUNK
    } else {
        TAB_WIDTH
    };
    let tab_gap = if w < 1100 { TAB_GAP_SHRUNK } else { TAB_GAP };
    let tabs_width = 5.0 * tab_width + 4.0 * tab_gap;

    let tabs_left =
        indicator.centre_x() - tab_width / 2.0 - (tab_idx as f64) * (tab_width + tab_gap);
    let tabs_right = tabs_left + tabs_width;

    // 3. Right action toolbar buttons region
    let buttons = frame.islands(search_start, w, 0, HEADER_HEIGHT - 2, FAINT_LUMA, 2);
    report.require(
        !buttons.is_empty(),
        format!("[{name}] right toolbar buttons were not painted"),
    );
    let actions_left = buttons.first().map(|b| b.x0).unwrap_or(w - 130);

    // Assert: No overlap between adjacent regions
    report.require(
        logo_right < tabs_left as usize,
        format!("[{name}] Left logo (x={logo_right}) overlaps with tabs (x={tabs_left:.1})"),
    );
    report.require(
        (tabs_right as usize) < actions_left,
        format!(
            "[{name}] Center tabs (x={tabs_right:.1}) overlaps with right actions (x={actions_left}) - overlap is {:.1}px",
            tabs_right - actions_left as f64
        ),
    );

    // Clearance assertion: at least 16px clearance between adjacent regions
    let left_clearance = tabs_left - logo_right as f64;
    let right_clearance = actions_left as f64 - tabs_right;
    report.require(
        left_clearance >= 16.0,
        format!("[{name}] Left clearance too small: {left_clearance:.1}px (expected >= 16px)"),
    );
    report.require(
        right_clearance >= 16.0,
        format!("[{name}] Right clearance too small: {right_clearance:.1}px (expected >= 16px)"),
    );
}

/// The first painted thing inside an empty state is its icon (or its call to
/// action), and it must be centred in the view that owns it.
fn check_region_centred(
    frame: &Frame,
    report: &mut Report,
    name: &str,
    view_x0: usize,
    view_x1: usize,
    y0: usize,
    y1: usize,
) {
    let Some((top, bottom)) = frame.first_ink_band(view_x0, view_x1, y0, y1) else {
        report.require(
            false,
            format!(
                "[{name}] nothing painted between y{y0} and y{y1}, expected a centred empty state"
            ),
        );
        return;
    };

    let Some((centre, _)) = frame.centroid_x(view_x0, view_x1, top, bottom + 1) else {
        report.require(
            false,
            format!("[{name}] could not measure the painted region"),
        );
        return;
    };

    report.close_to(
        &format!("[{name}] empty state centre"),
        centre,
        (view_x0 + view_x1) as f64 / 2.0,
        EXACT_CENTRE,
    );
}

// ---------------------------------------------------------------------------
// README showcase screenshots
//
// Unlike the snapshot gate above, this is not a pass/fail check: it paints a
// polished, real-looking library and writes the screenshots used by the README.
// It lives behind `#[ignore]` so `cargo test` never rewrites committed images.
// Run with: `cargo test -p lyrics-desktop generate_readme_showcase_screenshots -- --ignored`
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const SHOWCASE_SIZE: usize = 128;

    /// Start, end, accent — one distinct scheme per cover variant. Variant 1 is
    /// the violet/indigo cover used by the Now Playing stage.
    const SHOWCASE_PALETTES: [([u8; 3], [u8; 3], [u8; 3]); 10] = [
        ([127, 29, 29], [251, 146, 60], [254, 215, 170]), // warm coral
        ([30, 27, 75], [167, 139, 250], [221, 214, 254]), // violet indigo
        ([120, 53, 15], [251, 191, 36], [254, 240, 138]), // sunset amber
        ([6, 78, 59], [45, 212, 191], [167, 243, 208]),   // emerald teal
        ([76, 5, 25], [244, 63, 94], [254, 205, 211]),    // crimson dusk
        ([8, 47, 73], [34, 211, 238], [165, 243, 252]),   // midnight cyan
        ([30, 41, 59], [203, 172, 90], [253, 230, 138]),  // slate gold
        ([76, 29, 79], [244, 114, 182], [251, 207, 232]), // rose plum
        ([12, 74, 110], [59, 130, 246], [191, 219, 254]), // ocean cobalt
        ([20, 52, 30], [132, 204, 22], [217, 249, 157]),  // forest lime
    ];

    fn rgb_f32(rgb: [u8; 3]) -> [f32; 3] {
        [rgb[0] as f32, rgb[1] as f32, rgb[2] as f32]
    }

    /// A procedural album cover: diagonal gradient, radial vignette, vinyl
    /// grooves, a diagonal sheen and a coloured centre label.
    fn showcase_cover(variant: usize) -> slint::Image {
        let (start, end, accent) = SHOWCASE_PALETTES[variant % SHOWCASE_PALETTES.len()];
        let (start, end, accent) = (rgb_f32(start), rgb_f32(end), rgb_f32(accent));
        let mut buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(
            SHOWCASE_SIZE as u32,
            SHOWCASE_SIZE as u32,
        );
        let last = (SHOWCASE_SIZE - 1) as f32;

        for (y, row) in buffer
            .make_mut_slice()
            .as_chunks_mut::<SHOWCASE_SIZE>()
            .0
            .iter_mut()
            .enumerate()
        {
            for (x, pixel) in row.iter_mut().enumerate() {
                let fx = x as f32 / last;
                let fy = y as f32 / last;

                let diagonal = (fx + fy) * 0.5;
                let eased = diagonal * diagonal * (3.0 - 2.0 * diagonal);
                let mut color = [
                    start[0] + (end[0] - start[0]) * eased,
                    start[1] + (end[1] - start[1]) * eased,
                    start[2] + (end[2] - start[2]) * eased,
                ];

                let dx = fx - 0.5;
                let dy = fy - 0.5;
                let radius =
                    ((dx * dx + dy * dy).sqrt() / std::f32::consts::FRAC_1_SQRT_2).clamp(0.0, 1.0);
                let vignette = 1.0 - 0.38 * radius.powf(1.8);
                for channel in &mut color {
                    *channel *= vignette;
                }

                let grooves = ((radius * 24.0).sin().powi(2)) * 0.14 * (1.0 - radius);
                for (channel, tint) in color.iter_mut().zip(accent) {
                    *channel += (tint - *channel) * grooves;
                }

                let sheen = (-((fx - fy - 0.16).abs() * 7.0)).exp() * 0.10;
                for channel in &mut color {
                    *channel += (255.0 - *channel) * sheen;
                }

                if radius < 0.14 {
                    let label = (1.0 - radius / 0.14).powf(0.6) * 0.78;
                    for (channel, tint) in color.iter_mut().zip(accent) {
                        *channel += (tint - *channel) * label;
                    }
                    if radius < 0.028 {
                        for channel in &mut color {
                            *channel *= 0.35;
                        }
                    }
                }

                *pixel = slint::Rgba8Pixel {
                    r: color[0].round().clamp(0.0, 255.0) as u8,
                    g: color[1].round().clamp(0.0, 255.0) as u8,
                    b: color[2].round().clamp(0.0, 255.0) as u8,
                    a: 255,
                };
            }
        }

        slint::Image::from_rgba8(buffer)
    }

    /// Ten realistic, ASCII-only tracks so no headless font has to resolve CJK
    /// or Devanagari glyphs. Index 1 is the "now playing" track.
    fn showcase_tracks() -> Vec<TrackData> {
        const TRACKS: [(&str, &str, &str, &str, &str); 10] = [
            (
                "Bohemian Rhapsody",
                "Queen",
                "A Night at the Opera",
                "5:55",
                "synced",
            ),
            (
                "All the Things She Said",
                "t.A.T.u.",
                "200 KM/H in the Wrong Lane",
                "3:34",
                "synced",
            ),
            ("Do I Wanna Know?", "Arctic Monkeys", "AM", "4:32", "synced"),
            (
                "Blinding Lights",
                "The Weeknd",
                "After Hours",
                "3:20",
                "plain",
            ),
            (
                "Instant Crush",
                "Daft Punk",
                "Random Access Memories",
                "5:37",
                "synced",
            ),
            ("Creep", "Radiohead", "Pablo Honey", "3:58", "suspicious"),
            (
                "Viva La Vida",
                "Coldplay",
                "Viva la Vida or Death and All His Friends",
                "4:01",
                "synced",
            ),
            ("Dreams", "Fleetwood Mac", "Rumours", "4:17", "plain"),
            (
                "The Less I Know the Better",
                "Tame Impala",
                "Currents",
                "3:36",
                "missing",
            ),
            (
                "Young and Beautiful",
                "Lana Del Rey",
                "The Great Gatsby",
                "3:56",
                "suspicious",
            ),
        ];

        TRACKS
            .into_iter()
            .enumerate()
            .map(
                |(index, (title, artist, album, duration, status))| TrackData {
                    path: SharedString::from(format!("C:\\Music\\{artist} - {title}.flac")),
                    artist: SharedString::from(artist),
                    title: SharedString::from(title),
                    album: SharedString::from(album),
                    duration: SharedString::from(duration),
                    status: SharedString::from(status),
                    has_lyrics: status != "missing",
                    cover: showcase_cover(index),
                    has_cover: true,
                    is_favorite: false,
                    is_selected: false,
                    genre: SharedString::default(),
                    year: 0,
                    bitrate_kbps: 0,
                    has_word_timings: false,
                    loudness_lufs: 0.0,
                    has_loudness: false,
                    play_count: 0,
                    rating: 0,
                },
            )
            .collect()
    }

    fn showcase_albums() -> Vec<AlbumData> {
        const ALBUMS: [(&str, &str, i32, i32); 10] = [
            ("A Night at the Opera", "Queen", 12, 11),
            ("200 KM/H in the Wrong Lane", "t.A.T.u.", 12, 10),
            ("AM", "Arctic Monkeys", 12, 9),
            ("After Hours", "The Weeknd", 14, 8),
            ("Random Access Memories", "Daft Punk", 13, 12),
            ("Pablo Honey", "Radiohead", 12, 7),
            (
                "Viva la Vida or Death and All His Friends",
                "Coldplay",
                10,
                9,
            ),
            ("Rumours", "Fleetwood Mac", 11, 10),
            ("Currents", "Tame Impala", 13, 6),
            ("The Great Gatsby", "Lana Del Rey", 14, 8),
        ];

        ALBUMS
            .into_iter()
            .enumerate()
            .map(
                |(index, (name, artist, track_count, synced_count))| AlbumData {
                    path: SharedString::from(format!("C:\\Music\\{artist} - {name}\\01.flac")),
                    name: SharedString::from(name),
                    artist: SharedString::from(artist),
                    track_count,
                    synced_count,
                    cover: showcase_cover(index),
                    has_cover: true,
                },
            )
            .collect()
    }

    fn showcase_artists() -> Vec<ArtistData> {
        const ARTISTS: [(&str, i32, i32, i32); 10] = [
            ("Queen", 42, 4, 38),
            ("t.A.T.u.", 18, 2, 15),
            ("Arctic Monkeys", 36, 5, 31),
            ("The Weeknd", 48, 6, 40),
            ("Daft Punk", 29, 3, 27),
            ("Radiohead", 54, 7, 46),
            ("Coldplay", 61, 8, 55),
            ("Fleetwood Mac", 33, 4, 30),
            ("Tame Impala", 27, 3, 22),
            ("Lana Del Rey", 45, 6, 39),
        ];

        ARTISTS
            .into_iter()
            .map(
                |(name, track_count, album_count, synced_count)| ArtistData {
                    name: SharedString::from(name),
                    track_count,
                    album_count,
                    synced_count,
                },
            )
            .collect()
    }

    /// Sixteen synced "All the Things She Said" lines running 00:04 to 01:42.
    /// Index 7 is the active line the panels scroll to.
    fn showcase_lyrics() -> Vec<LyricLine> {
        const LINES: [(f32, &str); 16] = [
            (4.0, "All the things she said"),
            (9.0, "All the things she said"),
            (14.0, "Running through my head"),
            (20.0, "Running through my head"),
            (26.0, "Running through my head"),
            (32.0, "This is not enough"),
            (38.0, "I'm all mixed up, feeling cornered and rushed"),
            (45.0, "They say it's my fault, but I want her so much"),
            (52.0, "Wanna fly her away where the sun and rain"),
            (59.0, "Come over me, over me"),
            (66.0, "All the things she said"),
            (74.0, "All the things she said"),
            (82.0, "Running through my head"),
            (90.0, "Running through my head"),
            (96.0, "This is not enough"),
            (102.0, "I'm all mixed up, feeling cornered and rushed"),
        ];

        LINES
            .into_iter()
            .map(|(timestamp, text)| LyricLine {
                timestamp,
                text: SharedString::from(text),
                translation: SharedString::default(),
            })
            .collect()
    }

    /// 144 bars with a slow musical envelope and lighter per-bar detail.
    fn showcase_waveform() -> Vec<f32> {
        (0..crate::WAVEFORM_BARS)
            .map(|index| {
                let position = index as f32 / (crate::WAVEFORM_BARS - 1) as f32;
                let envelope = 0.55 + 0.30 * (position * std::f32::consts::PI * 2.0).sin();
                let detail = 0.65 + 0.35 * (index as f32 * 0.75).sin().abs();
                (envelope * detail).clamp(0.07, 1.0)
            })
            .collect()
    }

    fn showcase_health_rows() -> Vec<HealthTrackRow> {
        vec![
            HealthTrackRow {
                path: SharedString::from("C:\\Music\\Queen - Bohemian Rhapsody.flac"),
                title: SharedString::from("Bohemian Rhapsody"),
                artist: SharedString::from("Queen"),
                album: SharedString::from("A Night at the Opera"),
                duration: SharedString::from("5:55"),
                status: SharedString::from("suspicious"),
                category: SharedString::from("wrong_song"),
                category_label: SharedString::from("Wrong Song"),
                reason: SharedString::from(
                    "Matched lyrics run 41s shorter than the tagged duration",
                ),
                is_safe: true,
                suggested_offset_ms: 0,
                cover: showcase_cover(0),
                has_cover: true,
            },
            HealthTrackRow {
                path: SharedString::from("C:\\Music\\Radiohead - Creep.flac"),
                title: SharedString::from("Creep"),
                artist: SharedString::from("Radiohead"),
                album: SharedString::from("Pablo Honey"),
                duration: SharedString::from("3:58"),
                status: SharedString::from("suspicious"),
                category: SharedString::from("offset"),
                category_label: SharedString::from("Timing Offset"),
                reason: SharedString::from("Lyric timestamps lead the audio by about 1.2s"),
                is_safe: true,
                suggested_offset_ms: 1200,
                cover: showcase_cover(5),
                has_cover: true,
            },
            HealthTrackRow {
                path: SharedString::from("C:\\Music\\Lana Del Rey - Young and Beautiful.flac"),
                title: SharedString::from("Young and Beautiful"),
                artist: SharedString::from("Lana Del Rey"),
                album: SharedString::from("The Great Gatsby"),
                duration: SharedString::from("3:56"),
                status: SharedString::from("suspicious"),
                category: SharedString::from("too_long"),
                category_label: SharedString::from("Length Mismatch"),
                reason: SharedString::from(
                    "47 lyric lines for a 3:56 track — longer than expected",
                ),
                is_safe: true,
                suggested_offset_ms: 0,
                cover: showcase_cover(9),
                has_cover: true,
            },
            HealthTrackRow {
                path: SharedString::from(
                    "C:\\Music\\Tame Impala - The Less I Know the Better.flac",
                ),
                title: SharedString::from("The Less I Know the Better"),
                artist: SharedString::from("Tame Impala"),
                album: SharedString::from("Currents"),
                duration: SharedString::from("3:36"),
                status: SharedString::from("missing"),
                category: SharedString::from("missing"),
                category_label: SharedString::from("Missing Lyrics"),
                reason: SharedString::from("No .lrc file and no lyrics embedded in the tags"),
                is_safe: false,
                suggested_offset_ms: 0,
                cover: showcase_cover(8),
                has_cover: true,
            },
            HealthTrackRow {
                path: SharedString::from("C:\\Music\\Fleetwood Mac - Dreams.flac"),
                title: SharedString::from("Dreams"),
                artist: SharedString::from("Fleetwood Mac"),
                album: SharedString::from("Rumours"),
                duration: SharedString::from("4:17"),
                status: SharedString::from("plain"),
                category: SharedString::from("plain"),
                category_label: SharedString::from("Plain Only"),
                reason: SharedString::from("Plain lyrics found, but there are no timestamps"),
                is_safe: true,
                suggested_offset_ms: 0,
                cover: showcase_cover(7),
                has_cover: true,
            },
            HealthTrackRow {
                path: SharedString::from("C:\\Music\\Arctic Monkeys - Do I Wanna Know.flac"),
                title: SharedString::from("Do I Wanna Know?"),
                artist: SharedString::from("Arctic Monkeys"),
                album: SharedString::from("AM"),
                duration: SharedString::from("4:32"),
                status: SharedString::from("suspicious"),
                category: SharedString::from("wrong_song"),
                category_label: SharedString::from("Wrong Song"),
                reason: SharedString::from("Provider returned a cover band performance"),
                is_safe: false,
                suggested_offset_ms: 0,
                cover: showcase_cover(2),
                has_cover: true,
            },
            HealthTrackRow {
                path: SharedString::from("C:\\Music\\Coldplay - Viva La Vida.flac"),
                title: SharedString::from("Viva La Vida"),
                artist: SharedString::from("Coldplay"),
                album: SharedString::from("Viva la Vida or Death and All His Friends"),
                duration: SharedString::from("4:01"),
                status: SharedString::from("suspicious"),
                category: SharedString::from("offset"),
                category_label: SharedString::from("Timing Offset"),
                reason: SharedString::from("Lyrics trail the audio by about 800ms"),
                is_safe: true,
                suggested_offset_ms: 800,
                cover: showcase_cover(6),
                has_cover: true,
            },
        ]
    }

    fn showcase_editor_lines() -> Vec<EditorSyncedLine> {
        const LINES: [(f32, &str); 8] = [
            (0.0, "Is this the real life?"),
            (18.4, "Is this just fantasy?"),
            (24.1, "Caught in a landslide, no escape from reality"),
            (29.6, "Open your eyes, look up to the skies and see"),
            (35.2, "I'm just a poor boy, I need no sympathy"),
            (41.8, "Because I'm easy come, easy go"),
            (44.9, "Little high, little low"),
            (48.0, "Anyway the wind blows, doesn't really matter to me"),
        ];

        LINES
            .into_iter()
            .enumerate()
            .map(|(index, (timestamp, text))| EditorSyncedLine {
                line_number: index as i32 + 1,
                timestamp,
                timestamp_str: SharedString::from(format!(
                    "{:02}:{:05.2}",
                    (timestamp / 60.0) as i32,
                    timestamp % 60.0
                )),
                text: SharedString::from(text),
            })
            .collect()
    }

    fn showcase_batch_logs() -> Vec<BatchLogEntry> {
        vec![
            BatchLogEntry {
                timestamp: SharedString::from("14:02:11"),
                track_title: SharedString::from("Bohemian Rhapsody"),
                track_artist: SharedString::from("Queen"),
                details: SharedString::from("✓ LRCLib (synced)  •  ✓ NetEase (synced)"),
                action_text: SharedString::from("→ Saved synced lyrics from LRCLib"),
                badge_text: SharedString::from("SYNCED"),
                badge_type: SharedString::from("synced"),
                audio_path: SharedString::new(),
            },
            BatchLogEntry {
                timestamp: SharedString::from("14:02:14"),
                track_title: SharedString::from("Blinding Lights"),
                track_artist: SharedString::from("The Weeknd"),
                details: SharedString::from("✓ LRCLib (plain)  •  ✗ NetEase (artist mismatch)"),
                action_text: SharedString::from("→ Saved plain lyrics from LRCLib"),
                badge_text: SharedString::from("PLAIN"),
                badge_type: SharedString::from("plain"),
                audio_path: SharedString::new(),
            },
            BatchLogEntry {
                timestamp: SharedString::from("14:02:17"),
                track_title: SharedString::from("The Less I Know the Better"),
                track_artist: SharedString::from("Tame Impala"),
                details: SharedString::from(
                    "✗ LRCLib  |  ✗ NetEase (artist mismatch)  |  ✗ Megalobiz (score 61% < 75%)",
                ),
                action_text: SharedString::new(),
                badge_text: SharedString::from("NOT FOUND"),
                badge_type: SharedString::from("missing"),
                audio_path: SharedString::from(
                    "/music/tame-impala-currents/the-less-i-know-the-better.flac",
                ),
            },
            BatchLogEntry {
                timestamp: SharedString::from("14:02:21"),
                track_title: SharedString::from("Dreams"),
                track_artist: SharedString::from("Fleetwood Mac"),
                details: SharedString::from("✓ LRCLib (synced)  •  ⚠ Megalobiz (rate limited)"),
                action_text: SharedString::from("→ Saved synced lyrics from LRCLib"),
                badge_text: SharedString::from("SYNCED"),
                badge_type: SharedString::from("synced"),
                audio_path: SharedString::new(),
            },
        ]
    }

    /// The provider states belonging to the chooser fixture, one row per
    /// candidate, all successfully resolved.
    fn showcase_chooser_states() -> Vec<ProviderSearchState> {
        chooser_candidates()
            .into_iter()
            .map(|candidate| ProviderSearchState {
                provider: candidate.provider,
                state: SharedString::from("found"),
                detail: SharedString::from(format!("{}% match", candidate.score)),
            })
            .collect()
    }

    /// Renders the current window at 1280x820 into the repository's `assets/`
    /// folder, where the README screenshots live.
    fn save_asset_png(filename: &str) {
        let window = window();
        window.set_size(slint::PhysicalSize::new(WIDTH, HEIGHT));
        window.dispatch_event(slint::platform::WindowEvent::Resized {
            size: slint::LogicalSize::new(WIDTH as f32, HEIGHT as f32),
        });
        window.request_redraw();
        settle(600);
        slint::platform::update_timers_and_animations();

        let mut buffer = vec![
            PremultipliedRgbaColor {
                red: 0,
                green: 0,
                blue: 0,
                alpha: 255,
            };
            (WIDTH * HEIGHT) as usize
        ];
        let rendered = window.draw_if_needed(|renderer| {
            renderer.render(&mut buffer, WIDTH as usize);
        });
        assert!(rendered, "{filename}: window had no dirty region to render");

        let mut img = image::RgbaImage::new(WIDTH, HEIGHT);
        for (index, px) in buffer.iter().enumerate() {
            img.put_pixel(
                (index as u32) % WIDTH,
                (index as u32) / WIDTH,
                image::Rgba([px.red, px.green, px.blue, px.alpha]),
            );
        }

        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../assets")
            .join(filename);
        std::fs::create_dir_all(path.parent().expect("assets directory")).expect("create assets");
        img.save(&path).expect("write showcase screenshot");
        println!("wrote {}", path.display());
    }

    #[test]
    #[ignore = "generates the README screenshots; run explicitly with --ignored"]
    fn generate_readme_showcase_screenshots() {
        with_app(5_000, |ui| {
            ui.set_is_dark(true);

            let tracks = showcase_tracks();
            let playing_path = tracks[1].path.clone();
            ui.set_tracks(ModelRc::new(VecModel::from(tracks.clone())));
            ui.set_queue_tracks(ModelRc::new(VecModel::from(tracks.clone())));
            ui.set_current_queue_index(1);
            ui.set_tracks_summary(
                "10 tracks | 5 synced | 2 plain | 1 missing | 2 suspicious".into(),
            );

            let albums = showcase_albums();
            let album_count = albums.len();
            ui.set_albums(ModelRc::new(VecModel::from(albums)));
            ui.set_album_rows(ModelRc::new(VecModel::from(crate::album_rows(album_count))));
            ui.set_album_detail_mode(false);

            ui.set_artists(ModelRc::new(VecModel::from(showcase_artists())));
            ui.set_selected_artist_index(0);
            ui.set_artist_tracks(ModelRc::new(VecModel::from(tracks.clone())));

            ui.set_lyrics_lines(ModelRc::new(VecModel::from(showcase_lyrics())));
            ui.set_active_line_index(7);
            ui.set_lyrics_status("synced".into());
            ui.set_lyrics_offset_ms(0);
            ui.set_has_track(true);
            ui.set_has_lyrics(true);

            ui.set_track_title("All the Things She Said".into());
            ui.set_track_subtitle("t.A.T.u.".into());
            ui.set_track_album("200 KM/H in the Wrong Lane".into());
            ui.set_track_cover(showcase_cover(1));
            ui.set_has_cover(true);
            ui.set_playing_path(playing_path);
            ui.set_is_playing(true);
            ui.set_seek_position(0.38);
            ui.set_position_text("1:21".into());
            ui.set_duration_text("3:34".into());
            ui.set_volume(0.72);
            ui.set_waveform_data(ModelRc::new(VecModel::from(showcase_waveform())));
            ui.set_repeat_mode(1);
            ui.set_shuffle_enabled(true);

            ui.set_lyrics_visible(false);
            ui.set_queue_visible(false);
            ui.set_now_playing_visible(false);
            ui.set_directories_open(false);
            ui.set_chooser_open(false);
            ui.set_editor_open(false);
            ui.set_batch_download_open(false);
            ui.set_batch_is_running(false);
            ui.set_batch_is_finished(false);
            ui.set_batch_pill_dismissed(true);
            ui.set_mini_player_mode(false);

            // 1. Tracks
            ui.set_active_tab(0);
            save_asset_png("screenshot.png");

            // 2. Tracks with the side lyrics panel open and scrolled to line 7.
            ui.set_lyrics_visible(true);
            save_asset_png("screenshot-lyrics.png");

            // 3. Fullscreen Now Playing stage over the same violet/indigo cover.
            ui.set_lyrics_visible(false);
            ui.set_now_playing_visible(true);
            ui.set_dominant_color_1(slint::Color::from_rgb_u8(139, 92, 246));
            ui.set_dominant_color_2(slint::Color::from_rgb_u8(79, 70, 229));
            save_asset_png("screenshot-now-playing.png");
            ui.set_now_playing_visible(false);

            // 4. Health
            ui.set_active_tab(3);
            ui.set_health_active_view_tab(0);
            ui.set_health_issue_filter(0);
            ui.set_health_total_count(1248);
            ui.set_health_synced_count(982);
            ui.set_health_plain_count(114);
            ui.set_health_missing_count(118);
            ui.set_health_suspicious_count(34);
            ui.set_health_safe_issues_count(22);
            ui.set_health_wrong_song_count(9);
            ui.set_health_offset_count(12);
            ui.set_health_too_short_long_count(13);
            ui.set_health_issues(ModelRc::new(VecModel::from(showcase_health_rows())));
            save_asset_png("screenshot-health.png");

            // 5. Compare lyrics across providers, over the populated Tracks view.
            ui.set_active_tab(0);
            ui.set_chooser_track_title("All the Things She Said".into());
            ui.set_chooser_track_artist("t.A.T.u.".into());
            ui.set_chooser_track_album("200 KM/H in the Wrong Lane".into());
            ui.set_chooser_track_cover(showcase_cover(1));
            ui.set_chooser_track_has_cover(true);
            ui.set_chooser_search_title("All the Things She Said".into());
            ui.set_chooser_search_artist("t.A.T.u.".into());
            ui.set_chooser_search_album("200 KM/H in the Wrong Lane".into());
            ui.set_chooser_is_searching(false);
            ui.set_chooser_search_status(SharedString::new());
            ui.set_chooser_candidates(ModelRc::new(VecModel::from(chooser_candidates())));
            ui.set_chooser_provider_states(ModelRc::new(VecModel::from(showcase_chooser_states())));
            ui.set_chooser_selected_index(0);
            ui.set_chooser_body_mode(0);
            ui.set_chooser_preview_lines(ModelRc::new(VecModel::from(chooser_preview_lyrics())));
            ui.set_chooser_preview_position(12.66);
            ui.set_chooser_preview_duration(212.0);
            ui.set_chooser_preview_playing(true);
            ui.set_chooser_preview_active_line(4);
            ui.set_chooser_open(true);
            save_asset_png("screenshot-chooser.png");
            ui.set_chooser_open(false);

            // 6. Synced Lyrics Editor, over the populated Tracks view.
            ui.set_editor_track_title("Bohemian Rhapsody".into());
            ui.set_editor_track_artist("Queen".into());
            ui.set_editor_mode(1);
            ui.set_editor_synced_lines(ModelRc::new(VecModel::from(showcase_editor_lines())));
            ui.set_editor_current_time(48.0);
            ui.set_editor_total_duration(354.0);
            ui.set_editor_is_playing(false);
            ui.set_editor_is_dirty(false);
            ui.set_editor_active_line_index(4);
            ui.set_editor_status_message("Saved".into());
            ui.set_editor_status_is_error(false);
            ui.set_editor_open(true);
            save_asset_png("screenshot-editor.png");
            ui.set_editor_open(false);

            // 6b. Tag Editor (Mp3tag-style fields + cover).
            ui.set_tag_editor_file_name("07 All Melody.mp3".into());
            ui.set_tag_editor_file_path(
                "C:\\Music\\Nils Frahm\\All Melody\\07 All Melody.mp3".into(),
            );
            ui.set_tag_editor_file_info("MP3 · 17.5 MB · 9:31".into());
            ui.set_tag_editor_title("All Melody".into());
            ui.set_tag_editor_artist("Nils Frahm".into());
            ui.set_tag_editor_album("All Melody".into());
            ui.set_tag_editor_album_artist("Nils Frahm".into());
            ui.set_tag_editor_composer("Nils Frahm".into());
            ui.set_tag_editor_genre("Modern Classical".into());
            ui.set_tag_editor_year("2018".into());
            ui.set_tag_editor_track("7/12".into());
            ui.set_tag_editor_disc("1/1".into());
            ui.set_tag_editor_comment("Visit http://nilsfrahm.bandcamp.com".into());
            ui.set_tag_editor_compilation(false);
            ui.set_tag_editor_musicbrainz_track_id("a4ec6700-5ddb-4d4f-98b0-f82a480c50e0".into());
            ui.set_tag_editor_musicbrainz_release_id("9c2b8f10-4d3e-4a1b-8f2a-1c2d3e4f5a6b".into());
            ui.set_tag_editor_musicbrainz_artist_id("".into());
            ui.set_tag_editor_musicbrainz_album_artist_id("".into());
            ui.set_tag_editor_acoustid_id("".into());
            ui.set_tag_editor_embedded_lyrics_info("Embedded synced lyrics · 4.1 KB".into());
            ui.set_tag_editor_embedded_lyrics_preview("[00:01.00]Solenni in this …".into());
            ui.set_tag_editor_batch_mode(false);
            ui.set_tag_editor_cover(sample_cover());
            ui.set_tag_editor_has_cover(true);
            ui.set_tag_editor_cover_info("700x700, 77 KB, image/jpeg, Front Cover".into());
            ui.set_tag_editor_is_dirty(true);
            ui.set_tag_editor_status_message("Saved successfully! ✓".into());
            ui.set_tag_editor_status_is_error(false);
            ui.set_tag_editor_open(true);
            save_asset_png("screenshot-tags.png");
            ui.set_tag_editor_open(false);

            // 7. Live batch download at 84/118 (71%).
            ui.set_batch_download_stage(1);
            ui.set_batch_mode_title("Download Missing Lyrics (118 Tracks)".into());
            ui.set_batch_phase_text("Downloading track 84 of 118...".into());
            ui.set_batch_current_track("The Less I Know the Better — Tame Impala".into());
            ui.set_batch_live_status("Searching enabled providers".into());
            ui.set_batch_live_provider("LRCLib".into());
            ui.set_batch_progress(0.71);
            ui.set_batch_progress_text("84 / 118 (71%)".into());
            ui.set_batch_elapsed_text("Elapsed: 02:14".into());
            ui.set_batch_eta_text("Remaining: 00:41".into());
            ui.set_batch_stats(BatchStats {
                total: 118,
                processed: 84,
                remaining: 34,
                synced: 62,
                plain: 8,
                not_found: 10,
                errors: 4,
            });
            ui.set_batch_logs(ModelRc::new(VecModel::from(showcase_batch_logs())));
            ui.set_batch_is_running(true);
            ui.set_batch_download_open(true);
            save_asset_png("screenshot-batch.png");
            ui.set_batch_download_open(false);
            ui.set_batch_is_running(false);
            ui.set_batch_pill_dismissed(true);

            // 8. Albums grid.
            ui.set_active_tab(1);
            ui.set_album_detail_mode(false);
            save_asset_png("screenshot-albums.png");

            // 9. Settings, dark, no floating batch pill.
            ui.set_active_tab(4);
            ui.set_is_dark(true);
            ui.set_settings_embed_lyrics_in_tags(true);
            ui.set_settings_music_dirs(ModelRc::new(VecModel::from(vec![
                SharedString::from("C:\\Users\\Alex\\Music"),
                SharedString::from("D:\\Audio\\Lossless"),
            ])));
            ui.set_settings_enable_lrclib(true);
            ui.set_settings_enable_musixmatch(true);
            ui.set_settings_enable_netease(true);
            ui.set_settings_enable_megalobiz(true);
            ui.set_settings_enable_genius(true);
            ui.set_settings_musixmatch_key("9f3a1c77b204e5d8".into());
            ui.set_settings_genius_token("genius-showcase-token".into());
            ui.set_settings_status(SharedString::new());
            ui.set_batch_download_open(false);
            ui.set_batch_is_running(false);
            ui.set_batch_is_finished(false);
            ui.set_batch_pill_dismissed(true);
            save_asset_png("screenshot-settings.png");

            // 10. Light mode showcase, then restore the default dark theme.
            ui.set_is_dark(false);
            ui.set_active_tab(0);
            ui.set_lyrics_visible(true);
            ui.set_active_line_index(7);
            save_asset_png("screenshot-light.png");
            ui.set_is_dark(true);
            ui.set_lyrics_visible(false);
        });
    }
}
