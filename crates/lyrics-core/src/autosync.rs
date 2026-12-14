//! Guided auto-sync for plain lyrics.
//!
//! The strongest signal available without a speech model is an existing
//! timed copy of (usually) the same words: a provider candidate for a
//! different release, or the `.lrc` sitting next to another copy of the
//! song. [`auto_sync_plain_lyrics`] aligns the plain lines to that
//! reference monotonically, transfers its timestamps (with an optional
//! duration-based tempo scale and a manual offset), and interpolates the
//! lines the matcher could not pair between their timed neighbours.
//! [`fit_affine_transfer`] fits the scale/offset from a few hand-checked
//! anchor correspondences when the reference is a different performance.

use crate::lrc::{parse_lines, LrcLine, LrcMetadata};

/// Plain lyric lines from raw text: timestamp/metadata tags stripped,
/// blank lines dropped. Synced input also works: every line contributes
/// its text (timed or not), with enhanced `<mm:ss.xx>` word tags removed.
pub fn plain_lines_from_text(text: &str) -> Vec<String> {
    text.lines()
        .map(|raw| {
            let mut line = raw.trim();
            // Strip leading [tag] groups (timestamps and metadata alike).
            while line.starts_with('[') {
                match line.find(']') {
                    Some(close) => line = line[close + 1..].trim_start(),
                    None => break,
                }
            }
            // Strip enhanced-LRC word timestamps <mm:ss.xx> anywhere.
            let mut cleaned = String::with_capacity(line.len());
            let mut rest = line;
            while let Some(open) = rest.find('<') {
                cleaned.push_str(&rest[..open]);
                let after = &rest[open + 1..];
                match after.find('>') {
                    Some(close)
                        if crate::lrc::parse_timestamps(&format!("[{}]", &after[..close]))
                            .len()
                            == 1 =>
                    {
                        rest = &after[close + 1..];
                    }
                    _ => {
                        cleaned.push('<');
                        rest = after;
                    }
                }
            }
            cleaned.push_str(rest);
            cleaned.trim().to_string()
        })
        .filter(|line| !line.is_empty())
        .collect()
}

fn line_similarity(left: &str, right: &str) -> f64 {
    let a = crate::download::normalize_lyric_line(left);
    let b = crate::download::normalize_lyric_line(right);
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    if a == b {
        return 1.0;
    }
    crate::matching::similarity(left, right)
}

/// Monotonic greedy alignment of plain lines to reference lines. Returns
/// `(plain_index, reference_index, similarity)` triples in order. The
/// forward cursor tolerates insertions/deletions (extra choruses, tags)
/// while repeated short lines stay anchored to their first plausible
/// occurrence after the previous match.
pub fn align_plain_lines(plain: &[String], reference: &[LrcLine]) -> Vec<(usize, usize, f64)> {
    let mut matches: Vec<(usize, usize, f64)> = Vec::new();
    let mut cursor = 0usize;
    for (plain_index, line) in plain.iter().enumerate() {
        let window_end = (cursor + 16).min(reference.len());
        let window = reference.iter().enumerate().take(window_end).skip(cursor);
        // Exact (normalized) matches win outright — short lines that
        // merely rhyme ("second line" / "third line") must not steal a
        // later line's timestamp on fuzzy score alone.
        let exact = window.clone().find(|(_, reference_line)| {
            let a = crate::download::normalize_lyric_line(line);
            let b = crate::download::normalize_lyric_line(&reference_line.text);
            !a.is_empty() && a == b
        });
        let chosen = if let Some((ref_index, _)) = exact {
            Some((ref_index, 1.0))
        } else {
            let mut best: Option<(usize, f64)> = None;
            for (ref_index, reference_line) in window {
                let score = line_similarity(line, &reference_line.text);
                if best
                    .map(|(_, best_score)| score > best_score)
                    .unwrap_or(true)
                {
                    best = Some((ref_index, score));
                }
            }
            best.filter(|(_, score)| *score >= 0.90)
        };
        if let Some((ref_index, score)) = chosen {
            matches.push((plain_index, ref_index, score));
            cursor = ref_index + 1;
        }
    }
    matches
}

