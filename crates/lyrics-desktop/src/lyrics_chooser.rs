//! Multi-provider lyrics chooser.
//!
//! "Replace lyrics" silently picks whichever candidate scores highest. That is
//! fine when the tags are clean, but when the tags are wrong — the exact case a
//! user opens this dialog for — the engine's pick is a guess. This module asks
//! every enabled provider, shows the user what each one actually returned
//! (synced and plain), and only writes the one they choose.

use crate::art_loader::ArtLoader;
use crate::library_model::{load_library_into_ui, open_database, AppState};
use crate::playback::RodioAudioEngine;
use crate::{LyricLine, MainWindow, ProviderCandidate, ProviderSearchState};
use lyrics_core::{
    collect_all_candidates_with_preference, find_active_line_index, load_settings,
    matching::{artist_matches, clean_title, normalize_title, version_mismatch},
    parse_lines, AudioEngine, DownloadEvent, LibraryDb, LrcLine, ProviderName, ScoredCandidate,
    Track,
};
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// How many lines of a lyric body the preview shows. Enough to recognise the
/// song, short enough that the list stays responsive on a long LRC.
const PREVIEW_LINES: usize = 400;

/// Every search gets a generation. A provider thread from a previous song may
/// finish after the user has opened another track; its results must never
/// overwrite the new dialog.
static SEARCH_GENERATION: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
pub(crate) struct ChooserSession {
    target: Option<Track>,
}

/// The label a provider gets in the chooser. `ProviderName::label()` already
/// covers the display names; this only maps the kind.
fn kind_label(scored: &ScoredCandidate) -> &'static str {
    if scored.has_word_timings {
        "word-synced"
    } else if scored.candidate.synced.is_some() {
        "synced"
    } else {
        "plain"
    }
}

fn format_duration(seconds: Option<f64>) -> String {
    match seconds {
        Some(s) if s > 0.0 => format!("{}:{:02}", (s as u64) / 60, (s as u64) % 60),
        _ => String::new(),
    }
}

