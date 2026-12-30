use crate::art_loader::{album_cover_image, track_cover_now, ArtLoader};
use crate::library_model::{
    detail_indices, format_time, note_track_played, open_database, same_audio_path, AppState,
    DetailSource,
};
use crate::lyrics_sync::*;
use crate::MainWindow;
use lofty::prelude::AudioFile;
use lyrics_core::audio_source;
use lyrics_core::{
    find_active_line_index, find_active_word_index, AudioEngine, LrcLine, MutexExt, Track,
    WaveformStore,
};
use rodio::Source;
use slint::{ComponentHandle, Model, ModelRc, Timer, TimerMode, VecModel};
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

// ---------------------------------------------------------------------------
// Audio engine
// ---------------------------------------------------------------------------

pub(crate) struct RodioAudioEngine {
    pub(crate) _stream: Option<rodio::OutputStream>,
    pub(crate) stream_handle: Option<rodio::OutputStreamHandle>,
    pub(crate) sink: Option<rodio::Sink>,
    pub(crate) current_path: Option<String>,
    pub(crate) duration: Option<f64>,
    pub(crate) volume: f32,
    pub(crate) speed: f32,
    /// Live RMS amplitude from the audio stream, updated ~every 2048 samples.
    pub(crate) live_level: audio_source::LiveLevel,
    /// Preloaded next track for gapless/crossfade playback. The sink is
    /// created and its source appended while the current track is still
    /// playing, so activating it has no sink/decode-start gap.
    next_sink: Option<rodio::Sink>,
    next_path: Option<String>,
    next_duration: Option<f64>,
    next_live_level: Option<audio_source::LiveLevel>,
    /// Wall-clock start of the current crossfade, while `fading` is set.
    fade_started: Option<std::time::Instant>,
    fading: bool,
    /// Set when `adopt_next` promoted the prepared sink; the next `play()`
    /// for that same path is the UI catching up, not a restart.
    just_adopted: bool,
}

/// Equal-power crossfade gains for progress `p` in 0..1: the outgoing track
/// follows cos, the incoming sin, so total power stays roughly constant.
pub(crate) fn fade_gains(progress: f32) -> (f32, f32) {
    let p = progress.clamp(0.0, 1.0);
    let angle = p * std::f32::consts::FRAC_PI_2;
    (angle.cos(), angle.sin())
}

impl RodioAudioEngine {
    pub(crate) fn new() -> Self {
        let (_stream, stream_handle) = match rodio::OutputStream::try_default() {
            Ok((s, h)) => (Some(s), Some(h)),
            Err(e) => {
                crate::applog_warn!("Audio output device notice: {e}");
                (None, None)
            }
        };
        Self {
            _stream,
            stream_handle,
            sink: None,
            current_path: None,
            duration: None,
            volume: 0.7,
            speed: 1.0,
            live_level: audio_source::LiveLevel::new(),
            next_sink: None,
            next_path: None,
            next_duration: None,
            next_live_level: None,
            fade_started: None,
            fading: false,
            just_adopted: false,
        }
    }

    fn ensure_handle(&mut self) -> Result<rodio::OutputStreamHandle, String> {
        if let Some(ref h) = self.stream_handle {
            return Ok(h.clone());
        }
        let (s, h) =
            rodio::OutputStream::try_default().map_err(|e| format!("Audio device error: {e}"))?;
        self._stream = Some(s);
        self.stream_handle = Some(h.clone());
        Ok(h)
    }

    fn read_duration(path: &str) -> Option<f64> {
        let tagged = lofty::probe::Probe::open(path).ok()?.read().ok()?;
        let dur = tagged.properties().duration().as_secs_f64();
        (dur > 0.0).then_some(dur)
    }

    /// Drop the preloaded next track (explicit track change, seek, stop).
    pub(crate) fn clear_next(&mut self) {
        if let Some(sink) = self.next_sink.take() {
            sink.stop();
        }
        self.next_path = None;
        self.next_duration = None;
        self.next_live_level = None;
        self.fade_started = None;
        self.fading = false;
        self.just_adopted = false;
    }

    /// Open `path` into a paused sink ready to take over. With a crossfade
    /// configured the incoming sink starts silent and `update_fade` raises
    /// it; gapless mode starts it at full volume. Returns false when the
    /// file cannot be decoded — the caller then falls back to the normal
    /// end-of-track advance.
    pub(crate) fn prepare_next(&mut self, path: &str, crossfade_secs: f32) -> bool {
        if self.next_path.as_deref() == Some(path) && self.next_sink.is_some() {
            return true;
        }
        if self.sink.is_none() {
            return false;
        }
        let handle = match self.ensure_handle() {
            Ok(handle) => handle,
            Err(_) => return false,
        };
        self.clear_next();
        let Ok(source) = audio_source::FileSource::open(std::path::Path::new(path)) else {
            return false;
        };
        let decoded_duration = source.total_duration().map(|d| d.as_secs_f64());
        let live = audio_source::LiveLevel::new();
        let captured = audio_source::LevelCapture::new(source, live.clone());
        let Ok(sink) = rodio::Sink::try_new(&handle) else {
            return false;
        };
        sink.set_volume(if crossfade_secs > 0.0 {
            0.0
        } else {
            self.volume
        });
        sink.set_speed(self.speed);
        sink.append(captured);
        sink.pause();
        self.next_duration = Self::read_duration(path).or(decoded_duration);
        self.next_live_level = Some(live);
        self.next_sink = Some(sink);
        self.next_path = Some(path.to_string());
        true
    }

    /// Start the prepared sink (crossfade ramp-up begins on the next tick).
    pub(crate) fn begin_crossfade(&mut self) {
        if self.next_sink.is_some() && !self.fading {
            self.fading = true;
            self.fade_started = Some(std::time::Instant::now());
            if let Some(sink) = &self.next_sink {
                sink.play();
            }
        }
    }

    /// Advance an in-flight crossfade by wall clock. Returns true when the
    /// fade finished and the prepared sink was adopted as the main sink.
    pub(crate) fn update_fade(&mut self, crossfade_secs: f32) -> bool {
        if !self.fading {
            return false;
        }
        let Some(started) = self.fade_started else {
            return false;
        };
        let progress = if crossfade_secs > 0.0 {
            (started.elapsed().as_secs_f32() / crossfade_secs).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let (out_gain, in_gain) = fade_gains(progress);
        if let Some(sink) = &self.sink {
            sink.set_volume(self.volume * out_gain);
        }
        if let Some(sink) = &self.next_sink {
            sink.set_volume(self.volume * in_gain);
        }
        if progress >= 1.0 {
            return self.adopt_next();
        }
        false
    }

    /// Promote the prepared sink to the main sink (starting it first when
    /// gapless mode reaches the boundary without a crossfade).
    pub(crate) fn adopt_next(&mut self) -> bool {
        let Some(next) = self.next_sink.take() else {
            return false;
        };
        if let Some(old) = self.sink.take() {
            old.stop();
        }
        next.set_volume(self.volume);
        next.set_speed(self.speed);
        next.play();
        self.sink = Some(next);
        self.current_path = self.next_path.take();
        self.duration = self.next_duration.take();
        if let Some(live) = self.next_live_level.take() {
            self.live_level = live;
        }
        self.fade_started = None;
        self.fading = false;
        self.just_adopted = true;
        true
    }
}

impl AudioEngine for RodioAudioEngine {
    fn play(&mut self, path: &str) -> Result<(), String> {
        // Gapless handoff: the prepared sink was already adopted for this
        // path and the UI is now switching to it. Playing it again would
        // restart the track part-way through the crossfade.
        if self.just_adopted && self.current_path.as_deref() == Some(path) {
            self.just_adopted = false;
            return Ok(());
        }
        self.stop();
        let handle = self.ensure_handle()?;
        // Our own symphonia source, not `rodio::Decoder`: the latter panics on
        // M4A/AAC files (see `audio_source` for the gory details).
        let source = audio_source::FileSource::open(std::path::Path::new(path))?;
        let decoded_duration = source.total_duration().map(|d| d.as_secs_f64());
        // Wrap in LevelCapture so we can read live amplitude from the UI timer.
        let live = audio_source::LiveLevel::new();
        self.live_level = live.clone();
        let captured = audio_source::LevelCapture::new(source, live);
        let sink = rodio::Sink::try_new(&handle).map_err(|e| format!("Sink error: {e}"))?;
        sink.set_volume(self.volume);
        sink.set_speed(self.speed);
        sink.append(captured);
        sink.play();
        self.duration = Self::read_duration(path).or(decoded_duration);
        self.sink = Some(sink);
        self.current_path = Some(path.to_string());
        Ok(())
    }

    fn toggle_pause(&mut self) -> Result<bool, String> {
        if let Some(ref sink) = self.sink {
            // During a crossfade both sinks take the same pause state; the
            // fade clock restarts on resume so gains do not jump.
            if sink.is_paused() {
                sink.play();
                if let Some(next) = &self.next_sink {
                    next.play();
                }
                if self.fading {
                    self.fade_started = Some(std::time::Instant::now());
                }
                Ok(false)
            } else {
                sink.pause();
                if let Some(next) = &self.next_sink {
                    next.pause();
                }
                Ok(true)
            }
        } else if let Some(path) = self.current_path.clone() {
            self.play(&path)?;
            Ok(false)
        } else {
            Err("No track selected".to_string())
        }
    }

    fn position_seconds(&self) -> Option<f64> {
        self.sink.as_ref().map(|s| s.get_pos().as_secs_f64())
    }

    fn stop(&mut self) {
        self.clear_next();
        if let Some(sink) = self.sink.take() {
            sink.stop();
        }
    }

    fn seek(&mut self, position_secs: f64) -> Result<(), String> {
        // Seeking invalidates the boundary the prepared track was lined up
        // against; the timer will prepare again near the new end.
        self.clear_next();
        let sink = self.sink.as_ref().ok_or("no track loaded")?;
        sink.try_seek(Duration::from_secs_f64(position_secs))
            .map_err(|e| e.to_string())
    }

    fn set_volume(&mut self, volume: f32) {
        self.volume = volume;
        // Mid-crossfade the ramp owns both gains (see update_fade).
        if !self.fading {
            if let Some(sink) = &self.sink {
                sink.set_volume(volume);
            }
        }
    }

    fn set_speed(&mut self, speed: f32) {
        self.speed = speed;
        if let Some(sink) = &self.sink {
            sink.set_speed(speed);
        }
        if let Some(sink) = &self.next_sink {
            sink.set_speed(speed);
        }
    }