/// Least-squares fit of `target = scale * reference + offset` from anchor
/// correspondences. Falls back to identity for degenerate input and
/// clamps the scale to a musically plausible tempo range.
pub fn fit_affine_transfer(anchors: &[(f64, f64)]) -> (f64, f64) {
    if anchors.len() < 2 {
        return (1.0, 0.0);
    }
    let n = anchors.len() as f64;
    let mean_x = anchors.iter().map(|(x, _)| *x).sum::<f64>() / n;
    let mean_y = anchors.iter().map(|(_, y)| *y).sum::<f64>() / n;
    let mut num = 0.0f64;
    let mut den = 0.0f64;
    for (x, y) in anchors {
        num += (x - mean_x) * (y - mean_y);
        den += (x - mean_x) * (x - mean_x);
    }
    if den <= f64::EPSILON {
        return (1.0, mean_y - mean_x);
    }
    let scale = (num / den).clamp(0.80, 1.25);
    let offset = mean_y - scale * mean_x;
    (scale, offset)
}

#[derive(Debug, Clone, PartialEq)]
pub struct AutoSyncResult {
    pub lines: Vec<LrcLine>,
    pub matched: usize,
    pub total: usize,
    pub scale: f64,
    pub offset_seconds: f64,
    /// 0.0..=1.0 blend of match coverage and alignment similarity.
    pub confidence: f64,
    pub lrc_text: String,
}

fn format_timestamp(seconds: f64) -> String {
    let total_ms = (seconds.max(0.0) * 1000.0).round() as u64;
    let minutes = total_ms / 60_000;
    let secs = (total_ms % 60_000) / 1000;
    let centis = (total_ms % 1000) / 10;
    format!("{minutes:02}:{secs:02}.{centis:02}")
}

