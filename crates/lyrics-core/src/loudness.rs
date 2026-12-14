//! Integrated loudness measurement (BS.1770-style) for ReplayGain.
//!
//! Decodes a file with Symphonia, applies the standard K-weighting filter
//! pair (a high shelf + high-pass biquad, coefficients derived per sample
//! rate with the RBJ formulas), then computes gated integrated loudness
//! over 400 ms blocks with 100 ms hop (absolute gate −70 LUFS, relative
//! gate −10 LU). Channel weights are 1.0 (music is overwhelmingly stereo;
//! surround weighting would change little and complicate the streaming
//! block accounting).

use std::fs::File;
use std::path::PathBuf;
use std::path::Path;

use symphonia::core::audio::{AudioBufferRef, SampleBuffer};
use symphonia::core::codecs::{DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

#[derive(Clone, Copy)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    x1: f64,
    x2: f64,
    y1: f64,
    y2: f64,
}

impl Biquad {
    fn new(b0: f64, b1: f64, b2: f64, a1: f64, a2: f64) -> Self {
        Self {
            b0,
            b1,
            b2,
            a1,
            a2,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }

    fn process(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.b1 * self.x1 + self.b2 * self.x2
            - self.a1 * self.y1
            - self.a2 * self.y2;
        self.x2 = self.x1;
        self.x1 = x;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

/// BS.1770 stage-1 high shelf: +4 dB above ~1.68 kHz, Q = 0.7071.
fn shelf_coeffs(sample_rate: f64) -> (f64, f64, f64, f64, f64) {
    let gain_db = 4.0;
    let frequency = 1681.97486326372;
    let q = 0.7071752369554196;
    let a_amp = 10f64.powf(gain_db / 40.0);
    let w0 = 2.0 * std::f64::consts::PI * frequency / sample_rate;
    let cos_w0 = w0.cos();
    let alpha = w0.sin() / (2.0 * q);
    let sqrt_a = a_amp.sqrt();
    let b0 = a_amp * ((a_amp + 1.0) + (a_amp - 1.0) * cos_w0 + 2.0 * sqrt_a * alpha);
    let b1 = -2.0 * a_amp * ((a_amp - 1.0) + (a_amp + 1.0) * cos_w0);
    let b2 = a_amp * ((a_amp + 1.0) + (a_amp - 1.0) * cos_w0 - 2.0 * sqrt_a * alpha);
    let a0 = (a_amp + 1.0) - (a_amp - 1.0) * cos_w0 + 2.0 * sqrt_a * alpha;
    let a1 = 2.0 * ((a_amp - 1.0) - (a_amp + 1.0) * cos_w0);
    let a2 = (a_amp + 1.0) - (a_amp - 1.0) * cos_w0 - 2.0 * sqrt_a * alpha;
    (b0 / a0, b1 / a0, b2 / a0, a1 / a0, a2 / a0)
}

/// BS.1770 stage-2 high pass: −3 dB at ~38 Hz, Q = 0.5.
fn highpass_coeffs(sample_rate: f64) -> (f64, f64, f64, f64, f64) {
    let frequency = 38.13547087602444;
    let q = 0.5003270373238773;
    let w0 = 2.0 * std::f64::consts::PI * frequency / sample_rate;
    let cos_w0 = w0.cos();
    let alpha = w0.sin() / (2.0 * q);
    let b0 = (1.0 + cos_w0) / 2.0;
    let b1 = -(1.0 + cos_w0);
    let b2 = (1.0 + cos_w0) / 2.0;
    let a0 = 1.0 + alpha;
    let a1 = -2.0 * cos_w0;
    let a2 = 1.0 - alpha;
    (b0 / a0, b1 / a0, b2 / a0, a1 / a0, a2 / a0)
}

fn loudness_from_mean_square(mean_square_sum: f64) -> f64 {
    if mean_square_sum <= 0.0 {
        f64::NEG_INFINITY
    } else {
        -0.691 + 10.0 * mean_square_sum.log10()
    }
}

/// Integrated loudness plus the highest decoded sample peak for one file
/// (or one album's worth of files). The peak is the sample peak of the
/// decoded signal, not an oversampled true peak.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoudnessMeasurement {
    pub integrated_lufs: f64,
    pub peak_linear: f64,
}

impl LoudnessMeasurement {
    pub fn peak_dbfs(&self) -> f64 {
        if self.peak_linear > 0.0 {
            20.0 * self.peak_linear.log10()
        } else {
            f64::NEG_INFINITY
        }
    }
}

/// Measure integrated loudness in LUFS for one audio file.
pub fn measure_loudness(path: &Path) -> Result<f64, String> {
    measure_loudness_detailed(path).map(|measurement| measurement.integrated_lufs)
}

/// Measure loudness and sample peak for one audio file.
pub fn measure_loudness_detailed(path: &Path) -> Result<LoudnessMeasurement, String> {
    measure_album_loudness(&[path.to_path_buf()])
}

/// Measure one album: BS.1770 gating runs over the combined 400 ms blocks
/// of every file (the ReplayGain album-gain definition), and the peak is
/// the highest sample peak across the album.
pub fn measure_album_loudness(paths: &[PathBuf]) -> Result<LoudnessMeasurement, String> {
    if paths.is_empty() {
        return Err("no audio files to measure".to_string());
    }
    let mut blocks: Vec<f64> = Vec::new();
    let mut peak = 0.0f64;
    for path in paths {
        let (mut file_blocks, file_peak) = measure_blocks(path)?;
        blocks.append(&mut file_blocks);
        peak = peak.max(file_peak);
    }
    Ok(LoudnessMeasurement {
        integrated_lufs: integrated_from_blocks(&blocks)?,
        peak_linear: peak,
    })
}

fn integrated_from_blocks(block_mean_squares: &[f64]) -> Result<f64, String> {
    if block_mean_squares.is_empty() {
        return Err("audio too short or silent to measure".to_string());
    }
    let absolute: Vec<f64> = block_mean_squares
        .iter()
        .copied()
        .filter(|z| loudness_from_mean_square(*z) > -70.0)
        .collect();
    if absolute.is_empty() {
        return Err("audio is silent".to_string());
    }
    let ungated_mean = absolute.iter().sum::<f64>() / absolute.len() as f64;
    let ungated = loudness_from_mean_square(ungated_mean);
    let relative_threshold = ungated - 10.0;
    let gated: Vec<f64> = absolute
        .iter()
        .copied()
        .filter(|z| loudness_from_mean_square(*z) > relative_threshold)
        .collect();
    if gated.is_empty() {
        return Err("audio is silent".to_string());
    }
    let mean = gated.iter().sum::<f64>() / gated.len() as f64;
    Ok(loudness_from_mean_square(mean))
}

/// Decode one file into gated block mean-squares plus its sample peak —
/// the shared core of the single-file and album measurements above.
fn measure_blocks(path: &Path) -> Result<(Vec<f64>, f64), String> {
    let file = File::open(path).map_err(|e| format!("could not open {}: {e}", path.display()))?;
    let mss = symphonia::core::io::MediaSourceStream::new(Box::new(file), Default::default());
    let mut probe_result = symphonia::default::get_probe().format(
        &Hint::new(),
        mss,
        &FormatOptions::default(),
        &MetadataOptions::default(),
    );
    let format: &mut dyn FormatReader = &mut *probe_result
        .as_mut()
        .map_err(|e| format!("could not probe {}: {e}", path.display()))?
        .format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or_else(|| "no audio track".to_string())?;
    let track_id = track.id;
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| format!("could not create decoder: {e}"))?;

    // Streaming block accounting: per-channel K-weighted windows of 400 ms,
    // evaluated every 100 ms of new samples.
    let mut filters: Vec<(Biquad, Biquad)> = Vec::new();
    let mut windows: Vec<Vec<f32>> = Vec::new();
    let mut block_len: usize = 0;
    let mut hop_len: usize = 0;
    let mut since_hop: usize = 0;
    let mut block_mean_squares: Vec<f64> = Vec::new();
    let mut peak_linear = 0.0f64;

    loop {
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(SymphoniaError::IoError(_)) => break,
            Err(SymphoniaError::ResetRequired) => break,
            Err(error) => return Err(format!("read error: {error}")),
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(decoded) => decoded,
            Err(_) => continue,
        };
        let spec = *decoded.spec();
        let channels = spec.channels.count().max(1);
        if filters.len() != channels || block_len == 0 {
            let rate = spec.rate as f64;
            let (sb0, sb1, sb2, sa1, sa2) = shelf_coeffs(rate);
            let (hb0, hb1, hb2, ha1, ha2) = highpass_coeffs(rate);
            filters = (0..channels)
                .map(|_| {
                    (
                        Biquad::new(sb0, sb1, sb2, sa1, sa2),
                        Biquad::new(hb0, hb1, hb2, ha1, ha2),
                    )
                })
                .collect();
            windows = vec![Vec::new(); channels];
            block_len = ((spec.rate as f64 * 0.400).round() as usize).max(1);
            hop_len = ((spec.rate as f64 * 0.100).round() as usize).max(1);
            since_hop = 0;
        }
        let mut sample_buf = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
        sample_buf.copy_interleaved_ref(decoded.clone());
        let samples = sample_buf.samples();
        for frame in samples.chunks_exact(channels) {
            for (channel, sample) in frame.iter().enumerate() {
                peak_linear = peak_linear.max((*sample as f64).abs());
                let (shelf, highpass) = &mut filters[channel];
                let filtered = highpass.process(shelf.process(*sample as f64));
                windows[channel].push(filtered as f32);
            }
            since_hop += 1;
            if windows[0].len() >= block_len && since_hop >= hop_len {
                let mut combined = 0.0f64;
                for window in &windows {
                    let mean_square: f64 = window
                        .iter()
                        .map(|s| (*s as f64) * (*s as f64))
                        .sum::<f64>()
                        / window.len() as f64;
                    combined += mean_square;
                }
                block_mean_squares.push(combined);
                for window in &mut windows {
                    window.drain(..hop_len.min(window.len()));
                }
                since_hop = 0;
            }
        }
        let _: AudioBufferRef = decoded;
    }

    Ok((block_mean_squares, peak_linear))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn biquad_coeffs_are_sane() {
        let (b0, b1, b2, a1, a2) = shelf_coeffs(48000.0);
        assert!(b0 > 0.0 && a1 < 0.0);
        let (hb0, hb1, hb2, ha1, ha2) = highpass_coeffs(48000.0);
        assert!(hb0 > 0.0 && ha1 < 0.0);
        let _ = (b1, b2, a2, hb1, hb2, ha1, ha2);
        // Silence measures -inf, not NaN.
        assert_eq!(loudness_from_mean_square(0.0), f64::NEG_INFINITY);
        assert!((loudness_from_mean_square(1.0) + 0.691).abs() < 1e-9);
    }
}