    fn duration_seconds(&self) -> Option<f64> {
        self.duration
    }

    fn is_playing(&self) -> bool {
        self.sink
            .as_ref()
            .map(|s| !s.is_paused() && !s.empty())
            .unwrap_or(false)
    }
}

// ---------------------------------------------------------------------------
// Waveform extraction, caching, and sound-reactive playback (Send-safe)
// ---------------------------------------------------------------------------

/// Decoded per-track envelopes, keyed by audio path. Shared through an `Arc` so
/// the playback timer can read one 30 times a second without copying it.
pub(crate) type WaveformCacheMap = Arc<Mutex<HashMap<String, Arc<Vec<f32>>>>>;

/// Bars drawn in the seek bar. Fixed: the model is written in place every tick,
/// so its length must never change while the UI is bound to it.
pub(crate) const WAVEFORM_BARS: usize = 144;
/// Loudness buckets kept per track — about 120 ms each on a 3-minute song, which
/// is fine enough for the bars to react to a drum hit.
const ENVELOPE_BUCKETS: usize = 1500;
/// How far behind the playhead (in track fraction) the live level is applied.
const PULSE_WIDTH: f32 = 0.025;

/// A clean, flat baseline shape used before a track's envelope has been decoded
/// (and for files that cannot be decoded at all).
pub(crate) fn synthetic_shape(count: usize) -> Vec<f32> {
    vec![0.15f32; count]
}

pub(crate) fn default_waveform() -> Vec<f32> {
    synthetic_shape(WAVEFORM_BARS)
}

/// Blend average energy with peaks so a sustained loud passage and an isolated
/// hit do not both become the same flat, full-height bar after down-sampling.
pub(crate) fn envelope_bars(envelope: &[f32], bars: usize) -> Vec<f32> {
    if bars == 0 {
        return Vec::new();
    }
    if envelope.is_empty() {
        return synthetic_shape(bars);
    }
    (0..bars)
        .map(|i| {
            let low = i * envelope.len() / bars;
            let high = (((i + 1) * envelope.len() / bars).max(low + 1)).min(envelope.len());
            let window = &envelope[low..high];
            let peak = window.iter().copied().fold(0.0f32, f32::max);
            let mean = window.iter().sum::<f32>() / window.len() as f32;
            0.65 * mean + 0.35 * peak
        })
        .collect()
}

/// Writes `values` into the waveform model, touching only the rows that actually
/// changed.
pub(crate) fn write_waveform_bars(model: &VecModel<f32>, values: &[f32]) {
    for (index, &value) in values.iter().enumerate() {
        if index >= model.row_count() {
            break;
        }
        let changed = model
            .row_data(index)
            .map(|current| (current - value).abs() > 0.004)
            .unwrap_or(true);
        if changed {
            model.set_row_data(index, value);
        }
    }
}

/// The bars to draw for `progress` (0..1) through the track. Used by
/// tests; production goes through `reactive_bars_from_base` with a cached
/// downsampled base.
#[allow(dead_code)]
pub(crate) fn reactive_bars(
    envelope: &[f32],
    progress: f32,
    level: f32,
    playing: bool,
) -> Vec<f32> {
    reactive_bars_from_base(
        &envelope_bars(envelope, WAVEFORM_BARS),
        progress,
        level,
        playing,
    )
}

/// Pulses applied to already-downsampled `base` bars. The 33 ms playback
/// timer computes the base once per envelope and only re-blends the pulse
/// per tick, instead of re-downsampling 1,500 buckets every frame.
pub(crate) fn reactive_bars_from_base(
    base: &[f32],
    progress: f32,
    level: f32,
    playing: bool,
) -> Vec<f32> {
    let mut bars = base.to_vec();
    if !playing || level < 0.01 {
        return bars;
    }
    let count = bars.len().max(1) as f32;

    for (index, bar) in bars.iter_mut().enumerate() {
        let fraction = (index as f32 + 0.5) / count;
        let base = *bar;

        let dist = (progress - fraction).abs();
        let near = (1.0 - dist / PULSE_WIDTH).clamp(0.0, 1.0);
        let pulse = near * near * level * 0.12;

        *bar = (base + pulse).clamp(0.12, 1.0);
    }
    bars
}

/// Pushes `values` into the seek bar's waveform model in place.
pub(crate) fn set_waveform_bars(window: &MainWindow, values: &[f32]) {
    let model = window.get_waveform_data();
    match model.as_any().downcast_ref::<VecModel<f32>>() {
        Some(vec) => write_waveform_bars(vec, values),
        None => window.set_waveform_data(ModelRc::new(VecModel::from(values.to_vec()))),
    }
}

pub(crate) fn compute_audio_waveform(audio_path: &str) -> Vec<f32> {
    audio_source::waveform_bars(std::path::Path::new(audio_path), ENVELOPE_BUCKETS, || {
        synthetic_shape(ENVELOPE_BUCKETS)
    })
}

/// Generation of the latest cold-start request. A worker whose generation
/// no longer matches must not touch the engine or the UI (the user skipped).
static PLAY_GEN: AtomicU64 = AtomicU64::new(0);
/// A cold start is probing/decoding on a worker thread. The position timer
/// must not mistake the sink-less gap for a finished track.
static PLAY_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
thread_local! {
    /// Consecutive cold-start failures auto-skipped on the UI thread.
    static SKIP_ATTEMPTS: Cell<u32> = const { Cell::new(0) };
}

fn audio_file_exists(path: &str) -> bool {
    std::path::Path::new(path).is_file()
}

/// A prepared cold-start sink waiting for the UI thread to install it.
struct ColdStart {
    sink: rodio::Sink,
    live_level: audio_source::LiveLevel,
    duration: Option<f64>,
}

/// Cold-start results queued by worker threads. The engine itself is not
/// Send (cpal stream), so workers only handle the cloned output handle
/// plus file probing; the position timer (UI thread) drains this queue,
/// drops stale generations, and installs the current one.
static COLD_RESULTS: Mutex<Vec<(u64, Result<ColdStart, String>)>> = Mutex::new(Vec::new());

// ---------------------------------------------------------------------------
// Track setup & waveform loading
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub(crate) fn setup_track_for_playback(
    track: &Track,
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    engine: &Arc<Mutex<RodioAudioEngine>>,
    lyric_state: &Arc<Mutex<Vec<LrcLine>>>,
    art_loader: &Arc<ArtLoader>,
    waveform_cache: &WaveformCacheMap,
    auto_play: bool,
) {
    window.set_track_title(track.title.clone().into());
    window.set_track_subtitle(format!("{} • {}", track.artist, track.album).into());
    window.set_track_album(track.album.clone().into());
    window.set_playing_path(track.audio_path.clone().into());
    window.set_has_track(true);

    let cover_opt =
        track_cover_now(track, art_loader).or_else(|| album_cover_image(&track.album, art_loader));
    if let Some(ref cover) = cover_opt {
        window.set_track_cover(cover.clone());
        window.set_has_cover(true);
        art_loader.set_player_album(None);
    } else {
        window.set_track_cover(slint::Image::default());
        window.set_has_cover(false);
        art_loader.set_player_album(Some(track.album.clone()));
    }

    let stamp = track.mtime.unwrap_or(0.0) as u64;
    let path = track.audio_path.clone();
    window.set_waveform_track_path(path.clone().into());

    let cached_envelope = {
        let cache = waveform_cache.lock_ignore_poison();
        cache.get(&path).cloned()
    };

    let cached_envelope = cached_envelope.or_else(|| {
        let store = WaveformStore::default_location()?;
        let envelope = store.get(&path, stamp)?;
        let arc = Arc::new(envelope);
        if let Ok(mut cache) = waveform_cache.lock() {
            cache.insert(path.clone(), Arc::clone(&arc));
        }
        Some(arc)
    });

    if let Some(envelope) = cached_envelope {
        set_waveform_bars(window, &envelope_bars(&envelope, WAVEFORM_BARS));
    } else {
        set_waveform_bars(window, &default_waveform());
        let wf_cache = Arc::clone(waveform_cache);
        let weak = window.as_weak();
        let bg_path = path.clone();
        thread::spawn(move || {
            let envelope = Arc::new(compute_audio_waveform(&bg_path));
            if let Some(store) = WaveformStore::default_location() {
                store.put(&bg_path, stamp, &envelope);
            }
            if let Ok(mut cache) = wf_cache.lock() {
                cache.insert(bg_path.clone(), Arc::clone(&envelope));
            }
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = weak.upgrade() {
                    // A previous track's slow decode must never replace the
                    // waveform after the listener has already skipped ahead.
                    if !w.get_has_track() || w.get_waveform_track_path().as_str() != bg_path {
                        return;
                    }
                    set_waveform_bars(&w, &envelope_bars(&envelope, WAVEFORM_BARS));
                }
            });
        });
    }

    setup_lyrics_for_track(track, window, lyric_state);

    let is_favorite = app_state
        .lock()
        .map(|state| state.favorite_paths.contains(&track.audio_path))
        .unwrap_or(false);
    window.set_current_is_favorite(is_favorite);
    let rating = app_state
        .lock()
        .map(|state| state.ratings.get(&track.audio_path).copied().unwrap_or(0))
        .unwrap_or(0);
    window.set_current_rating(rating);

    // ReplayGain: stored per-track loudness normalized to −14 LUFS. The
    // queue drawer's Normalize toggle applies the same gain per track
    // even when the global ReplayGain setting is off.
    let normalize_active = app_state
        .lock()
        .map(|state| state.queue_normalize)
        .unwrap_or(false);
    let replaygain_volume: Option<f32> = if window.get_settings_replay_gain() || normalize_active {
        let loudness = app_state.lock().ok().and_then(|state| {
            state
                .metadata
                .get(&track.audio_path)
                .and_then(|m| m.loudness_lufs)
        });
        loudness.map(|lufs| {
            let gain_db = (-14.0 - lufs).clamp(-12.0, 12.0) as f32;
            let base = if window.get_is_muted() {
                0.0
            } else {
                window.get_volume()
            };
            (base * 10f32.powf(gain_db / 20.0)).clamp(0.0, 1.5)
        })
    } else {
        None
    };

    let mut played_ok = false;
    // Peek before touching current_path: after adoption the flag means
    // "the prepared sink is already sounding this exact track".
    let adopted = {
        let eng = engine.lock_ignore_poison();
        eng.just_adopted && eng.current_path.as_deref() == Some(track.audio_path.as_str())
    };
    {
        let mut eng = engine.lock_ignore_poison();
        eng.current_path = Some(track.audio_path.clone());
    }
    if auto_play && adopted {
        // Gapless handoff: `play()` short-circuits instead of restarting
        // the already-sounding prepared sink.
        if let Ok(mut eng) = engine.lock() {
            match eng.play(&track.audio_path) {
                Ok(()) => {
                    played_ok = true;
                    if let Some(volume) = replaygain_volume {
                        eng.set_volume(volume);
                    }
                    window.set_is_playing(true);
                    window.set_playback_icon("⏸".into());
                    SKIP_ATTEMPTS.with(|c| c.set(0));
                }
                Err(e) => {
                    crate::applog_error!("Audio playback error: {e}");
                    window.set_is_playing(false);
                    window.set_playback_icon("▶".into());
                }
            }
        }
    } else if auto_play {
        // Cold start off the UI thread: probing/decoding the file used to
        // freeze the window for its duration (the track-change shutter).
        // The engine/stream is not Send, so the worker only takes the
        // cloned output handle (obtained here, on the UI thread), probes
        // the file, and builds a sink; results queue in COLD_RESULTS and
        // the position timer installs them (generation-checked).
        let handle_params = {
            let mut eng = engine.lock_ignore_poison();
            eng.ensure_handle().ok().map(|h| (h, eng.volume, eng.speed))
        };
        match handle_params {
            Some((handle, volume0, speed0)) => {
                let gen = PLAY_GEN.fetch_add(1, Ordering::Relaxed) + 1;
                PLAY_IN_FLIGHT.store(true, Ordering::Relaxed);
                window.set_is_playing(false);
                window.set_playback_icon("▶".into());
                let path_thread = track.audio_path.clone();
                thread::spawn(move || {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let source =
                            audio_source::FileSource::open(std::path::Path::new(&path_thread))?;
                        let decoded_duration = source.total_duration().map(|d| d.as_secs_f64());
                        let live = audio_source::LiveLevel::new();
                        let captured = audio_source::LevelCapture::new(source, live.clone());
                        let sink = rodio::Sink::try_new(&handle)
                            .map_err(|e| format!("Sink error: {e}"))?;
                        sink.set_volume(volume0);
                        sink.set_speed(speed0);
                        sink.append(captured);
                        Ok(ColdStart {
                            sink,
                            live_level: live,
                            duration: RodioAudioEngine::read_duration(&path_thread)
                                .or(decoded_duration),
                        })
                    }))
                    .unwrap_or_else(|_| Err("audio worker panicked".to_string()));
                    COLD_RESULTS.lock_ignore_poison().push((gen, result));
                });
            }
            None => {
                crate::applog_error!("Audio playback error: no output device");
                window.set_is_playing(false);
                window.set_playback_icon("▶".into());
                window.set_lyrics_action_status("Audio output unavailable.".into());
                window.set_lyrics_action_is_error(true);
            }
        }
    } else {
        // Loading paused invalidates any cold start still in flight.
        PLAY_GEN.fetch_add(1, Ordering::Relaxed);
        PLAY_IN_FLIGHT.store(false, Ordering::Relaxed);
    }

    if auto_play && played_ok {
        // Recently Played: remember in memory at once (the filter reads it
        // immediately) and persist on a worker thread so the UI thread
        // never waits on SQLite.
        if let Ok(mut state) = app_state.lock() {
            note_track_played(&mut state, &track.audio_path);
            crate::library_model::refresh_recent_strip(window, &state, art_loader);
        }
        let path = track.audio_path.clone();
        thread::spawn(move || {
            if let Ok(db) = open_database() {
                let _ = db.record_play(&path);
            }
        });
    }
}