/// Render timed lines as standard LRC text (sorted, non-decreasing,
/// centisecond timestamps; word timings are dropped by design).
pub fn render_synced_lrc(metadata: &LrcMetadata, lines: &[LrcLine]) -> String {
    let mut sorted: Vec<&LrcLine> = lines.iter().collect();
    sorted.sort_by(|a, b| {
        a.timestamp_seconds
            .partial_cmp(&b.timestamp_seconds)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut out = String::new();
    if let Some(title) = &metadata.title {
        if !title.trim().is_empty() {
            out.push_str(&format!("[ti:{title}]\n"));
        }
    }
    if let Some(artist) = &metadata.artist {
        if !artist.trim().is_empty() {
            out.push_str(&format!("[ar:{artist}]\n"));
        }
    }
    if let Some(album) = &metadata.album {
        if !album.trim().is_empty() {
            out.push_str(&format!("[al:{album}]\n"));
        }
    }
    let mut previous = -1.0f64;
    for line in sorted {
        let mut timestamp = line.timestamp_seconds.max(0.0);
        if timestamp <= previous {
            timestamp = previous + 0.01;
        }
        previous = timestamp;
        out.push_str(&format!("[{}]{}\n", format_timestamp(timestamp), line.text));
    }
    out
}

fn interpolate_times(total: usize, anchors: &[(usize, f64)]) -> Vec<f64> {
    let mut times = vec![0.0f64; total];
    if anchors.is_empty() {
        return times
            .iter_mut()
            .enumerate()
            .map(|(index, slot)| {
                *slot = index as f64 * 3.0;
                *slot
            })
            .collect();
    }
    let default_gap = if anchors.len() > 1 {
        let (first_index, first_time) = anchors[0];
        let (last_index, last_time) = anchors[anchors.len() - 1];
        if last_index > first_index {
            ((last_time - first_time) / (last_index - first_index) as f64).clamp(0.5, 15.0)
        } else {
            3.0
        }
    } else {
        3.0
    };
    let (first_index, first_time) = anchors[0];
    for (index, slot) in times.iter_mut().enumerate() {
        if index <= first_index {
            *slot = (first_time - (first_index - index) as f64 * default_gap).max(0.0);
            continue;
        }
        let mut assigned = false;
        for window in anchors.windows(2) {
            let (lo_index, lo_time) = window[0];
            let (hi_index, hi_time) = window[1];
            if index >= lo_index && index <= hi_index {
                let fraction = if hi_index > lo_index {
                    (index - lo_index) as f64 / (hi_index - lo_index) as f64
                } else {
                    0.0
                };
                *slot = lo_time + fraction * (hi_time - lo_time);
                assigned = true;
                break;
            }
        }
        if !assigned {
            let (last_index, last_time) = anchors[anchors.len() - 1];
            *slot = last_time + (index - last_index) as f64 * default_gap;
        }
    }
    times
}

/// Transfer reference timings onto plain lines. `target_duration_secs`,
/// when given and within a plausible ratio of the reference's last
/// timestamp, scales the reference tempo to this recording;
/// `offset_seconds` shifts everything afterwards.
pub fn auto_sync_lines(
    plain: &[String],
    reference: &[LrcLine],
    metadata: &LrcMetadata,
    target_duration_secs: Option<f64>,
    offset_seconds: f64,
) -> AutoSyncResult {
    let matches = align_plain_lines(plain, reference);
    let scale = match target_duration_secs {
        Some(target) if target > 0.0 => match reference.last() {
            Some(last) if last.timestamp_seconds > 1.0 => {
                (target / last.timestamp_seconds).clamp(0.80, 1.25)
            }
            _ => 1.0,
        },
        _ => 1.0,
    };
    let anchors: Vec<(usize, f64)> = matches
        .iter()
        .map(|(plain_index, ref_index, _)| {
            (
                *plain_index,
                reference[*ref_index].timestamp_seconds * scale + offset_seconds,
            )
        })
        .collect();
    let times = interpolate_times(plain.len(), &anchors);
    let lines: Vec<LrcLine> = plain
        .iter()
        .cloned()
        .zip(times)
        .map(|(text, timestamp_seconds)| LrcLine {
            timestamp_seconds: timestamp_seconds.max(0.0),
            text,
            words: Vec::new(),
        })
        .collect();
    let coverage = if plain.is_empty() {
        0.0
    } else {
        matches.len() as f64 / plain.len() as f64
    };
    let similarity = if matches.is_empty() {
        0.0
    } else {
        matches.iter().map(|(_, _, score)| *score).sum::<f64>() / matches.len() as f64
    };
    let confidence = (coverage * 0.7 + similarity * 0.3).clamp(0.0, 1.0);
    let lrc_text = render_synced_lrc(metadata, &lines);
    AutoSyncResult {
        lines,
        matched: matches.len(),
        total: plain.len(),
        scale,
        offset_seconds,
        confidence,
        lrc_text,
    }
}

/// Auto-sync plain lyrics text using a timed reference text. Fails when
/// either side has no usable lines.
pub fn auto_sync_plain_lyrics(
    plain_text: &str,
    reference_text: &str,
    target_duration_secs: Option<f64>,
    offset_seconds: f64,
) -> Result<AutoSyncResult, String> {
    let plain = plain_lines_from_text(plain_text);
    if plain.is_empty() {
        return Err("no lyric lines found in the plain text".to_string());
    }
    let reference = parse_lines(reference_text);
    if reference.len() < 3 {
        return Err("the reference lyrics have too few timestamps to transfer".to_string());
    }
    let metadata = crate::lrc::parse_metadata(plain_text);
    Ok(auto_sync_lines(
        &plain,
        &reference,
        &metadata,
        target_duration_secs,
        offset_seconds,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transfers_timestamps_and_interpolates_missing_lines() {
        let plain = "[ti:Song]\nFirst line\nSecond line\nThird line\nFourth line\n";
        let reference = "[00:10.00]First line\n[00:20.00]Third line\n[00:30.00]Fourth line\n";
        let result = auto_sync_plain_lyrics(plain, reference, None, 0.0).expect("autosync");
        assert_eq!(result.matched, 3);
        assert_eq!(result.total, 4);
        assert!((result.lines[0].timestamp_seconds - 10.0).abs() < 0.01);
        assert!((result.lines[1].timestamp_seconds - 15.0).abs() < 0.01);
        assert!((result.lines[3].timestamp_seconds - 30.0).abs() < 0.01);
        assert!(result.lrc_text.contains("[00:15.00]Second line"));
    }

    #[test]
    fn affine_fit_recovers_scale_and_offset() {
        let (scale, offset) = fit_affine_transfer(&[(10.0, 12.0), (20.0, 24.0), (30.0, 36.0)]);
        assert!((scale - 1.2).abs() < 1e-9);
        assert!((offset - 0.0).abs() < 1e-9);
    }

    #[test]
    fn plain_lines_strip_metadata_and_timestamps() {
        let lines = plain_lines_from_text("[ar:X]\n[ti:Y]\n[00:01.00]Hello\nWorld\n\n");
        assert_eq!(lines, vec!["Hello".to_string(), "World".to_string()]);
    }
}