fn bounded_body(text: Option<&str>) -> String {
    text.unwrap_or_default()
        .lines()
        .take(PREVIEW_LINES)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Turns one ranked candidate into the row the chooser renders.
fn to_ui_candidate(track: &Track, scored: &ScoredCandidate) -> ProviderCandidate {
    let candidate = &scored.candidate;
    let synced_body = bounded_body(candidate.synced.as_deref());
    let plain_body = match candidate.plain.as_deref() {
        Some(plain) => bounded_body(Some(plain)),
        None if !synced_body.is_empty() => parse_lines(&synced_body)
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        None => String::new(),
    };
    // What "Use These Lyrics" writes: the synced body when the provider has
    // one, otherwise its plain text.
    let body = if synced_body.is_empty() {
        plain_body.clone()
    } else {
        synced_body.clone()
    };

    let artist_ok = artist_matches(&track.artist, &candidate.artist);
    let version_diff = version_mismatch(&track.title, &candidate.title);
    let exact = normalize_title(&clean_title(&track.title))
        == normalize_title(&clean_title(&candidate.title))
        && normalize_title(&clean_title(&track.artist))
            == normalize_title(&clean_title(&candidate.artist));

    // Show the metadata match, not the internal 0-110 ranking score. The old
    // `rank_score * 100` saturated at 100 for almost every synced answer, which
    // made a remix or a different artist look like a perfect match.
    let mut pct = (scored.match_score * 100.0).round();
    if !artist_ok {
        pct = pct.min(55.0);
    }
    if version_diff {
        pct = pct.min(85.0);
    }
    if !exact {
        pct = pct.min(99.0);
    }
    let pct = pct.clamp(0.0, 100.0) as i32;

    let reason = if !artist_ok {
        "Different artist — verify before using".to_string()
    } else if version_diff {
        "Different version — verify duration".to_string()
    } else if scored.duration_fit < 0.9 {
        "Duration differs — verify".to_string()
    } else {
        "Title, artist and duration match".to_string()
    };

    ProviderCandidate {
        provider: candidate.provider.label().into(),
        kind: kind_label(scored).into(),
        score: pct,
        reason: reason.into(),
        title: candidate.title.clone().into(),
        artist: candidate.artist.clone().into(),
        duration: format_duration(candidate.duration_seconds).into(),
        body: body.into(),
        synced_body: synced_body.into(),
        plain_body: plain_body.into(),
        artist_mismatch: !artist_ok,
        has_timestamps: candidate.synced.is_some(),
    }
}

/// Sorts the best actual match first: an artist match and the same version beat
/// a higher internal rank, then synced audio wins ties.
fn order_candidates(
    track: &Track,
    mut scored: Vec<ScoredCandidate>,
    prefer_word_sync: bool,
) -> Vec<ScoredCandidate> {
    // Effective match: word timings add a small bonus (only with the user
    // preference on) so they win near-ties without beating a clearly better
    // artist/version match.
    let effective = |c: &ScoredCandidate| {
        c.match_score
            + if prefer_word_sync && c.has_word_timings {
                0.04
            } else {
                0.0
            }
    };
    scored.sort_by(|a, b| {
        let a_artist = artist_matches(&track.artist, &a.candidate.artist);
        let b_artist = artist_matches(&track.artist, &b.candidate.artist);
        let a_version = version_mismatch(&track.title, &a.candidate.title);
        let b_version = version_mismatch(&track.title, &b.candidate.title);
        b_artist
            .cmp(&a_artist)
            .then(a_version.cmp(&b_version))
            .then(
                effective(b)
                    .partial_cmp(&effective(a))
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
            .then(b.candidate.is_synced().cmp(&a.candidate.is_synced()))
            .then(
                b.rank_score
                    .partial_cmp(&a.rank_score)
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
    });
    scored
}

fn queued_provider_states(providers: &[ProviderName]) -> Vec<ProviderSearchState> {
    providers
        .iter()
        .map(|provider| ProviderSearchState {
            provider: provider.label().into(),
            state: "queued".into(),
            detail: "Waiting".into(),
        })
        .collect()
}

fn bounded_detail(message: &str) -> String {
    const MAX_CHARS: usize = 120;
    let mut chars = message.chars();
    let detail: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        format!("{detail}…")
    } else {
        detail
    }
}

/// A compact "daily limit reached — resets in …" line for a provider row.
///
/// The raw `ProviderError::DailyLimitReached` display is
/// `"<provider> daily limit reached (resets in Ns)"`; rewrite that to the same
/// human countdown the quota strip uses, and leave any other wording intact.
fn daily_limit_detail(message: &str) -> String {
    if let Some(seconds) = message
        .split("resets in ")
        .nth(1)
        .and_then(|tail| tail.trim_end_matches(')').trim().strip_suffix('s'))
        .and_then(|digits| digits.trim().parse::<u64>().ok())
    {
        format!(
            "Daily limit reached — resets in {}",
            crate::downloads::format_duration_hms(seconds)
        )
    } else {
        "Daily limit reached".to_string()
    }
}

fn apply_provider_event(states: &mut [ProviderSearchState], event: &DownloadEvent) {
    let (provider, state, detail) = match event {
        DownloadEvent::Searching { provider } => (*provider, "searching", "Searching".to_string()),
        DownloadEvent::Retrying {
            provider,
            delay_seconds,
            ..
        } => (
            *provider,
            "retrying",
            format!("Retrying in {delay_seconds}s"),
        ),
        DownloadEvent::ProviderFound { provider, synced } => (
            *provider,
            "found",
            if *synced {
                "Synced found".to_string()
            } else {
                "Plain found".to_string()
            },
        ),
        DownloadEvent::ProviderNotFound { provider } => {
            (*provider, "empty", "No match".to_string())
        }
        DownloadEvent::ProviderFailed { provider, message } => {
            let detail = if message.contains("Cloudflare") {
                "Blocked by Cloudflare".to_string()
            } else if message.contains("daily limit reached") {
                // Surface a spent daily quota as a countdown, not a bare error.
                daily_limit_detail(message)
            } else if message.contains("rate limit") {
                "Rate limited".to_string()
            } else if message.contains("API key") || message.contains("API token required") {
                "Requires API token in Settings".to_string()
            } else {
                bounded_detail(message)
            };
            (*provider, "error", detail)
        }
        _ => return,
    };

    if let Some(row) = states
        .iter_mut()
        .find(|row| row.provider.as_str() == provider.label())
    {
        row.state = state.into();
        row.detail = detail.into();
    }
}

fn search_all_providers(
    track: &Track,
    platform_filter: Option<&str>,
    mut providers_ready: impl FnMut(&[ProviderName]),
    mut emit: impl FnMut(DownloadEvent),
) -> (Vec<ProviderCandidate>, String) {
    let Ok(db) = open_database() else {
        return (
            Vec::new(),
            "Could not open the library database".to_string(),
        );
    };
    let settings = match load_settings() {
        Ok(settings) => settings,
        Err(error) => {
            return (
                Vec::new(),
                format!("Could not load provider settings: {error}"),
            )
        }
    };

    // The chooser is explicitly a "show me everything" view, so it must not be
    // answered from the lyrics cache: a cached row is the lyrics already on disk,
    // which the user is here precisely to replace.
    //
    // A concrete platform filter must still work even when that provider is off
    // in Settings: the user is deliberately asking for it, so build it directly
    // instead of filtering the enabled set down to nothing.
    let providers = match build_providers_for_filter(&db, track, &settings, platform_filter) {
        Ok(providers) if !providers.is_empty() => providers,
        Ok(_) => {
            return (
                Vec::new(),
                "Every provider is disabled in Settings.".to_string(),
            )
        }
        Err(error) => return (Vec::new(), error),
    };

    let provider_names: Vec<ProviderName> =
        providers.iter().map(|provider| provider.name()).collect();
    providers_ready(&provider_names);

    let cancelled = Arc::new(AtomicBool::new(false));
    let watchdog = Arc::clone(&cancelled);
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(15));
        watchdog.store(true, Ordering::Relaxed);
    });
    let scored = collect_all_candidates_with_preference(
        track,
        &providers,
        cancelled.as_ref(),
        settings.prefer_word_sync,
        |event| {
            emit(event);
        },
    );
    if scored.is_empty() {
        return (
            Vec::new(),
            if cancelled.load(Ordering::Relaxed) {
                "Provider search timed out before any lyrics arrived. Try again, or disable a provider in Settings."
                    .to_string()
            } else {
                "No provider had lyrics for this track. Check its tags, or try again later."
                    .to_string()
            },
        );
    }

    // Warm the shared lyrics cache with the best answer per provider so the
    // next batch pass over this track does not re-spend quota.
    let (cache_ttl, _) = crate::downloads::lyrics_cache_ttls(&settings);
    crate::downloads::cache_scored_candidates(&db, track, &scored, cache_ttl);

    let rows: Vec<ProviderCandidate> = order_candidates(track, scored, settings.prefer_word_sync)
        .iter()
        .map(|scored| to_ui_candidate(track, scored))
        .collect();
    (rows, String::new())
}

/// Provider chain with the lyrics cache disabled. See the caller's comment.
fn providers_for_settings_without_cache(
    db: &LibraryDb,
    track: &Track,
    settings: &lyrics_core::AppSettings,
) -> Result<Vec<Box<dyn lyrics_core::LyricsProvider>>, String> {
    crate::downloads::providers_for_settings_with_cache(db, track, settings, false)
}

/// Builds the provider chain for a chooser search, honoring a concrete platform
/// filter.
///
/// `"all"` (or no filter) keeps the enabled-provider fan-out with the cache
/// disabled. A concrete key (`"lrclib"`, `"netease"`, `"megalobiz"`, `"genius"`,
/// `"musixmatch"`) builds *only* that provider, even if it is disabled in
/// Settings — the user explicitly asked for it — except Musixmatch, which still
/// needs an API key and errors cleanly without one.
fn build_providers_for_filter(
    db: &LibraryDb,
    track: &Track,
    settings: &lyrics_core::AppSettings,
    platform_filter: Option<&str>,
) -> Result<Vec<Box<dyn lyrics_core::LyricsProvider>>, String> {
    let Some(provider) = platform_filter.and_then(crate::downloads::parse_target_provider) else {
        return providers_for_settings_without_cache(db, track, settings);
    };
    crate::downloads::single_provider_for_settings(provider, settings)
}