pub(crate) fn prefetch_track_waveform(track: &Track, waveform_cache: &WaveformCacheMap) {
    let path = track.audio_path.clone();
    let stamp = track.mtime.unwrap_or(0.0) as u64;
    {
        if let Ok(cache) = waveform_cache.lock() {
            if cache.contains_key(&path) {
                return;
            }
        }
    }
    if let Some(store) = WaveformStore::default_location() {
        if let Some(bars) = store.get(&path, stamp) {
            if let Ok(mut cache) = waveform_cache.lock() {
                cache.insert(path, Arc::new(bars));
            }
            return;
        }
    }
    let wf_cache = Arc::clone(waveform_cache);
    thread::spawn(move || {
        let envelope = Arc::new(compute_audio_waveform(&path));
        if let Some(store) = WaveformStore::default_location() {
            store.put(&path, stamp, &envelope);
        }
        if let Ok(mut cache) = wf_cache.lock() {
            cache.insert(path, envelope);
        }
    });
}

// ---------------------------------------------------------------------------
// Queue ordering (repeat / shuffle)
// ---------------------------------------------------------------------------

/// Nanosecond clock used to seed shuffle selection. Mixing it in `shuffle_index`
/// keeps repeated manual skips from walking a predictable arithmetic sequence.
pub(crate) fn shuffle_seed() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0)
}

/// SplitMix64 finaliser: cheap, deterministic, and good enough to scatter the
/// indices of a playlist without pulling in an RNG dependency.
fn mix_seed(seed: u64) -> u64 {
    let mut mixed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    mixed ^ (mixed >> 31)
}

/// A pseudo-random index that is never `current` when the queue has more than
/// one row. The offset is drawn from `1..len`, so the result wraps without ever
/// repeating the track that just finished.
fn shuffled_index(len: usize, current: Option<usize>, seed: u64) -> usize {
    let mixed = mix_seed(seed);
    match current {
        Some(current) if len > 1 => {
            let offset = 1 + (mixed % (len as u64 - 1)) as usize;
            (current + offset) % len
        }
        _ => (mixed % len as u64) as usize,
    }
}

/// The row to play after `current`.
///
/// * `repeat_mode == 2` replays the current row on natural auto-advance.
/// * Shuffle picks a different row when there is more than one row.
/// * `repeat_mode == 1` wraps at the end; with repeat off an auto-advance at
///   the end stops, while an explicit Next still wraps.
pub(crate) fn next_queue_index(
    current: Option<usize>,
    len: usize,
    repeat_mode: i32,
    shuffle_enabled: bool,
    is_auto_advance: bool,
    seed: u64,
) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let Some(current) = current.filter(|&index| index < len) else {
        return Some(if shuffle_enabled && len > 1 {
            shuffled_index(len, None, seed)
        } else {
            0
        });
    };

    if is_auto_advance && repeat_mode == 2 {
        return Some(current);
    }
    if shuffle_enabled && len > 1 {
        return Some(shuffled_index(len, Some(current), seed));
    }
    if current + 1 < len {
        return Some(current + 1);
    }
    if repeat_mode == 1 || !is_auto_advance {
        return Some(0);
    }
    None
}

/// The row to play before `current`, mirroring [`next_queue_index`].
pub(crate) fn prev_queue_index(
    current: Option<usize>,
    len: usize,
    repeat_mode: i32,
    shuffle_enabled: bool,
    is_auto_advance: bool,
    seed: u64,
) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let Some(current) = current.filter(|&index| index < len) else {
        return Some(if shuffle_enabled && len > 1 {
            shuffled_index(len, None, seed)
        } else {
            len - 1
        });
    };

    if is_auto_advance && repeat_mode == 2 {
        return Some(current);
    }
    if shuffle_enabled && len > 1 {
        return Some(shuffled_index(len, Some(current), seed));
    }
    if current > 0 {
        return Some(current - 1);
    }
    if repeat_mode == 1 || !is_auto_advance {
        return Some(len - 1);
    }
    None
}

pub(crate) fn prefetch_next_track(
    app_state: &Arc<Mutex<AppState>>,
    waveform_cache: &WaveformCacheMap,
) {
    let next_track = {
        let Ok(s) = app_state.lock() else { return };
        let total = s.filtered_tracks.len();
        let next_row =
            next_queue_index(s.current_filtered_row, total, 1, false, false, 0).unwrap_or(0);
        s.filtered_tracks
            .get(next_row)
            .and_then(|&idx| s.all_tracks.get(idx))
            .cloned()
    };
    if let Some(track) = next_track.filter(|t| audio_file_exists(&t.audio_path)) {
        prefetch_track_waveform(&track, waveform_cache);
    }
}

/// Pop the head of the manual play queue and resolve it to a library track.
/// Stale entries (files no longer in the library) are discarded. The DB row
/// is removed on a worker thread; the in-memory queue is authoritative here.
fn take_manual_queue_track(state: &mut AppState) -> Option<Track> {
    while let Some(path) = state.manual_queue.first().cloned() {
        state.manual_queue.remove(0);
        let db_path = path.clone();
        std::thread::spawn(move || {
            if let Ok(db) = open_database() {
                let _ = db.queue_remove(&db_path);
            }
        });
        if let Some(idx) = state
            .all_tracks
            .iter()
            .position(|t| same_audio_path(&t.audio_path, &path))
        {
            if let Some(track) = state.all_tracks.get(idx).cloned() {
                if !audio_file_exists(&track.audio_path) {
                    crate::applog_warn!(
                        "Skipping queued track whose file is missing: {}",
                        track.audio_path
                    );
                    continue;
                }
                match state
                    .filtered_tracks
                    .iter()
                    .position(|&filtered_idx| filtered_idx == idx)
                {
                    Some(row) => state.current_filtered_row = Some(row),
                    None => state.current_filtered_row = None,
                }
                return Some(track);
            }
        }
    }
    None
}