/// Loads the lyrics file currently on disk, for side-by-side comparison.
fn read_current_lyrics(track: &Track) -> String {
    std::fs::read_to_string(&track.lrc_path)
        .map(|text| {
            text.lines()
                .take(PREVIEW_LINES)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Audition preview
//
// The chooser can play the track while it shows a candidate's timings, so the
// user judges the lyrics against the actual audio instead of a match score.
// Audition uses its own output stream: the main player is only paused while the
// dialog owns the speakers, and is resumed as soon as it closes.
// ---------------------------------------------------------------------------

#[derive(Default)]
pub(crate) struct PreviewState {
    engine: Option<RodioAudioEngine>,
    lines: Vec<LrcLine>,
    duration: f64,
    /// Where playback should start when the user auditions. Seeded from the
    /// main player when it is already on this track.
    start_position: f64,
    /// The track's saved lyrics offset, so the audition highlights the same
    /// line the side panel shows instead of lagging by that amount.
    offset_ms: i64,
    /// The main player was playing when the audition took the speakers over.
    main_was_playing: bool,
    /// What the preview UI currently reflects, so a model rebuild only happens
    /// when the selection or view mode actually changes.
    last_index: i32,
    last_mode: i32,
    last_count: usize,
}

fn publish_preview_lines(window: &MainWindow, lines: &[LrcLine], offset_ms: i64) {
    let offset = offset_ms as f64 / 1000.0;
    let rows: Vec<LyricLine> = lines
        .iter()
        .map(|line| LyricLine {
            timestamp: (line.timestamp_seconds - offset).max(0.0) as f32,
            text: line.text.clone().into(),
            translation: "".into(),
        })
        .collect();
    window.set_chooser_preview_lines(ModelRc::new(VecModel::from(rows)));
}

fn resume_main(audio: &Arc<Mutex<RodioAudioEngine>>) {
    let Ok(engine) = audio.lock() else { return };
    if let Some(sink) = engine.sink.as_ref() {
        if sink.is_paused() {
            sink.play();
        }
    }
}

fn start_preview(
    window: &MainWindow,
    state: &mut PreviewState,
    track: &Track,
    audio: &Arc<Mutex<RodioAudioEngine>>,
) -> Result<(), String> {
    let mut main_was_playing = false;
    let mut seek_to = state.start_position;
    if let Ok(mut main) = audio.lock() {
        let same_track = main.current_path.as_deref() == Some(track.audio_path.as_str());
        if same_track {
            if let Some(position) = main.position_seconds() {
                seek_to = position;
            }
        }
        if main.current_path.is_some() && main.is_playing() {
            main_was_playing = matches!(main.toggle_pause(), Ok(true));
        }
    }

    let mut engine = RodioAudioEngine::new();
    if let Ok(main) = audio.lock() {
        engine.set_volume(main.volume);
    }
    match engine.play(&track.audio_path) {
        Ok(()) => {
            if seek_to > 0.5 {
                let _ = engine.seek(seek_to);
            }
            state.start_position = seek_to;
            state.duration = engine
                .duration_seconds()
                .or(track.duration_seconds)
                .unwrap_or(state.duration);
            state.main_was_playing = main_was_playing;
            state.engine = Some(engine);
            window.set_chooser_preview_position(seek_to as f32);
            window.set_chooser_preview_duration(state.duration as f32);
            window.set_chooser_preview_playing(true);
            Ok(())
        }
        Err(error) => {
            if main_was_playing {
                resume_main(audio);
            }
            Err(error)
        }
    }
}

/// Stops audition playback and gives the main player its speakers back.
fn reset_preview(
    window: &MainWindow,
    preview: &Arc<Mutex<PreviewState>>,
    audio: &Arc<Mutex<RodioAudioEngine>>,
    duration: f64,
) {
    let resume = {
        let Ok(mut state) = preview.lock() else {
            return;
        };
        if let Some(engine) = state.engine.as_mut() {
            engine.stop();
        }
        state.engine = None;
        state.lines.clear();
        state.duration = duration;
        state.start_position = 0.0;
        state.last_index = -1;
        state.last_mode = -1;
        state.last_count = 0;
        let resume = state.main_was_playing;
        state.main_was_playing = false;
        resume
    };
    if resume {
        resume_main(audio);
    }
    window.set_chooser_preview_lines(ModelRc::new(VecModel::from(Vec::<LyricLine>::new())));
    window.set_chooser_preview_position(0.0);
    window.set_chooser_preview_duration(duration as f32);
    window.set_chooser_preview_playing(false);
    window.set_chooser_preview_active_line(-1);
}

fn toggle_preview(
    window: &MainWindow,
    session: &Arc<Mutex<ChooserSession>>,
    preview: &Arc<Mutex<PreviewState>>,
    audio: &Arc<Mutex<RodioAudioEngine>>,
) {
    let target = session.lock().ok().and_then(|s| s.target.clone());
    let Some(track) = target else {
        window.set_chooser_search_status("No track is loaded for an audio preview.".into());
        return;
    };
    let Ok(mut state) = preview.lock() else {
        return;
    };

    // When the dialog is showing the track that is already in the main player,
    // the transport must drive that player. Starting a second audition stream
    // used to pause the main player silently, leaving the dialog showing a
    // paused, stale position even though the song was still audible.
    if state.engine.is_none() {
        let mut controls_main = false;
        if let Ok(mut main) = audio.lock() {
            if main.current_path.as_deref() == Some(track.audio_path.as_str()) {
                controls_main = true;
                match main.toggle_pause() {
                    Ok(paused) => {
                        window.set_chooser_preview_playing(!paused);
                        if let Some(position) = main.position_seconds() {
                            window.set_chooser_preview_position(position as f32);
                        }
                    }
                    Err(error) => window.set_chooser_search_status(
                        format!("Could not pause preview: {error}").into(),
                    ),
                }
            }
        }
        if controls_main {
            return;
        }
    }

    match state.engine.as_ref() {
        None => {
            if let Err(error) = start_preview(window, &mut state, &track, audio) {
                window.set_chooser_search_status(format!("Could not play preview: {error}").into());
            }
        }
        Some(engine) => {
            let exhausted = engine
                .sink
                .as_ref()
                .map(|sink| sink.empty())
                .unwrap_or(true);
            if exhausted {
                let engine = state.engine.as_mut().expect("engine was checked");
                match engine.play(&track.audio_path) {
                    Ok(()) => window.set_chooser_preview_playing(true),
                    Err(error) => window.set_chooser_search_status(
                        format!("Could not play preview: {error}").into(),
                    ),
                }
            } else {
                let engine = state.engine.as_mut().expect("engine was checked");
                match engine.toggle_pause() {
                    Ok(paused) => window.set_chooser_preview_playing(!paused),
                    Err(error) => window.set_chooser_search_status(
                        format!("Could not pause preview: {error}").into(),
                    ),
                }
            }
        }
    }
}

fn seek_preview(
    window: &MainWindow,
    session: &Arc<Mutex<ChooserSession>>,
    preview: &Arc<Mutex<PreviewState>>,
    audio: &Arc<Mutex<RodioAudioEngine>>,
    seconds: f32,
) {
    let target = session.lock().ok().and_then(|s| s.target.clone());
    let Some(track) = target else { return };
    let seconds = seconds.max(0.0);
    let Ok(mut state) = preview.lock() else {
        return;
    };

    if state.engine.is_none() {
        let mut controls_main = false;
        if let Ok(mut main) = audio.lock() {
            if main.current_path.as_deref() == Some(track.audio_path.as_str()) {
                controls_main = true;
                let _ = main.seek(seconds as f64);
                state.start_position = seconds as f64;
                window.set_chooser_preview_position(seconds);
            }
        }
        if controls_main {
            return;
        }
        if let Err(error) = start_preview(window, &mut state, &track, audio) {
            window.set_chooser_search_status(format!("Could not play preview: {error}").into());
            return;
        }
    }
    if let Some(engine) = state.engine.as_mut() {
        let _ = engine.seek(seconds as f64);
    }
    window.set_chooser_preview_position(seconds);
}

/// Reparses the selected candidate whenever the selection or view mode changes,
/// and mirrors audition progress into the UI. Runs on the UI thread.
fn start_preview_timer(
    window: &MainWindow,
    preview: &Arc<Mutex<PreviewState>>,
    session: &Arc<Mutex<ChooserSession>>,
    audio: &Arc<Mutex<RodioAudioEngine>>,
) -> Timer {
    let weak = window.as_weak();
    let state = Arc::clone(preview);
    let session = Arc::clone(session);
    let audio = Arc::clone(audio);
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(33), move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if !window.get_chooser_open() {
            return;
        }
        let Ok(mut state) = state.lock() else { return };

        let count = window.get_chooser_candidates().row_count();
        let index = window.get_chooser_selected_index();
        let mode = window.get_chooser_body_mode();
        if index != state.last_index || mode != state.last_mode || count != state.last_count {
            state.last_index = index;
            state.last_mode = mode;
            state.last_count = count;
            let body = if index >= 0 && (index as usize) < count {
                window
                    .get_chooser_candidates()
                    .row_data(index as usize)
                    .map(|row| {
                        if mode == 0 {
                            row.synced_body.to_string()
                        } else {
                            row.plain_body.to_string()
                        }
                    })
                    .unwrap_or_default()
            } else {
                String::new()
            };
            // The provider already told us this answer is timestamped; parse it
            // directly instead of applying the three-line "is synced" heuristic,
            // which would hide short but valid answers.
            state.lines = if mode == 0 && !body.trim().is_empty() {
                parse_lines(&body)
            } else {
                Vec::new()
            };
            publish_preview_lines(&window, &state.lines, state.offset_ms);
        }

        let (position, duration, playing) = match state.engine.as_ref() {
            Some(engine) => (
                engine.position_seconds().unwrap_or(0.0),
                engine.duration_seconds().unwrap_or(state.duration),
                engine.is_playing(),
            ),
            None => {
                // No audition engine: if the dialog is showing the track that
                // the main player owns, mirror that player live instead of
                // freezing at the position the dialog happened to open on.
                let live = session.lock().ok().and_then(|chooser| {
                    let target_path = chooser
                        .target
                        .as_ref()
                        .map(|track| track.audio_path.clone())?;
                    audio.lock().ok().and_then(|main| {
                        (main.current_path.as_deref() == Some(target_path.as_str())).then(|| {
                            (
                                main.position_seconds().unwrap_or(state.start_position),
                                main.duration_seconds().unwrap_or(state.duration),
                                main.is_playing(),
                            )
                        })
                    })
                });
                live.unwrap_or((state.start_position, state.duration, false))
            }
        };
        if (window.get_chooser_preview_position() as f64 - position).abs() > 0.02 {
            window.set_chooser_preview_position(position as f32);
        }
        if (window.get_chooser_preview_duration() as f64 - duration).abs() > 0.01 {
            window.set_chooser_preview_duration(duration as f32);
        }
        if window.get_chooser_preview_playing() != playing {
            window.set_chooser_preview_playing(playing);
        }
        let effective_position = (position + state.offset_ms as f64 / 1000.0).max(0.0);
        let active = find_active_line_index(&state.lines, effective_position);
        if window.get_chooser_preview_active_line() != active {
            window.set_chooser_preview_active_line(active);
        }
    });
    timer
}

/// Opens the chooser for the track the user is looking at: the playing track if
/// there is one, otherwise the selected row.
pub(crate) fn open_chooser_for_track(
    window: &MainWindow,
    track: Track,
    session: &Arc<Mutex<ChooserSession>>,
    preview: &Arc<Mutex<PreviewState>>,
    audio: &Arc<Mutex<RodioAudioEngine>>,
) {
    SEARCH_GENERATION.fetch_add(1, Ordering::SeqCst);
    let Ok(mut chooser_session) = session.lock() else {
        return;
    };
    chooser_session.target = Some(track.clone());
    drop(chooser_session);

    reset_preview(
        window,
        preview,
        audio,
        track.duration_seconds.unwrap_or(0.0),
    );
    // If the main player is already on this track, mirror where the listener is
    // and whether it is playing. The transport drives the main player in that
    // case, so the dialog must not open looking paused with a stale position.
    let main_state = audio.lock().ok().and_then(|main| {
        (main.current_path.as_deref() == Some(track.audio_path.as_str())).then(|| {
            (
                main.position_seconds().unwrap_or(0.0),
                main.duration_seconds()
                    .or(track.duration_seconds)
                    .unwrap_or(0.0),
                main.is_playing(),
            )
        })
    });
    let (start_position, start_duration, start_playing) =
        main_state.unwrap_or((0.0, track.duration_seconds.unwrap_or(0.0), false));
    if let Ok(mut state) = preview.lock() {
        state.start_position = start_position;
        state.duration = start_duration;
        state.offset_ms = track.lyrics_offset_ms;
    }
    window.set_chooser_preview_position(start_position as f32);
    window.set_chooser_preview_duration(start_duration as f32);
    window.set_chooser_preview_playing(start_playing);

    // Show the song's own artwork in the dialog header. Track rows carry the
    // loaded cover; the current player is the fallback for side-panel opens.
    let (cover, has_cover) = window
        .get_tracks()
        .iter()
        .find(|row| row.path.as_str() == track.audio_path.as_str())
        .map(|row| (row.cover.clone(), row.has_cover))
        .or_else(|| {
            (window.get_has_cover() && window.get_track_title().as_str() == track.title.as_str())
                .then(|| (window.get_track_cover(), true))
        })
        .unwrap_or((slint::Image::default(), false));
    window.set_chooser_track_cover(cover);
    window.set_chooser_track_has_cover(has_cover);

    window.set_chooser_body_mode(0);
    window.set_chooser_track_title(track.title.clone().into());
    window.set_chooser_track_artist(track.artist.clone().into());
    window.set_chooser_track_album(track.album.clone().into());
    window.set_chooser_search_title(track.title.clone().into());
    window.set_chooser_search_artist(track.artist.clone().into());
    window.set_chooser_search_album(track.album.clone().into());
    // Respect the per-track Search source chosen in the Tracks view: opening the
    // chooser from a row must search that platform immediately, not silently fall
    // back to the all-providers fan-out.
    let selected_platform = window.get_track_search_platform().to_string();
    window.set_chooser_selected_platform(selected_platform.clone().into());
    window.set_chooser_current_lyrics(read_current_lyrics(&track).into());
    window.set_chooser_candidates(ModelRc::new(
        VecModel::from(Vec::<ProviderCandidate>::new()),
    ));
    window.set_chooser_provider_states(ModelRc::new(VecModel::from(
        Vec::<ProviderSearchState>::new(),
    )));
    window.set_chooser_selected_index(0);
    window.set_chooser_search_status(SharedString::new());
    window.set_chooser_is_applying(false);
    window.set_chooser_is_searching(true);
    window.set_chooser_open(true);

    let filter = (selected_platform != "all").then_some(selected_platform);
    start_search(window, track, filter);
}

fn open_chooser(
    window: &MainWindow,
    state: &Arc<Mutex<AppState>>,
    audio: &Arc<Mutex<RodioAudioEngine>>,
    session: &Arc<Mutex<ChooserSession>>,
    preview: &Arc<Mutex<PreviewState>>,
) {
    let current_path = audio.lock().ok().and_then(|e| e.current_path.clone());
    let Ok(s) = state.lock() else { return };
    let track = current_path
        .as_ref()
        .and_then(|path| s.all_tracks.iter().find(|t| &t.audio_path == path).cloned())
        .or_else(|| {
            s.current_filtered_row
                .and_then(|row| s.filtered_tracks.get(row))
                .and_then(|&idx| s.all_tracks.get(idx))
                .cloned()
        });
    drop(s);

    let Some(track) = track else {
        window.set_lyrics_action_is_busy(false);
        window.set_lyrics_action_is_error(false);
        window.set_lyrics_action_status("No track selected.".into());
        return;
    };
    open_chooser_for_track(window, track, session, preview, audio);
}

fn start_search(window: &MainWindow, track: Track, platform_filter: Option<String>) {
    let generation = SEARCH_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    let weak = window.as_weak();
    thread::spawn(move || {
        let states = Arc::new(Mutex::new(Vec::<ProviderSearchState>::new()));
        let states_for_ready = Arc::clone(&states);
        let states_for_events = Arc::clone(&states);
        let ready_weak = weak.clone();
        let event_weak = weak.clone();
        let ready_generation = generation;
        let event_generation = generation;
        let (rows, status) = search_all_providers(
            &track,
            platform_filter.as_deref(),
            move |providers| {
                let next = queued_provider_states(providers);
                if let Ok(mut current) = states_for_ready.lock() {
                    *current = next.clone();
                }
                let ready_weak = ready_weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if SEARCH_GENERATION.load(Ordering::SeqCst) != ready_generation {
                        return;
                    }
                    if let Some(w) = ready_weak.upgrade() {
                        w.set_chooser_provider_states(ModelRc::new(VecModel::from(next)));
                    }
                });
            },
            move |event| {
                let next = if let Ok(mut current) = states_for_events.lock() {
                    apply_provider_event(&mut current, &event);
                    current.clone()
                } else {
                    Vec::new()
                };
                let event_weak = event_weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if SEARCH_GENERATION.load(Ordering::SeqCst) != event_generation {
                        return;
                    }
                    if let Some(w) = event_weak.upgrade() {
                        w.set_chooser_provider_states(ModelRc::new(VecModel::from(next)));
                    }
                });
            },
        );
        let done_generation = generation;
        let _ = slint::invoke_from_event_loop(move || {
            if SEARCH_GENERATION.load(Ordering::SeqCst) != done_generation {
                return;
            }
            if let Some(w) = weak.upgrade() {
                w.set_chooser_candidates(ModelRc::new(VecModel::from(rows)));
                w.set_chooser_selected_index(0);
                w.set_chooser_search_status(status.into());
                w.set_chooser_is_searching(false);
                // A search consumes provider quota; push the fresh limit/remaining
                // so the platform strip reflects what just happened.
                crate::settings_wiring::refresh_provider_quotas(&w);
            }
        });
    });
}

/// Writes the lyrics the user picked. Everything goes through the same atomic
/// write + backup path the rest of the app uses, so a failed save cannot leave a
/// half-written .lrc behind.
fn apply_selected(
    window: &MainWindow,
    session: &Arc<Mutex<ChooserSession>>,
    state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
    preview: &Arc<Mutex<PreviewState>>,
    audio: &Arc<Mutex<RodioAudioEngine>>,
) {
    let index = window.get_chooser_selected_index() as usize;
    let Some(row) = window.get_chooser_candidates().row_data(index) else {
        window.set_chooser_search_status("Choose a lyrics result before saving.".into());
        window.set_chooser_is_applying(false);
        return;
    };

    let target = {
        let Ok(session) = session.lock() else {
            window.set_chooser_search_status(
                "Could not save lyrics: chooser state is unavailable.".into(),
            );
            window.set_chooser_is_applying(false);
            return;
        };
        session.target.clone()
    };
    let Some(track) = target else {
        window.set_chooser_search_status(
            "Could not save lyrics: the target track is no longer available.".into(),
        );
        window.set_chooser_is_applying(false);
        return;
    };

    let body = row.body.to_string();
    let provider = row.provider.to_string();
    let synced = row.has_timestamps;
    let is_synced = synced && lyrics_core::is_synced(&body);

    // The dialog is done auditioning; hand the speakers back before the save
    // thread takes over.
    reset_preview(window, preview, audio, 0.0);

    let weak = window.as_weak();
    let state = Arc::clone(state);
    let art_loader = Arc::clone(art_loader);
    let session = Arc::clone(session);
    window.set_chooser_is_applying(true);
    window.set_chooser_search_status("Saving lyrics…".into());

    thread::spawn(move || {
        let new_status = if is_synced {
            lyrics_core::LyricsStatus::Synced
        } else {
            lyrics_core::LyricsStatus::Plain
        };
        let result = (|| -> Result<(), String> {
            let db = open_database().map_err(|error| format!("database unavailable: {error}"))?;
            let settings =
                load_settings().map_err(|error| format!("settings unavailable: {error}"))?;
            lyrics_core::write_atomic_with_backup(
                &track.lrc_path,
                &body,
                settings.backup_lyrics_before_overwrite,
            )
            .map_err(|error| error.to_string())?;
            // The .lrc write succeeded; mirror it into the audio tags when the
            // user asked for that. A tag failure must not fail the save.
            crate::lyrics_sync::embed_lyrics_if_enabled(&settings, &track.audio_path, &body);
            db.update_lyrics_status(&track.audio_path, new_status, Some(&provider))
                .map_err(|error| format!("library update failed: {error}"))?;
            Ok(())
        })();

        let _ = slint::invoke_from_event_loop(move || {
            SEARCH_GENERATION.fetch_add(1, Ordering::SeqCst);
            if let Some(w) = weak.upgrade() {
                w.set_chooser_is_applying(false);
                match result {
                    Ok(()) => {
                        w.set_chooser_open(false);
                        if let Ok(mut session) = session.lock() {
                            session.target = None;
                        }
                        // Reload so the status pill, health counts and the lyrics
                        // panel all reflect the lyrics that were just written.
                        if let Ok(contents) = std::fs::read_to_string(&track.lrc_path) {
                            let lines = lyrics_core::parse_lines(&contents);
                            if is_synced && !lines.is_empty() {
                                let ui_lines: Vec<LyricLine> = lines
                                    .iter()
                                    .map(|l| LyricLine {
                                        timestamp: l.timestamp_seconds as f32,
                                        text: l.text.clone().into(),
                                        translation: "".into(),
                                    })
                                    .collect();
                                w.set_lyrics_lines(ModelRc::new(VecModel::from(ui_lines)));
                                w.set_lyrics_plain_text(SharedString::new());
                                w.set_lyrics_status("synced".into());
                            } else if !contents.trim().is_empty() {
                                w.set_lyrics_lines(ModelRc::new(VecModel::from(
                                    Vec::<LyricLine>::new(),
                                )));
                                w.set_lyrics_plain_text(contents.into());
                                w.set_lyrics_status("plain".into());
                            }
                            w.set_lyrics_is_suspicious(false);
                            w.set_lyrics_suspicious_reason(SharedString::new());
                        }
                        load_library_into_ui(&w, &state, &art_loader);
                    }
                    Err(error) => {
                        w.set_chooser_search_status(
                            format!("Could not save lyrics: {error}").into(),
                        );
                    }
                }
            }
        });
    });
}