pub(crate) fn play_next_track(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    engine: &Arc<Mutex<RodioAudioEngine>>,
    lyric_state: &Arc<Mutex<Vec<LrcLine>>>,
    art_loader: &Arc<ArtLoader>,
    waveform_cache: &WaveformCacheMap,
    is_auto_advance: bool,
) {
    let repeat_mode = window.get_repeat_mode();
    let shuffle_enabled = window.get_shuffle_enabled();
    let next_track_opt = {
        let mut s = match app_state.lock() {
            Ok(guard) => guard,
            Err(_) => return,
        };
        let total = s.filtered_tracks.len();
        // Manual queue wins over both the prepared (gapless) row and the
        // filtered-list advance: it was queued explicitly by the user. The
        // gapless preloader peeks at the same queue, so on auto-advance the
        // prepared sink already holds this track's audio.
        if let Some(manual) = take_manual_queue_track(&mut s) {
            s.prepared_next_row = None;
            Some(manual)
        } else {
            // Gapless: an auto-advance lands on the row that was prepared near
            // the end of the previous track. An explicit Next ignores (and
            // discards) the preparation and resolves fresh.
            let prepared_row = if is_auto_advance {
                s.prepared_next_row.take().filter(|&row| row < total)
            } else {
                s.prepared_next_row = None;
                None
            };
            // Skip rows whose audio file vanished from disk (deleted albums
            // linger as DB rows until the next scan prunes them): landing on
            // one used to stall playback with a dead sink.
            let mut candidate = prepared_row.or_else(|| {
                next_queue_index(
                    s.current_filtered_row,
                    total,
                    repeat_mode,
                    shuffle_enabled,
                    is_auto_advance,
                    shuffle_seed(),
                )
            });
            let mut steps = 0usize;
            let mut found = None;
            while let Some(row) = candidate {
                let track = s
                    .filtered_tracks
                    .get(row)
                    .and_then(|&idx| s.all_tracks.get(idx))
                    .cloned();
                match track {
                    Some(t) if audio_file_exists(&t.audio_path) => {
                        s.current_filtered_row = Some(row);
                        found = Some(t);
                        break;
                    }
                    _ => {
                        steps += 1;
                        if steps > total {
                            break;
                        }
                        candidate = next_queue_index(
                            Some(row),
                            total,
                            repeat_mode,
                            shuffle_enabled,
                            is_auto_advance,
                            shuffle_seed(),
                        );
                    }
                }
            }
            // Auto-continue radio: the list/queue ran out during
            // automatic advance — instead of stopping, keep playing
            // similar tracks (same artist/genre/decade, well rated).
            if found.is_none() && is_auto_advance && s.radio_mode {
                let anchor = s
                    .current_filtered_row
                    .and_then(|row| s.filtered_tracks.get(row))
                    .and_then(|&idx| s.all_tracks.get(idx))
                    .cloned()
                    .or_else(|| {
                        let playing = window.get_playing_path().to_string();
                        s.all_tracks
                            .iter()
                            .find(|t| t.audio_path == playing)
                            .cloned()
                    });
                if let Some(anchor) = anchor {
                    let exclude: HashSet<String> =
                        s.recent_paths.iter().take(10).cloned().collect();
                    let picks = lyrics_core::radio_candidates(
                        &anchor,
                        &s.all_tracks,
                        &s.metadata,
                        &s.ratings,
                        &exclude,
                        25,
                    );
                    // First pick whose file exists; join the filtered
                    // list when the pick is part of it so Next/Prev and
                    // row highlighting stay coherent.
                    for path in picks {
                        if let Some(track) = s
                            .all_tracks
                            .iter()
                            .find(|t| t.audio_path == path && audio_file_exists(&t.audio_path))
                            .cloned()
                        {
                            if let Some(row) = s
                                .filtered_tracks
                                .iter()
                                .position(|&idx| s.all_tracks[idx].audio_path == path)
                            {
                                s.current_filtered_row = Some(row);
                            }
                            found = Some(track);
                            break;
                        }
                    }
                }
            }
            found
        }
    };

    if !is_auto_advance {
        if let Ok(mut eng) = engine.lock() {
            eng.clear_next();
        }
    }

    if let Some(track) = next_track_opt {
        setup_track_for_playback(
            &track,
            window,
            app_state,
            engine,
            lyric_state,
            art_loader,
            waveform_cache,
            true,
        );
        prefetch_next_track(app_state, waveform_cache);
    }
}

/// Forget any gapless preparation. Called on every explicit track change
/// (row click, queue jump, previous) so a stale prepared sink can never be
/// adopted for a track the user did not choose.
pub(crate) fn clear_prepared(
    app_state: &Arc<Mutex<AppState>>,
    engine: &Arc<Mutex<RodioAudioEngine>>,
) {
    if let Ok(mut state) = app_state.lock() {
        state.prepared_next_row = None;
    }
    if let Ok(mut eng) = engine.lock() {
        eng.clear_next();
    }
}