pub(crate) fn wire_lyrics_chooser(
    window: &MainWindow,
    state: &Arc<Mutex<AppState>>,
    audio: &Arc<Mutex<RodioAudioEngine>>,
    art_loader: &Arc<ArtLoader>,
) -> Timer {
    let chooser_session = Arc::new(Mutex::new(ChooserSession::default()));
    // Audition owns a second output stream; like the main engine it is only ever
    // touched from the UI thread, never sent to a worker.
    #[allow(clippy::arc_with_non_send_sync)]
    let preview = Arc::new(Mutex::new(PreviewState::default()));
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let engine = Arc::clone(audio);
        let session = Arc::clone(&chooser_session);
        let preview = Arc::clone(&preview);
        window.on_choose_lyrics_for_current(move || {
            let Some(w) = weak.upgrade() else { return };
            open_chooser(&w, &state, &engine, &session, &preview);
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let engine = Arc::clone(audio);
        let session = Arc::clone(&chooser_session);
        let preview = Arc::clone(&preview);
        window.on_choose_lyrics_for_track(move |row_idx| {
            let Some(w) = weak.upgrade() else { return };
            let Ok(s) = state.lock() else { return };
            let track = s
                .filtered_tracks
                .get(row_idx as usize)
                .and_then(|&idx| s.all_tracks.get(idx))
                .cloned();
            drop(s);
            if let Some(track) = track {
                open_chooser_for_track(&w, track, &session, &preview, &engine);
            } else {
                w.set_lyrics_action_is_busy(false);
                w.set_lyrics_action_is_error(false);
                w.set_lyrics_action_status("No track selected.".into());
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let engine = Arc::clone(audio);
        let session = Arc::clone(&chooser_session);
        let preview = Arc::clone(&preview);
        window.on_health_choose_lyrics_by_path(move |audio_path| {
            let Some(w) = weak.upgrade() else { return };
            let Ok(s) = state.lock() else { return };
            let p_str = audio_path.as_str();
            let track = s
                .all_tracks
                .iter()
                .find(|t| {
                    t.audio_path == p_str
                        || t.audio_path.eq_ignore_ascii_case(p_str)
                        || std::path::Path::new(&t.audio_path) == std::path::Path::new(p_str)
                })
                .cloned()
                .or_else(|| {
                    let target_stem = std::path::Path::new(p_str).file_stem()?.to_str()?;
                    s.all_tracks
                        .iter()
                        .find(|t| {
                            std::path::Path::new(&t.audio_path)
                                .file_stem()
                                .and_then(|st| st.to_str())
                                == Some(target_stem)
                        })
                        .cloned()
                });
            drop(s);
            if let Some(track) = track {
                open_chooser_for_track(&w, track, &session, &preview, &engine);
            } else {
                w.set_lyrics_action_is_busy(false);
                w.set_lyrics_action_is_error(false);
                w.set_lyrics_action_status(
                    "This song is no longer in the library. Run Refresh audit.".into(),
                );
            }
        });
    }
    {
        let weak = window.as_weak();
        let engine = Arc::clone(audio);
        let session = Arc::clone(&chooser_session);
        let preview = Arc::clone(&preview);
        window.on_chooser_close(move || {
            SEARCH_GENERATION.fetch_add(1, Ordering::SeqCst);
            if let Some(w) = weak.upgrade() {
                reset_preview(&w, &preview, &engine, 0.0);
                w.set_chooser_open(false);
                if let Ok(mut session) = session.lock() {
                    session.target = None;
                }
            }
        });
    }
    {
        let weak = window.as_weak();
        window.on_chooser_select(move |index| {
            if let Some(w) = weak.upgrade() {
                w.set_chooser_selected_index(index);
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(state);
        let art_loader = Arc::clone(art_loader);
        let engine = Arc::clone(audio);
        let session = Arc::clone(&chooser_session);
        let preview = Arc::clone(&preview);
        window.on_chooser_apply(move || {
            let Some(w) = weak.upgrade() else { return };
            apply_selected(&w, &session, &state, &art_loader, &preview, &engine);
        });
    }
    {
        let weak = window.as_weak();
        let engine = Arc::clone(audio);
        let session = Arc::clone(&chooser_session);
        let preview = Arc::clone(&preview);
        window.on_chooser_toggle_preview(move || {
            let Some(w) = weak.upgrade() else { return };
            toggle_preview(&w, &session, &preview, &engine);
        });
    }
    {
        let weak = window.as_weak();
        let engine = Arc::clone(audio);
        let session = Arc::clone(&chooser_session);
        let preview = Arc::clone(&preview);
        window.on_chooser_seek_preview(move |seconds| {
            let Some(w) = weak.upgrade() else { return };
            seek_preview(&w, &session, &preview, &engine, seconds);
        });
    }
    {
        let weak = window.as_weak();
        let session = Arc::clone(&chooser_session);
        window.on_chooser_re_search(move || {
            let Some(w) = weak.upgrade() else { return };
            let target = session
                .lock()
                .ok()
                .and_then(|session| session.target.clone());
            if let Some(track) = target {
                w.set_chooser_candidates(ModelRc::new(VecModel::from(
                    Vec::<ProviderCandidate>::new(),
                )));
                w.set_chooser_provider_states(ModelRc::new(VecModel::from(Vec::<
                    ProviderSearchState,
                >::new(
                ))));
                w.set_chooser_search_status(SharedString::new());
                w.set_chooser_is_searching(true);
                // "Search Again" repeats the current platform choice instead of
                // snapping back to the all-providers fan-out.
                let platform = w.get_chooser_selected_platform().to_string();
                let filter = (platform != "all").then_some(platform);
                start_search(&w, track, filter);
            } else {
                w.set_chooser_search_status(
                    "Could not search again: the target track is no longer available.".into(),
                );
                w.set_chooser_is_searching(false);
            }
        });
    }
    {
        let weak = window.as_weak();
        let session = Arc::clone(&chooser_session);
        window.on_chooser_custom_search(move |title, artist, album, platform| {
            let Some(w) = weak.upgrade() else { return };
            let mut target = session.lock().ok().and_then(|s| s.target.clone());
            if let Some(ref mut track) = target {
                if !title.trim().is_empty() {
                    track.title = title.to_string();
                }
                if !artist.trim().is_empty() {
                    track.artist = artist.to_string();
                }
                if !album.trim().is_empty() {
                    track.album = album.to_string();
                }
                if let Ok(mut s) = session.lock() {
                    s.target = Some(track.clone());
                }
                w.set_chooser_track_title(track.title.clone().into());
                w.set_chooser_track_artist(track.artist.clone().into());
                w.set_chooser_track_album(track.album.clone().into());
                w.set_chooser_candidates(ModelRc::new(VecModel::from(
                    Vec::<ProviderCandidate>::new(),
                )));
                w.set_chooser_provider_states(ModelRc::new(VecModel::from(Vec::<
                    ProviderSearchState,
                >::new(
                ))));
                w.set_chooser_search_status(SharedString::new());
                w.set_chooser_is_searching(true);
                let plat_str = platform.to_string();
                start_search(&w, track.clone(), Some(plat_str));
            }
        });
    }
    {
        let weak = window.as_weak();
        let engine = Arc::clone(audio);
        let session = Arc::clone(&chooser_session);
        let preview = Arc::clone(&preview);
        window.on_chooser_identify_track(move || {
            SEARCH_GENERATION.fetch_add(1, Ordering::SeqCst);
            if let Some(w) = weak.upgrade() {
                reset_preview(&w, &preview, &engine, 0.0);
                w.set_chooser_open(false);
                w.set_lyrics_visible(true);
                if let Ok(mut session) = session.lock() {
                    session.target = None;
                }
                w.invoke_identify_current_track();
            }
        });
    }

    start_preview_timer(window, &preview, &chooser_session, audio)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lyrics_core::{matching::Candidate, ProviderName};

    fn track() -> Track {
        Track {
            audio_path: "/tmp/Cold Hart - Anxiety.wav".to_string(),
            lrc_path: "/tmp/Cold Hart - Anxiety.lrc".to_string(),
            artist: "Cold Hart".to_string(),
            title: "Anxiety".to_string(),
            album: "anxious".to_string(),
            duration_seconds: Some(174.0),
            status: lyrics_core::LyricsStatus::Missing,
            mtime: None,
            last_checked: None,
            suspicious_reason: None,
            lyrics_offset_ms: 0,
            audit_approved: false,
        }
    }

    fn scored(
        provider: ProviderName,
        title: &str,
        artist: &str,
        synced: Option<&str>,
        plain: Option<&str>,
        rank: f64,
    ) -> ScoredCandidate {
        ScoredCandidate {
            candidate: Candidate {
                title: title.to_string(),
                artist: artist.to_string(),
                album: Some("anxious".to_string()),
                duration_seconds: Some(174.0),
                synced: synced.map(str::to_string),
                plain: plain.map(str::to_string),
                provider,
            },
            match_score: 0.95,
            is_synced: synced.is_some(),
            has_word_timings: synced.is_some_and(lyrics_core::has_word_timings),
            passes_audit: true,
            audit_issue: None,
            duration_fit: 1.0,
            line_density: 1.0,
            rank_score: rank,
            timing_agreement_count: 0,
            selection_reason: None,
        }
    }

    #[test]
    fn synced_candidates_are_listed_before_plain_ones() {
        let rows = vec![
            scored(
                ProviderName::Genius,
                "Anxiety",
                "Cold Hart",
                None,
                Some("plain"),
                0.99,
            ),
            scored(
                ProviderName::Lrclib,
                "Anxiety",
                "Cold Hart",
                Some("[00:01.00]line"),
                Some("plain"),
                0.72,
            ),
            scored(
                ProviderName::Netease,
                "Anxiety",
                "Cold Hart",
                None,
                Some("plain"),
                0.80,
            ),
        ];
        let ordered = order_candidates(&track(), rows, true);
        assert!(ordered[0].candidate.is_synced(), "synced must lead");
        assert_eq!(ordered[0].rank_score, 0.72);
    }

    #[test]
    fn a_different_artist_is_flagged_in_the_chooser_row() {
        let probe = track();
        let wrong = scored(
            ProviderName::Megalobiz,
            "Anxiety",
            "Frank Carter & The Rattlesnakes",
            Some("[00:01.00]wrong"),
            None,
            0.98,
        );
        let row = to_ui_candidate(&probe, &wrong);
        assert!(
            row.artist_mismatch,
            "a different act must be marked so the user can see why it is risky"
        );
        assert_eq!(row.kind.as_str(), "synced");
        assert!(row.score >= 0);
    }

    #[test]
    fn body_preview_is_bounded() {
        let probe = track();
        let long_body: String = (0..5000)
            .map(|i| format!("[00:0{}]line {i}\n", i % 10))
            .collect();
        let mut candidate = scored(
            ProviderName::Lrclib,
            "Anxiety",
            "Cold Hart",
            Some(&long_body),
            None,
            0.9,
        );
        candidate.candidate.synced = Some(long_body);
        let row = to_ui_candidate(&probe, &candidate);
        assert!(
            row.body.lines().count() <= PREVIEW_LINES,
            "the preview must not load a whole novel into the UI model"
        );
    }

    #[test]
    fn a_plain_only_candidate_is_reported_as_plain() {
        let probe = track();
        let plain = scored(
            ProviderName::Genius,
            "Anxiety",
            "Cold Hart",
            None,
            Some("just words"),
            0.81,
        );
        let row = to_ui_candidate(&probe, &plain);
        assert_eq!(row.kind.as_str(), "plain");
        assert!(!row.has_timestamps);
        assert_eq!(row.body.as_str(), "just words");
        assert!(row.synced_body.is_empty());
        assert_eq!(row.plain_body.as_str(), "just words");
    }

    #[test]
    fn a_synced_candidate_offers_both_preview_bodies() {
        let probe = track();
        let synced = scored(
            ProviderName::Lrclib,
            "Anxiety",
            "Cold Hart",
            Some("[00:01.00]first\n[00:02.00]second"),
            None,
            0.9,
        );
        let row = to_ui_candidate(&probe, &synced);
        assert_eq!(
            row.synced_body.as_str(),
            "[00:01.00]first\n[00:02.00]second"
        );
        assert_eq!(
            row.plain_body.as_str(),
            "first\nsecond",
            "the plain preview must not show LRC timestamps"
        );
        assert_eq!(row.body.as_str(), row.synced_body.as_str());
    }

    #[test]
    fn chooser_session_keeps_the_original_target() {
        let original = track();
        let mut newly_selected = track();
        newly_selected.audio_path = "/tmp/Another Artist - Another Song.wav".to_string();
        let session = ChooserSession {
            target: Some(original.clone()),
        };

        assert_eq!(
            session.target.as_ref().unwrap().audio_path,
            original.audio_path
        );
        assert_ne!(
            session.target.as_ref().unwrap().audio_path,
            newly_selected.audio_path
        );
    }

    #[test]
    fn provider_events_map_to_visible_terminal_states() {
        let mut states = vec![ProviderSearchState {
            provider: "LRCLib".into(),
            state: "queued".into(),
            detail: "Waiting".into(),
        }];

        apply_provider_event(
            &mut states,
            &lyrics_core::DownloadEvent::Retrying {
                provider: ProviderName::Lrclib,
                attempt: 1,
                delay_seconds: 2,
            },
        );
        assert_eq!(states[0].state.as_str(), "retrying");
        assert_eq!(states[0].detail.as_str(), "Retrying in 2s");

        apply_provider_event(
            &mut states,
            &lyrics_core::DownloadEvent::ProviderFound {
                provider: ProviderName::Lrclib,
                synced: true,
            },
        );
        assert_eq!(states[0].state.as_str(), "found");
        assert_eq!(states[0].detail.as_str(), "Synced found");
    }

    #[test]
    fn a_concrete_platform_filter_builds_only_that_provider() {
        // Musixmatch is enabled but has no key: an explicit Musixmatch search must
        // still fail cleanly rather than silently returning an empty provider set.
        let settings = lyrics_core::AppSettings::default();
        let err =
            crate::downloads::single_provider_for_settings(ProviderName::Musixmatch, &settings)
                .err()
                .expect("musixmatch without a key must error");
        assert!(
            err.contains("Musixmatch requires an API key"),
            "unexpected error: {err}"
        );

        // A concrete filter builds exactly the named provider, so the chooser's
        // strip can never disagree with the platform the user picked.
        let providers =
            crate::downloads::single_provider_for_settings(ProviderName::Genius, &settings)
                .expect("genius provider must build");
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].name(), ProviderName::Genius);

        // The parse used by the chooser maps the UI keys to the same provider.
        assert_eq!(
            crate::downloads::parse_target_provider("megalobiz"),
            Some(ProviderName::Megalobiz)
        );
        assert_eq!(crate::downloads::parse_target_provider("all"), None);
    }

    #[test]
    fn provider_failed_daily_limit_is_reported_as_a_countdown() {
        let mut states = vec![ProviderSearchState {
            provider: "Megalobiz".into(),
            state: "searching".into(),
            detail: "Searching".into(),
        }];
        apply_provider_event(
            &mut states,
            &lyrics_core::DownloadEvent::ProviderFailed {
                provider: ProviderName::Megalobiz,
                message: "Megalobiz daily limit reached (resets in 3725s)".to_string(),
            },
        );
        assert_eq!(states[0].state.as_str(), "error");
        assert_eq!(
            states[0].detail.as_str(),
            "Daily limit reached — resets in 1:02:05"
        );

        // Rate limiting gets a short, distinct message instead of the raw error.
        apply_provider_event(
            &mut states,
            &lyrics_core::DownloadEvent::ProviderFailed {
                provider: ProviderName::Megalobiz,
                message: "provider rate limit reached; retry after 30 seconds".to_string(),
            },
        );
        assert_eq!(states[0].detail.as_str(), "Rate limited");
    }
}