pub(crate) fn play_prev_track(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    engine: &Arc<Mutex<RodioAudioEngine>>,
    lyric_state: &Arc<Mutex<Vec<LrcLine>>>,
    art_loader: &Arc<ArtLoader>,
    waveform_cache: &WaveformCacheMap,
) {
    let repeat_mode = window.get_repeat_mode();
    let shuffle_enabled = window.get_shuffle_enabled();
    let prev_track_opt = {
        let mut s = match app_state.lock() {
            Ok(guard) => guard,
            Err(_) => return,
        };
        let total = s.filtered_tracks.len();
        let mut candidate = prev_queue_index(
            s.current_filtered_row,
            total,
            repeat_mode,
            shuffle_enabled,
            false,
            shuffle_seed(),
        );
        let mut steps = 0usize;
        let mut found = None;
        while let Some(row) = candidate {
            let track = s
                .filtered_tracks
                .get(row)
                .and_then(|&idx| s.all_tracks.get(idx))
                .cloned();
            match track {
                Some(t) if audio_file_exists(&t.audio_path) => {
                    s.current_filtered_row = Some(row);
                    found = Some(t);
                    break;
                }
                _ => {
                    steps += 1;
                    if steps > total {
                        break;
                    }
                    candidate = prev_queue_index(
                        Some(row),
                        total,
                        repeat_mode,
                        shuffle_enabled,
                        false,
                        shuffle_seed(),
                    );
                }
            }
        }
        found
    };

    if let Some(track) = prev_track_opt {
        clear_prepared(app_state, engine);
        setup_track_for_playback(
            &track,
            window,
            app_state,
            engine,
            lyric_state,
            art_loader,
            waveform_cache,
            true,
        );
        prefetch_next_track(app_state, waveform_cache);
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn play_detail_row(
    window: &slint::Weak<MainWindow>,
    state: &Arc<Mutex<AppState>>,
    engine: &Arc<Mutex<RodioAudioEngine>>,
    lyric_state: &Arc<Mutex<Vec<LrcLine>>>,
    art_loader: &Arc<ArtLoader>,
    waveform_cache: &WaveformCacheMap,
    row_idx: i32,
    source: DetailSource,
) {
    let Some(w) = window.upgrade() else { return };
    let track = {
        let Ok(mut s) = state.lock() else { return };
        let indices = detail_indices(&s, source);
        let track = indices
            .get(row_idx as usize)
            .and_then(|&i| s.all_tracks.get(i))
            .cloned();
        // Keep Next/Previous and the lyrics guard pointed at the track that was
        // actually started from the album/artist list.
        if let Some(ref track) = track {
            if let Some(row) = s.filtered_tracks.iter().position(|&i| {
                s.all_tracks
                    .get(i)
                    .map(|t| t.audio_path == track.audio_path)
                    .unwrap_or(false)
            }) {
                s.current_filtered_row = Some(row);
            }
        }
        track
    };
    if let Some(track) = track {
        clear_prepared(state, engine);
        setup_track_for_playback(
            &track,
            &w,
            state,
            engine,
            lyric_state,
            art_loader,
            waveform_cache,
            true,
        );
        prefetch_next_track(state, waveform_cache);
    }
}

// ---------------------------------------------------------------------------
// Wiring helpers (<150 lines each)
// ---------------------------------------------------------------------------

/// Saves playback modes without touching the UI thread: loading and writing
/// settings also reaches the OS credential store, which can block.
fn persist_playback_modes(repeat_mode: i32, shuffle_enabled: bool) {
    let repeat_mode = repeat_mode.clamp(0, 2) as u8;
    thread::spawn(move || {
        let mut settings = match lyrics_core::load_settings() {
            Ok(settings) => settings,
            Err(error) => {
                crate::applog_error!("Could not load settings for playback mode: {error}");
                return;
            }
        };
        settings.repeat_mode = repeat_mode;
        settings.shuffle_enabled = shuffle_enabled;
        if let Err(error) = lyrics_core::save_settings(&settings) {
            crate::applog_error!("Could not save playback mode: {error}");
        }
    });
}

pub(crate) fn wire_playback_modes(window: &MainWindow) {
    {
        let weak = window.as_weak();
        window.on_cycle_repeat(move || {
            let Some(w) = weak.upgrade() else { return };
            let next = (w.get_repeat_mode().clamp(0, 2) + 1) % 3;
            w.set_repeat_mode(next);
            persist_playback_modes(next, w.get_shuffle_enabled());
        });
    }
    {
        let weak = window.as_weak();
        window.on_toggle_shuffle(move || {
            let Some(w) = weak.upgrade() else { return };
            let next = !w.get_shuffle_enabled();
            w.set_shuffle_enabled(next);
            persist_playback_modes(w.get_repeat_mode(), next);
        });
    }
}

/// Speed steps offered by the player-bar speed button.
pub(crate) const SPEED_STEPS: [f32; 6] = [0.5, 0.75, 1.0, 1.25, 1.5, 2.0];
/// Crossfade lengths offered by the player-bar fade button. `0` is gapless
/// only (preloaded, no overlap).
pub(crate) const CROSSFADE_STEPS: [f32; 6] = [0.0, 2.0, 3.0, 5.0, 8.0, 12.0];

pub(crate) fn speed_label(speed: f32) -> String {
    if (speed - speed.round()).abs() < 0.001 {
        format!("{}×", speed.round() as i32)
    } else {
        format!("{speed}×")
    }
}

pub(crate) fn crossfade_label(secs: f32) -> String {
    format!("{}s", secs.round() as i32)
}

/// Sleep-timer steps offered by the player-bar sleep button: minutes of
/// playback before pausing, with `-1` meaning "end of current track".
pub(crate) const SLEEP_TIMER_STEPS: [i32; 7] = [0, 15, 30, 45, 60, 90, -1];

pub(crate) fn sleep_timer_label(mins: i32) -> String {
    match mins {
        0 => "Off".to_string(),
        -1 => "End".to_string(),
        m => format!("{m}m"),
    }
}

pub(crate) fn sleep_timer_index(mins: i32) -> i32 {
    SLEEP_TIMER_STEPS
        .iter()
        .position(|step| *step == mins)
        .map(|index| index as i32)
        .unwrap_or(0)
}

/// Persists the sleep-timer choice off the UI thread (settings load reaches
/// the OS credential store), like speed/crossfade persistence.
fn persist_radio_mode(enabled: bool) {
    thread::spawn(move || {
        let mut settings = match lyrics_core::load_settings() {
            Ok(settings) => settings,
            Err(error) => {
                crate::applog_error!("Could not load settings for radio mode: {error}");
                return;
            }
        };
        settings.radio_mode = enabled;
        if let Err(error) = lyrics_core::save_settings(&settings) {
            crate::applog_error!("Could not save radio mode: {error}");
        }
    });
}

fn persist_sleep_timer(mins: i32) {
    thread::spawn(move || {
        let mut settings = match lyrics_core::load_settings() {
            Ok(settings) => settings,
            Err(error) => {
                crate::applog_error!("Could not load settings for sleep timer: {error}");
                return;
            }
        };
        settings.sleep_timer_mins = mins;
        if let Err(error) = lyrics_core::save_settings(&settings) {
            crate::applog_error!("Could not save sleep timer: {error}");
        }
    });
}

pub(crate) fn nearest_step_index(steps: &[f32], value: f32) -> i32 {
    steps
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| {
            (value - **b)
                .abs()
                .partial_cmp(&(value - **a).abs())
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|(index, _)| index as i32)
        .unwrap_or(0)
}

/// Persists speed + crossfade without blocking the UI thread (settings load
/// reaches the OS credential store).
fn persist_speed_crossfade(speed: f32, crossfade_secs: f32) {
    thread::spawn(move || {
        let mut settings = match lyrics_core::load_settings() {
            Ok(settings) => settings,
            Err(error) => {
                crate::applog_error!("Could not load settings for speed/crossfade: {error}");
                return;
            }
        };
        settings.playback_speed = speed;
        settings.crossfade_secs = crossfade_secs;
        if let Err(error) = lyrics_core::save_settings(&settings) {
            crate::applog_error!("Could not save speed/crossfade: {error}");
        }
    });
}

pub(crate) fn wire_speed_and_crossfade(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    audio: &Arc<Mutex<RodioAudioEngine>>,
) {
    {
        let weak = window.as_weak();
        let engine = Arc::clone(audio);
        window.on_cycle_playback_speed(move || {
            let Some(w) = weak.upgrade() else { return };
            let next = (w
                .get_playback_speed_index()
                .clamp(0, SPEED_STEPS.len() as i32 - 1)
                + 1)
                % SPEED_STEPS.len() as i32;
            let speed = SPEED_STEPS[next as usize];
            w.set_playback_speed(speed);
            w.set_playback_speed_index(next);
            w.set_playback_speed_label(speed_label(speed).into());
            if let Ok(mut eng) = engine.lock() {
                eng.set_speed(speed);
            }
            persist_speed_crossfade(speed, w.get_crossfade_secs());
        });
    }
    {
        let weak = window.as_weak();
        window.on_cycle_crossfade(move || {
            let Some(w) = weak.upgrade() else { return };
            let next = (w
                .get_crossfade_index()
                .clamp(0, CROSSFADE_STEPS.len() as i32 - 1)
                + 1)
                % CROSSFADE_STEPS.len() as i32;
            let secs = CROSSFADE_STEPS[next as usize];
            w.set_crossfade_index(next);
            w.set_crossfade_label(crossfade_label(secs).into());
            w.set_crossfade_secs(secs);
            persist_speed_crossfade(w.get_playback_speed(), secs);
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        window.on_cycle_sleep_timer(move || {
            let Some(w) = weak.upgrade() else { return };
            let next = (w
                .get_sleep_timer_index()
                .clamp(0, SLEEP_TIMER_STEPS.len() as i32 - 1)
                + 1)
                % SLEEP_TIMER_STEPS.len() as i32;
            let mins = SLEEP_TIMER_STEPS[next as usize];
            w.set_sleep_timer_index(next);
            w.set_sleep_timer_mins(mins);
            w.set_sleep_timer_label(sleep_timer_label(mins).into());
            if let Ok(mut s) = state.lock() {
                s.sleep_deadline = (mins > 0)
                    .then(|| std::time::Instant::now() + Duration::from_secs(mins as u64 * 60));
                s.sleep_end_of_track = mins < 0;
            }
            persist_sleep_timer(mins);
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        window.on_toggle_radio(move || {
            let Some(w) = weak.upgrade() else { return };
            let next = !w.get_radio_mode();
            w.set_radio_mode(next);
            if let Ok(mut s) = state.lock() {
                s.radio_mode = next;
            }
            persist_radio_mode(next);
        });
    }
}

pub(crate) fn wire_track_triggers(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    audio: &Arc<Mutex<RodioAudioEngine>>,
    lyric_state: &Arc<Mutex<Vec<LrcLine>>>,
    art_loader: &Arc<ArtLoader>,
    waveform_cache: &WaveformCacheMap,
) {
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let lyrics = Arc::clone(lyric_state);
        let engine = Arc::clone(audio);
        let cache = Arc::clone(art_loader);
        let wf_cache = Arc::clone(waveform_cache);
        window.on_select_track(move |row_idx| {
            let Some(w) = weak.upgrade() else { return };
            let Ok(mut s) = state.lock() else { return };
            let row = row_idx as usize;
            let Some(&track_idx) = s.filtered_tracks.get(row) else {
                return;
            };
            s.current_filtered_row = Some(row);
            let Some(track) = s.all_tracks.get(track_idx).cloned() else {
                return;
            };
            // A plain click is also the multi-selection reset: batch tag
            // editing starts from this track alone until Ctrl/Shift+click.
            let old_selected = s.selected_paths.clone();
            s.selected_paths = HashSet::from([track.audio_path.clone()]);
            s.selection_anchor_path = Some(track.audio_path.clone());
            drop(s);
            clear_prepared(&state, &engine);
            setup_track_for_playback(
                &track, &w, &state, &engine, &lyrics, &cache, &wf_cache, true,
            );
            prefetch_next_track(&state, &wf_cache);
            // Refresh only the rows whose selection flag flipped, in place:
            // republishing the whole model on every click reset the scroll
            // position and re-rendered thousands of rows (visible shutter).
            crate::library_model::patch_ui_library_selection(&HashSet::from([track
                .audio_path
                .clone()]));
            let changed: Vec<String> = old_selected
                .symmetric_difference(&HashSet::from([track.audio_path.clone()]))
                .cloned()
                .collect();
            crate::library_model::patch_track_rows_in_place(&w, &changed);
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let engine = Arc::clone(audio);
        let lyrics = Arc::clone(lyric_state);
        let cache = Arc::clone(art_loader);
        let wf_cache = Arc::clone(waveform_cache);
        {
            // Recently-played strip cards carry a path, not a filtered
            // row index: resolve the track and play it the same way.
            let weak = window.as_weak();
            let state = Arc::clone(app_state);
            let engine = Arc::clone(audio);
            let lyrics = Arc::clone(lyric_state);
            let cache = Arc::clone(art_loader);
            let wf_cache = Arc::clone(waveform_cache);
            window.on_play_by_path(move |path| {
                let Some(w) = weak.upgrade() else { return };
                let track = {
                    let Ok(s) = state.lock() else { return };
                    s.all_tracks
                        .iter()
                        .find(|t| t.audio_path == path.as_str())
                        .cloned()
                };
                let Some(track) = track else { return };
                clear_prepared(&state, &engine);
                setup_track_for_playback(
                    &track, &w, &state, &engine, &lyrics, &cache, &wf_cache, true,
                );
                prefetch_next_track(&state, &wf_cache);
            });
        }
        window.on_play_track(move |row_idx| {
            let Some(w) = weak.upgrade() else { return };
            let Ok(mut s) = state.lock() else { return };
            let row = row_idx as usize;
            let Some(&track_idx) = s.filtered_tracks.get(row) else {
                return;
            };
            s.current_filtered_row = Some(row);
            let Some(track) = s.all_tracks.get(track_idx).cloned() else {
                return;
            };
            drop(s);
            clear_prepared(&state, &engine);
            setup_track_for_playback(
                &track, &w, &state, &engine, &lyrics, &cache, &wf_cache, true,
            );
            prefetch_next_track(&state, &wf_cache);
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let engine = Arc::clone(audio);
        let lyrics = Arc::clone(lyric_state);
        let cache = Arc::clone(art_loader);
        let wf_cache = Arc::clone(waveform_cache);
        window.on_play_queue_track(move |row_idx| {
            let Some(w) = weak.upgrade() else { return };
            let Ok(mut s) = state.lock() else { return };
            let row = row_idx as usize;
            let Some(&track_idx) = s.filtered_tracks.get(row) else {
                return;
            };
            s.current_filtered_row = Some(row);
            let Some(track) = s.all_tracks.get(track_idx).cloned() else {
                return;
            };
            drop(s);
            clear_prepared(&state, &engine);
            setup_track_for_playback(
                &track, &w, &state, &engine, &lyrics, &cache, &wf_cache, true,
            );
            prefetch_next_track(&state, &wf_cache);
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let engine = Arc::clone(audio);
        let lyrics = Arc::clone(lyric_state);
        let cache = Arc::clone(art_loader);
        let wf_cache = Arc::clone(waveform_cache);
        window.on_play_album_track(move |row_idx| {
            play_detail_row(
                &weak,
                &state,
                &engine,
                &lyrics,
                &cache,
                &wf_cache,
                row_idx,
                DetailSource::Album,
            );
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let engine = Arc::clone(audio);
        let lyrics = Arc::clone(lyric_state);
        let cache = Arc::clone(art_loader);
        let wf_cache = Arc::clone(waveform_cache);
        window.on_play_artist_track(move |row_idx| {
            play_detail_row(
                &weak,
                &state,
                &engine,
                &lyrics,
                &cache,
                &wf_cache,
                row_idx,
                DetailSource::Artist,
            );
        });
    }
}

/// Register Browse-row playback and the three detail "Play All" actions.
/// Play All starts the first detail row through the same path a row click
/// takes, so Next/Previous then walk the detail list.
pub(crate) fn wire_detail_playback(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    audio: &Arc<Mutex<RodioAudioEngine>>,
    lyric_state: &Arc<Mutex<Vec<LrcLine>>>,
    art_loader: &Arc<ArtLoader>,
    waveform_cache: &WaveformCacheMap,
) {
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let engine = Arc::clone(audio);
        let lyrics = Arc::clone(lyric_state);
        let cache = Arc::clone(art_loader);
        let wf_cache = Arc::clone(waveform_cache);
        window.on_play_browse_track(move |row_idx| {
            play_detail_row(
                &weak,
                &state,
                &engine,
                &lyrics,
                &cache,
                &wf_cache,
                row_idx,
                DetailSource::Browse,
            );
        });
    }
    for source in [
        DetailSource::Album,
        DetailSource::Artist,
        DetailSource::Browse,
    ] {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let engine = Arc::clone(audio);
        let lyrics = Arc::clone(lyric_state);
        let cache = Arc::clone(art_loader);
        let wf_cache = Arc::clone(waveform_cache);
        let play_all = move || {
            play_detail_row(
                &weak, &state, &engine, &lyrics, &cache, &wf_cache, 0, source,
            );
        };
        match source {
            DetailSource::Album => window.on_play_all_album_tracks(play_all),
            DetailSource::Artist => window.on_play_all_artist_tracks(play_all),
            DetailSource::Browse => window.on_play_all_browse_tracks(play_all),
        }
    }
}

/// Play/pause toggle shared by the main window and the floating
/// mini-player.
pub(crate) fn toggle_play_pause(window: &MainWindow, engine: &Arc<Mutex<RodioAudioEngine>>) {
    if let Ok(mut eng) = engine.lock() {
        match eng.toggle_pause() {
            Ok(paused) => {
                window.set_is_playing(!paused);
                window.set_playback_icon(if paused { "▶" } else { "⏸" }.into());
                if !paused && window.get_lyrics_lines().row_count() > 0 {
                    window.set_lyrics_visible(true);
                }
            }
            Err(e) => crate::applog_error!("Play/Pause toggle error: {e}"),
        }
    }
}

/// Queue-drawer loudness normalization: the Normalize toggle (per-track
/// gain to −14 LUFS from stored measurements) and Measure (fills missing
/// measurements for queued tracks in the background, then reloads).
pub(crate) fn wire_queue_normalize(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    art_loader: &Arc<ArtLoader>,
) {
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        window.on_toggle_queue_normalize(move || {
            let Some(w) = weak.upgrade() else { return };
            let (enabled, measured, total) = {
                let Ok(mut s) = state.lock() else { return };
                s.queue_normalize = !s.queue_normalize;
                let measured = s
                    .manual_queue
                    .iter()
                    .filter(|p| {
                        s.metadata
                            .get(p.as_str())
                            .and_then(|m| m.loudness_lufs)
                            .is_some()
                    })
                    .count();
                (s.queue_normalize, measured, s.manual_queue.len())
            };
            w.set_queue_normalize_enabled(enabled);
            w.set_queue_normalize_status(
                if enabled {
                    format!(
                        "Queue loudness normalization on: gain to −14 LUFS per track ({measured}/{total} measured — use “Measure queue” for the rest)."
                    )
                    .into()
                } else {
                    "Queue loudness normalization off.".into()
                },
            );
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let cache = Arc::clone(art_loader);
        window.on_measure_queue_loudness(move || {
            let Some(w) = weak.upgrade() else { return };
            let (queue, missing): (Vec<String>, Vec<String>) = {
                let Ok(s) = state.lock() else { return };
                let missing = s
                    .manual_queue
                    .iter()
                    .filter(|p| {
                        s.metadata
                            .get(p.as_str())
                            .and_then(|m| m.loudness_lufs)
                            .is_none()
                    })
                    .cloned()
                    .collect();
                (s.manual_queue.clone(), missing)
            };
            if queue.is_empty() {
                w.set_queue_normalize_status("Queue is empty — nothing to measure.".into());
                return;
            }
            if missing.is_empty() {
                w.set_queue_normalize_status(
                    format!(
                        "All {} queued track(s) already have loudness measurements.",
                        queue.len()
                    )
                    .into(),
                );
                return;
            }
            let total = missing.len();
            w.set_queue_normalize_status(
                format!("Measuring loudness for {total} queued track(s)…").into(),
            );
            let weak_bg = w.as_weak();
            let state_bg = Arc::clone(&state);
            let cache_bg = Arc::clone(&cache);
            std::thread::spawn(move || {
                let mut done = 0usize;
                let mut failed = 0usize;
                if let Ok(db) = crate::open_database() {
                    for path in &missing {
                        match lyrics_core::measure_loudness(std::path::Path::new(path)) {
                            Ok(lufs) => {
                                let _ = db.set_track_loudness(path, lufs);
                                done += 1;
                            }
                            Err(_) => failed += 1,
                        }
                    }
                }
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = weak_bg.upgrade() {
                        crate::load_library_into_ui(&w, &state_bg, &cache_bg);
                        w.set_queue_normalize_status(
                            format!(
                                "Measured {done} queued track(s) loudness{fails}.",
                                fails = if failed > 0 {
                                    format!(" ({failed} failed)")
                                } else {
                                    String::new()
                                }
                            )
                            .into(),
                        );
                    }
                });
            });
        });
    }
}

/// Seek to a 0..1 fraction of the current track, shared by the main
/// window and the floating mini-player's progress bar.
pub(crate) fn seek_to_fraction(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    engine: &Arc<Mutex<RodioAudioEngine>>,
    lyric_state: &Arc<Mutex<Vec<LrcLine>>>,
    fraction: f32,
) {
    if let Ok(mut guard) = app_state.lock() {
        guard.prepared_next_row = None;
    }
    let target_opt = if let Ok(mut eng) = engine.lock() {
        if let Some(dur) = eng.duration_seconds() {
            let target_pos = fraction as f64 * dur;
            let _ = eng.seek(target_pos);
            Some(target_pos)
        } else {
            None
        }
    } else {
        None
    };
    if let Some(target_pos) = target_opt {
        window.set_seek_position(fraction);
        window.set_position_text(format_time(target_pos).into());
        let offset_ms = window.get_lyrics_offset_ms() as i64;
        let effective_pos = (target_pos + (offset_ms as f64 / 1000.0)).max(0.0);
        if let Ok(lines) = lyric_state.lock() {
            let active_idx = find_active_line_index(&lines, effective_pos);
            window.set_active_line_index(active_idx);
            if active_idx >= 0 {
                if let Some(line) = lines.get(active_idx as usize) {
                    if !line.words.is_empty() {
                        let cur_word = find_active_word_index(&line.words, effective_pos);
                        update_ui_words(window, &line.words, cur_word, effective_pos);
                    } else if window.get_active_has_words() {
                        window.set_active_has_words(false);
                    }
                } else if window.get_active_has_words() {
                    window.set_active_has_words(false);
                }
            } else if window.get_active_has_words() {
                window.set_active_has_words(false);
            }
        }
    }
}

pub(crate) fn wire_transport_controls(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    audio: &Arc<Mutex<RodioAudioEngine>>,
    lyric_state: &Arc<Mutex<Vec<LrcLine>>>,
    art_loader: &Arc<ArtLoader>,
    waveform_cache: &WaveformCacheMap,
) {
    {
        let engine = Arc::clone(audio);
        let weak = window.as_weak();
        window.on_play_pause(move || {
            if let Some(w) = weak.upgrade() {
                toggle_play_pause(&w, &engine);
            }
        });
    }
    {
        let engine = Arc::clone(audio);
        let state = Arc::clone(app_state);
        let weak = window.as_weak();
        window.on_stop_playback(move || {
            if let Ok(mut guard) = state.lock() {
                guard.prepared_next_row = None;
            }
            if let Ok(mut eng) = engine.lock() {
                eng.stop();
            }
            if let Some(w) = weak.upgrade() {
                w.set_is_playing(false);
                w.set_playing_path("".into());
                w.set_playback_icon("▶".into());
                w.set_seek_position(0.0);
                w.set_position_text("00:00".into());
                w.set_active_line_index(-1);
                w.set_active_has_words(false);
                w.set_editor_active_line_index(-1);
                w.set_editor_is_playing(false);
            }
        });
    }
    {
        let engine = Arc::clone(audio);
        let lyrics = Arc::clone(lyric_state);
        let state = Arc::clone(app_state);
        let weak = window.as_weak();
        window.on_seek(move |fraction| {
            if let Some(w) = weak.upgrade() {
                seek_to_fraction(&w, &state, &engine, &lyrics, fraction);
            }
        });
    }
    {
        let engine = Arc::clone(audio);
        window.on_rewind(move || {
            if let Ok(mut eng) = engine.lock() {
                if let Some(pos) = eng.position_seconds() {
                    let _ = eng.seek((pos - 10.0).max(0.0));
                }
            }
        });
    }
    {
        let engine = Arc::clone(audio);
        window.on_forward(move || {
            if let Ok(mut eng) = engine.lock() {
                if let Some(pos) = eng.position_seconds() {
                    let target = pos + 10.0;
                    let _ = eng.seek(target);
                }
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let audio_eng = Arc::clone(audio);
        let lyr = Arc::clone(lyric_state);
        let art = Arc::clone(art_loader);
        let wf = Arc::clone(waveform_cache);
        window.on_next_track(move || {
            if let Some(w) = weak.upgrade() {
                play_next_track(&w, &state, &audio_eng, &lyr, &art, &wf, false);
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Arc::clone(app_state);
        let audio_eng = Arc::clone(audio);
        let lyr = Arc::clone(lyric_state);
        let art = Arc::clone(art_loader);
        let wf = Arc::clone(waveform_cache);
        window.on_prev_track(move || {
            if let Some(w) = weak.upgrade() {
                play_prev_track(&w, &state, &audio_eng, &lyr, &art, &wf);
            }
        });
    }
    {
        let engine = Arc::clone(audio);
        let weak = window.as_weak();
        window.on_volume_changed(move |vol| {
            let Some(w) = weak.upgrade() else { return };
            let vol_clamped = vol.clamp(0.0, 1.0);
            w.set_volume(vol_clamped);
            if vol_clamped > 0.001 && w.get_is_muted() {
                w.set_is_muted(false);
            }
            if let Ok(mut eng) = engine.lock() {
                if !w.get_is_muted() {
                    eng.set_volume(vol_clamped);
                }
            }
            if let Ok(mut settings) = lyrics_core::load_settings() {
                settings.volume = vol_clamped;
                settings.muted = w.get_is_muted();
                let _ = lyrics_core::save_settings(&settings);
            }
        });
    }
    {
        let engine = Arc::clone(audio);
        let weak = window.as_weak();
        window.on_toggle_mute(move || {
            let Some(w) = weak.upgrade() else { return };
            let currently_muted = w.get_is_muted();
            let new_muted = !currently_muted;
            w.set_is_muted(new_muted);

            let vol = w.get_volume();
            let effective_vol = if new_muted {
                0.0
            } else if vol <= 0.001 {
                w.set_volume(0.5);
                0.5
            } else {
                vol
            };

            if let Ok(mut eng) = engine.lock() {
                eng.set_volume(effective_vol);
            }

            if let Ok(mut settings) = lyrics_core::load_settings() {
                settings.muted = new_muted;
                settings.volume = w.get_volume();
                let _ = lyrics_core::save_settings(&settings);
            }
        });
    }
}

pub(crate) fn start_playback_timer(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    audio: &Arc<Mutex<RodioAudioEngine>>,
    lyric_state: &Arc<Mutex<Vec<LrcLine>>>,
    art_loader: &Arc<ArtLoader>,
    waveform_cache: &WaveformCacheMap,
) -> Timer {
    let timer_audio = Arc::clone(audio);
    let timer_lyrics = Arc::clone(lyric_state);
    let timer_app_state = Arc::clone(app_state);
    let timer_art_loader = Arc::clone(art_loader);
    let timer_wf_cache = Arc::clone(waveform_cache);
    let timer_window = window.as_weak();
    let mut level = 0.0f32;
    let mut level_path: Option<String> = None;
    // Downsampled waveform bars, recomputed only when the envelope itself
    // changes (the tick used to re-downsample 1,500 buckets 30×/second).
    let mut cached_base_key: usize = 0;
    let mut cached_base: Vec<f32> = Vec::new();
    let mut last_bars: Option<Vec<f32>> = None;
    let default_bars = default_waveform();

    let position_timer = Timer::default();
    position_timer.start(TimerMode::Repeated, Duration::from_millis(33), move || {
        let Some(window) = timer_window.upgrade() else {
            return;
        };

        // Command-line launch request ("Open with … song.mp3"): start the
        // requested track once its launch scan has landed in the library.
        let pending_play = timer_app_state
            .lock()
            .map(|mut state| state.pending_play_path.take())
            .ok()
            .flatten();
        if let Some(wanted) = pending_play {
            let track = {
                let found = timer_app_state.lock().map(|mut state| {
                    let track_idx = state
                        .all_tracks
                        .iter()
                        .position(|track| same_audio_path(&track.audio_path, &wanted));
                    if let Some(idx) = track_idx {
                        if let Some(row) = state
                            .filtered_tracks
                            .iter()
                            .position(|&filtered_idx| filtered_idx == idx)
                        {
                            state.current_filtered_row = Some(row);
                        }
                    }
                    track_idx.and_then(|idx| state.all_tracks.get(idx).cloned())
                });
                found.ok().flatten()
            };
            if let Some(track) = track {
                clear_prepared(&timer_app_state, &timer_audio);
                setup_track_for_playback(
                    &track,
                    &window,
                    &timer_app_state,
                    &timer_audio,
                    &timer_lyrics,
                    &timer_art_loader,
                    &timer_wf_cache,
                    true,
                );
            }
        }

        // Install cold-start results queued by worker threads. Only the
        // current generation counts; stale sinks are dropped (their audio
        // was never started, so dropping them is silent).
        let cold_results: Vec<(u64, Result<ColdStart, String>)> = {
            let mut queue = COLD_RESULTS.lock_ignore_poison();
            std::mem::take(&mut *queue)
        };
        for (gen, result) in cold_results {
            if gen != PLAY_GEN.load(Ordering::Relaxed) {
                continue;
            }
            PLAY_IN_FLIGHT.store(false, Ordering::Relaxed);
            match result {
                Ok(start) => {
                    {
                        let mut eng = timer_audio.lock_ignore_poison();
                        eng.just_adopted = false;
                        eng.stop();
                        eng.live_level = start.live_level;
                        eng.duration = start.duration;
                        eng.sink = Some(start.sink);
                        if let Some(sink) = eng.sink.as_ref() {
                            sink.play();
                        }
                    }
                    SKIP_ATTEMPTS.with(|c| c.set(0));
                    window.set_is_playing(true);
                    window.set_playback_icon("⏸".into());
                    let played_path = window.get_playing_path().to_string();
                    if !played_path.is_empty() {
                        if let Ok(mut state) = timer_app_state.lock() {
                            note_track_played(&mut state, &played_path);
                            crate::library_model::refresh_recent_strip(
                                &window,
                                &state,
                                &timer_art_loader,
                            );
                        }
                        thread::spawn(move || {
                            if let Ok(db) = open_database() {
                                let _ = db.record_play(&played_path);
                            }
                        });
                    }
                }
                Err(e) => {
                    crate::applog_error!("Audio playback error: {e}");
                    window.set_is_playing(false);
                    window.set_playback_icon("▶".into());
                    let attempts = SKIP_ATTEMPTS.with(|c| {
                        let n = c.get() + 1;
                        c.set(n);
                        n
                    });
                    if attempts <= 25 {
                        play_next_track(
                            &window,
                            &timer_app_state,
                            &timer_audio,
                            &timer_lyrics,
                            &timer_art_loader,
                            &timer_wf_cache,
                            true,
                        );
                    } else {
                        window.set_lyrics_action_status(
                            "Playback failed: file missing or undecodable.".into(),
                        );
                        window.set_lyrics_action_is_error(true);
                    }
                }
            }
        }

        let Ok(engine) = timer_audio.lock() else {
            return;
        };
        let mut position_opt = engine.position_seconds();
        let mut duration = engine.duration_seconds().unwrap_or(0.0);
        let mut playing = engine.is_playing();
        let mut current_path = engine.current_path.clone();
        let mut raw_live_level = engine.live_level.get();
        drop(engine);

        // Sleep timer: a timed sleep pauses playback once its deadline
        // passes; an end-of-track sleep suppresses the gapless advance
        // below and stops via the normal finish path.
        let (sleep_expired, sleep_end_of_track) = timer_app_state
            .lock()
            .map(|mut state| {
                let expired = state
                    .sleep_deadline
                    .is_some_and(|deadline| std::time::Instant::now() >= deadline);
                if expired {
                    state.sleep_deadline = None;
                }
                (expired, state.sleep_end_of_track)
            })
            .unwrap_or((false, false));
        if sleep_expired && playing {
            if let Ok(mut eng) = timer_audio.lock() {
                if eng.is_playing() {
                    let _ = eng.toggle_pause();
                }
            }
            window.set_sleep_timer_index(0);
            window.set_sleep_timer_mins(0);
            window.set_sleep_timer_label("Off".into());
            persist_sleep_timer(0);
            playing = false;
        }

        // Gapless preload + crossfade, managed before the UI sync below so
        // an adoption in this tick is reflected in the same frame.
        let fade_secs = window.get_crossfade_secs().max(0.0);
        if let Some(position) = position_opt {
            if playing && duration > 0.0 && !sleep_end_of_track {
                let remaining = duration - position;
                let prep_window = (fade_secs + 2.0).max(7.0);
                if remaining < prep_window as f64 {
                    // Resolve and preload the auto-advance track exactly
                    // once; a failed decode leaves prepared_next_row set
                    // (attempted) and the normal end-of-track path applies.
                    let prepared_path = {
                        let resolved = timer_app_state.lock().map(|mut state| {
                            if state.prepared_next_row.is_none() {
                                // Manual queue peek: preload its head so a
                                // gapless adoption lands on the queued track
                                // (play_next_track pops it). Sentinel row
                                // marks "manual preparation attempted".
                                if let Some(manual) = state.manual_queue.first().cloned() {
                                    state.prepared_next_row = Some(usize::MAX);
                                    return Some(manual);
                                }
                                let row = next_queue_index(
                                    state.current_filtered_row,
                                    state.filtered_tracks.len(),
                                    window.get_repeat_mode(),
                                    window.get_shuffle_enabled(),
                                    true,
                                    shuffle_seed(),
                                );
                                state.prepared_next_row = row;
                                row.and_then(|row| {
                                    state
                                        .filtered_tracks
                                        .get(row)
                                        .and_then(|&idx| state.all_tracks.get(idx))
                                        .map(|track| track.audio_path.clone())
                                })
                            } else {
                                None
                            }
                        });
                        resolved.ok().flatten()
                    };
                    if let Some(path) = prepared_path {
                        if audio_file_exists(&path) {
                            if let Ok(mut eng) = timer_audio.lock() {
                                eng.prepare_next(&path, fade_secs);
                            }
                        } else if let Ok(mut s) = timer_app_state.lock() {
                            s.prepared_next_row = None;
                        }
                    }
                }

                let mut adopted_now = false;
                if let Ok(mut eng) = timer_audio.lock() {
                    adopted_now = eng.update_fade(fade_secs);
                    if fade_secs > 0.0 && remaining <= fade_secs as f64 {
                        eng.begin_crossfade();
                    } else if fade_secs <= 0.0 && remaining <= 0.08 {
                        adopted_now |= eng.adopt_next();
                    }
                }
                if adopted_now {
                    // The audio already switched; move the UI (title,
                    // lyrics, cover) to the prepared track. setup_track's
                    // play() short-circuits on the just-adopted sink.
                    play_next_track(
                        &window,
                        &timer_app_state,
                        &timer_audio,
                        &timer_lyrics,
                        &timer_art_loader,
                        &timer_wf_cache,
                        true,
                    );
                    if let Ok(engine) = timer_audio.lock() {
                        position_opt = engine.position_seconds();
                        duration = engine.duration_seconds().unwrap_or(0.0);
                        playing = engine.is_playing();
                        current_path = engine.current_path.clone();
                        raw_live_level = engine.live_level.get();
                    }
                }
            }
        }

        // Publish the player bar to the desktop media widget even when no track
        // is loaded yet: `PlaybackStatus = Stopped` is what removes the app from
        // the media list after the last track is unloaded.
        let Some(position) = position_opt else {
            crate::media_keys::sync_playback_state(&window);
            // No sink while the player believes a track is playing: the
            // cold start failed (or the file vanished) and its completion
            // never advanced. Recover here instead of stalling forever on
            // the dead track — but never while a cold start is in flight.
            if !PLAY_IN_FLIGHT.load(Ordering::Relaxed) {
                let was_playing = timer_app_state
                    .lock()
                    .map(|mut s| {
                        let was = s.was_playing;
                        s.was_playing = false;
                        was
                    })
                    .unwrap_or(false);
                if was_playing {
                    play_next_track(
                        &window,
                        &timer_app_state,
                        &timer_audio,
                        &timer_lyrics,
                        &timer_art_loader,
                        &timer_wf_cache,
                        true,
                    );
                }
            }
            return;
        };

        let progress = if duration > 0.0 {
            (position / duration).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };

        let position_text = format_time(position);
        if window.get_position_text().as_str() != position_text.as_str() {
            window.set_position_text(position_text.into());
        }
        let duration_text = format_time(duration);
        if window.get_duration_text().as_str() != duration_text.as_str() {
            window.set_duration_text(duration_text.into());
        }
        if window.get_is_playing() != playing {
            window.set_is_playing(playing);
            window.set_playback_icon(if playing { "⏸" } else { "▶" }.into());
        }
        if (window.get_seek_position() - progress).abs() > 0.0005 {
            window.set_seek_position(progress);
        }

        // Keep the desktop media widget and media-key router in step with the
        // player bar. It only talks to the session bus when something changed.
        crate::media_keys::sync_playback_state(&window);
        // Floating mini-player mirrors the same state (no-op while hidden).
        crate::mini_player::sync_mini_player(&window);
        // Tray menu/tooltip and minimize-to-tray follow the same tick.
        crate::tray::sync_tray(&window);

        let envelope = current_path.as_ref().and_then(|path| {
            let cache = timer_wf_cache.lock().ok()?;
            cache.get(path).cloned()
        });
        let (base_key, env_slice): (usize, &[f32]) = match &envelope {
            Some(arc) => (Arc::as_ptr(arc) as usize, arc.as_slice()),
            None => (0, default_bars.as_slice()),
        };
        if base_key != cached_base_key {
            cached_base = envelope_bars(env_slice, WAVEFORM_BARS);
            cached_base_key = base_key;
            last_bars = None;
        }
        if level_path.as_deref() != current_path.as_deref() {
            level_path = current_path.clone();
            level = 0.0;
        }
        let target = if playing { raw_live_level } else { 0.0 };
        let rate = if target > level { 0.7 } else { 0.2 };
        level += (target - level) * rate;
        let bars = reactive_bars_from_base(&cached_base, progress, level, playing);
        // Paused with the level settled: the bars no longer change, so skip
        // the model writes instead of churning 144 rows at 30 fps.
        if playing || level >= 0.01 || last_bars.as_deref() != Some(bars.as_slice()) {
            set_waveform_bars(&window, &bars);
            last_bars = Some(bars);
        }

        if let Ok(lines) = timer_lyrics.lock() {
            sync_lyrics_to_position(&window, &lines, position);
        }

        let mut sleep_stop_at_end = false;
        let should_advance = {
            if let Ok(mut s) = timer_app_state.lock() {
                let finished = s.was_playing
                    && !playing
                    && (duration > 0.0 && position >= duration - 1.2 || position < 0.05);
                if finished && s.sleep_end_of_track {
                    s.sleep_end_of_track = false;
                    s.sleep_deadline = None;
                    sleep_stop_at_end = true;
                }
                s.was_playing = playing;
                finished
            } else {
                false
            }
        };

        if sleep_stop_at_end {
            window.set_sleep_timer_index(0);
            window.set_sleep_timer_mins(0);
            window.set_sleep_timer_label("Off".into());
            persist_sleep_timer(0);
        } else if should_advance {
            play_next_track(
                &window,
                &timer_app_state,
                &timer_audio,
                &timer_lyrics,
                &timer_art_loader,
                &timer_wf_cache,
                true,
            );
        }
    });

    position_timer
}

pub(crate) fn wire_playback(
    window: &MainWindow,
    app_state: &Arc<Mutex<AppState>>,
    audio: &Arc<Mutex<RodioAudioEngine>>,
    lyric_state: &Arc<Mutex<Vec<LrcLine>>>,
    art_loader: &Arc<ArtLoader>,
    waveform_cache: &WaveformCacheMap,
) -> Timer {
    wire_playback_modes(window);
    wire_speed_and_crossfade(window, app_state, audio);
    wire_track_triggers(
        window,
        app_state,
        audio,
        lyric_state,
        art_loader,
        waveform_cache,
    );
    wire_transport_controls(
        window,
        app_state,
        audio,
        lyric_state,
        art_loader,
        waveform_cache,
    );
    wire_detail_playback(
        window,
        app_state,
        audio,
        lyric_state,
        art_loader,
        waveform_cache,
    );
    wire_queue_normalize(window, app_state, art_loader);
    start_playback_timer(
        window,
        app_state,
        audio,
        lyric_state,
        art_loader,
        waveform_cache,
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn the_waveform_model_holds_exactly_the_bars_that_are_drawn() {
        let wf = default_waveform();
        assert_eq!(wf.len(), WAVEFORM_BARS);
        for &bar in &wf {
            assert!((0.12..=1.0).contains(&bar), "bar out of range: {bar}");
        }
    }

    #[test]
    fn envelope_bars_preserves_dynamics_without_losing_transients() {
        let envelope = [0.1, 0.2, 0.3, 0.9, 0.4, 0.5, 0.6, 0.7];
        let bars = envelope_bars(&envelope, 2);
        assert!((bars[0] - 0.55875).abs() < 1e-6);
        assert!((bars[1] - 0.6025).abs() < 1e-6);
        for (actual, expected) in envelope_bars(&envelope, 8).iter().zip(envelope) {
            assert!((actual - expected).abs() < 1e-6);
        }
        assert!(envelope_bars(&envelope, 0).is_empty());
        assert_eq!(envelope_bars(&[], WAVEFORM_BARS).len(), WAVEFORM_BARS);
    }

    #[test]
    fn only_a_playing_waveform_rides_the_live_level() {
        let envelope = vec![0.2f32; 100];

        let paused = reactive_bars(&envelope, 0.5, 1.0, false);
        assert!(paused.iter().all(|bar| (*bar - 0.2).abs() < 1e-6));

        let playing = reactive_bars(&envelope, 0.5, 1.0, true);
        let tallest = playing.iter().copied().fold(0.0f32, f32::max);
        assert!(
            tallest > 0.28 && tallest < 0.33,
            "the bars at the playhead should be boosted by the live level, got {tallest}"
        );
        assert!((playing[0] - 0.2).abs() < 1e-6);
    }

    #[test]
    fn next_honours_repeat_off_all_and_one() {
        // Repeat off stops on a natural track end, but an explicit Next wraps.
        assert_eq!(next_queue_index(Some(2), 3, 0, false, true, 0), None);
        assert_eq!(next_queue_index(Some(2), 3, 0, false, false, 0), Some(0));

        // Repeat all wraps on both paths.
        assert_eq!(next_queue_index(Some(2), 3, 1, false, true, 0), Some(0));
        assert_eq!(next_queue_index(Some(2), 3, 1, false, false, 0), Some(0));

        // Repeat one replays the same row only on auto-advance; Next still moves.
        assert_eq!(next_queue_index(Some(2), 3, 2, false, true, 0), Some(2));
        assert_eq!(next_queue_index(Some(2), 3, 2, false, false, 0), Some(0));

        // Ordinary mid-queue advance is unaffected by mode.
        assert_eq!(next_queue_index(Some(0), 3, 0, false, true, 0), Some(1));

        // Empty queue and missing current row are handled cleanly.
        assert_eq!(next_queue_index(None, 0, 0, false, true, 0), None);
        assert_eq!(next_queue_index(None, 3, 0, false, true, 0), Some(0));
    }

    #[test]
    fn prev_honours_repeat_off_all_and_one() {
        assert_eq!(prev_queue_index(Some(0), 3, 0, false, true, 0), None);
        assert_eq!(prev_queue_index(Some(0), 3, 0, false, false, 0), Some(2));
        assert_eq!(prev_queue_index(Some(0), 3, 1, false, true, 0), Some(2));
        assert_eq!(prev_queue_index(Some(0), 3, 1, false, false, 0), Some(2));
        assert_eq!(prev_queue_index(Some(0), 3, 2, false, true, 0), Some(0));
        assert_eq!(prev_queue_index(Some(1), 3, 2, false, false, 0), Some(0));
        assert_eq!(prev_queue_index(Some(1), 3, 0, false, true, 0), Some(0));
        assert_eq!(prev_queue_index(None, 0, 0, false, true, 0), None);
    }

    #[test]
    fn crossfade_gains_are_equal_power_and_bounded() {
        assert_eq!(fade_gains(0.0), (1.0, 0.0));
        let (out, into) = fade_gains(1.0);
        assert!(out.abs() < 1e-6 && (into - 1.0).abs() < 1e-6);
        // Equal power: out² + in² stays 1 across the whole fade.
        for step in 0..=10 {
            let p = step as f32 / 10.0;
            let (out, into) = fade_gains(p);
            assert!((out * out + into * into - 1.0).abs() < 1e-5, "p={p}");
        }
        // Out-of-range progress clamps instead of inverting a gain.
        assert_eq!(fade_gains(-1.0), (1.0, 0.0));
        let (out, into) = fade_gains(2.0);
        assert!(out.abs() < 1e-6 && (into - 1.0).abs() < 1e-6);
    }

    #[test]
    fn speed_and_crossfade_steps_label_and_match() {
        assert_eq!(speed_label(1.0), "1×");
        assert_eq!(speed_label(0.5), "0.5×");
        assert_eq!(speed_label(0.75), "0.75×");
        assert_eq!(speed_label(2.0), "2×");
        assert_eq!(crossfade_label(0.0), "0s");
        assert_eq!(crossfade_label(3.0), "3s");

        assert_eq!(nearest_step_index(&SPEED_STEPS, 1.0), 2);
        assert_eq!(nearest_step_index(&SPEED_STEPS, 1.1), 2);
        assert_eq!(nearest_step_index(&SPEED_STEPS, 1.3), 3);
        assert_eq!(nearest_step_index(&CROSSFADE_STEPS, 0.0), 0);
        assert_eq!(nearest_step_index(&CROSSFADE_STEPS, 4.0), 3);
        assert_eq!(nearest_step_index(&CROSSFADE_STEPS, 99.0), 5);
    }

    #[test]
    fn shuffle_never_picks_the_playing_row() {
        let len = 7;
        for current in 0..len {
            for seed in 0..64 {
                let next = next_queue_index(Some(current), len, 0, true, true, seed)
                    .expect("shuffle over a non-empty queue always advances");
                assert_ne!(next, current);
                assert!(next < len);

                let prev = prev_queue_index(Some(current), len, 1, true, false, seed)
                    .expect("shuffle over a non-empty queue always moves");
                assert_ne!(prev, current);
                assert!(prev < len);
            }
        }
    }

    #[test]
    fn shuffle_is_deterministic_for_the_same_seed() {
        let first = next_queue_index(Some(2), 9, 1, true, false, 42);
        let second = next_queue_index(Some(2), 9, 1, true, false, 42);
        assert_eq!(first, second);
        assert_ne!(first, Some(2));
    }
}
