//! Lyric translations: a per-song sidecar file (timed like the original
//! `.lrc`) shown under the original line in the player. The user can write
//! one in the lyrics editor, or generate one with the MyMemory free
//! translation API (per-line, cached in the sidecar afterwards).

use crate::lrc::{parse_lines, LrcLine};
use std::path::{Path, PathBuf};

fn stem_and_dir(audio_path: &Path) -> (String, &Path) {
    let stem = audio_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let dir = audio_path.parent().unwrap_or_else(|| Path::new(""));
    (stem, dir)
}

/// Normalize a language code for use in a sidecar file name ("ES " -> "es",
/// anything non-alphanumeric except '-' is dropped).
fn normalize_lang(lang: &str) -> String {
    lang.trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect()
}

/// Sidecar candidates for an audio file, best first.
pub fn translation_candidates(audio_path: &Path) -> Vec<PathBuf> {
    let (stem, dir) = stem_and_dir(audio_path);
    [
        format!("{stem}.trans.lrc"),
        format!("{stem}.translation.lrc"),
        format!("{stem}.trans.txt"),
        format!("{stem}.translation.txt"),
    ]
    .iter()
    .map(|name| dir.join(name))
    .collect()
}

/// Candidates for one target language: the per-language sidecars first
/// (`song.trans.es.lrc`, `song.es.lrc` — several languages can coexist this
/// way), then the legacy language-less names as fallback. An empty/invalid
/// language behaves exactly like `translation_candidates`.
pub fn translation_candidates_for_lang(audio_path: &Path, lang: &str) -> Vec<PathBuf> {
    let lang = normalize_lang(lang);
    if lang.is_empty() {
        return translation_candidates(audio_path);
    }
    let (stem, dir) = stem_and_dir(audio_path);
    let mut out = vec![
        dir.join(format!("{stem}.trans.{lang}.lrc")),
        dir.join(format!("{stem}.{lang}.lrc")),
    ];
    out.extend(translation_candidates(audio_path));
    out
}

/// The canonical write target for a new translation sidecar.
pub fn translation_sidecar_path(audio_path: &Path) -> PathBuf {
    translation_sidecar_path_for_lang(audio_path, "")
}

/// The canonical write target for a translation in `lang` (per-language
/// name when a language is set, the legacy name otherwise).
pub fn translation_sidecar_path_for_lang(audio_path: &Path, lang: &str) -> PathBuf {
    translation_candidates_for_lang(audio_path, lang)
        .into_iter()
        .next()
        .unwrap_or_else(|| audio_path.with_extension("trans.lrc"))
}

/// Load the translation lines for a track, if a sidecar exists. Timed
/// sidecars keep their timestamps; plain-text sidecars parse to zero-time
/// lines (aligned by index later).
pub fn load_translation_lines(audio_path: &Path) -> Vec<LrcLine> {
    load_translation_lines_for_lang(audio_path, "")
}

/// Load the translation lines for `lang`, falling back to the legacy
/// language-less sidecars when no per-language file exists.
pub fn load_translation_lines_for_lang(audio_path: &Path, lang: &str) -> Vec<LrcLine> {
    for candidate in translation_candidates_for_lang(audio_path, lang) {
        if let Ok(text) = std::fs::read_to_string(&candidate) {
            if text.trim().is_empty() {
                continue;
            }
            let timed = parse_lines(&text);
            if timed.iter().any(|l| l.timestamp_seconds > 0.0) {
                return timed;
            }
            // Plain text: one translation line per non-empty text line.
            let plain: Vec<LrcLine> = text
                .lines()
                .map(|l| LrcLine {
                    timestamp_seconds: 0.0,
                    text: l.trim().to_string(),
                    words: Vec::new(),
                })
                .collect();
            if !plain.is_empty() {
                return plain;
            }
        }
    }
    Vec::new()
}

/// Align a translation onto the original lines: by nearest timestamp when
/// the sidecar is timed, else by index (plain sidecars written one line
/// per original line). Returns one string per original line ("" = none).
pub fn align_translations(original: &[LrcLine], translation: &[LrcLine]) -> Vec<String> {
    let timed = translation.iter().any(|l| l.timestamp_seconds > 0.0);
    original
        .iter()
        .enumerate()
        .map(|(idx, line)| {
            if timed {
                translation
                    .iter()
                    .filter(|cand| !cand.text.trim().is_empty())
                    .min_by(|a, b| {
                        let da = (a.timestamp_seconds - line.timestamp_seconds).abs();
                        let db = (b.timestamp_seconds - line.timestamp_seconds).abs();
                        da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .filter(|cand| (cand.timestamp_seconds - line.timestamp_seconds).abs() <= 0.75)
                    .map(|cand| cand.text.clone())
                    .unwrap_or_default()
            } else {
                translation
                    .get(idx)
                    .map(|cand| cand.text.clone())
                    .unwrap_or_default()
            }
        })
        .collect()
}

fn format_timestamp(seconds: f64) -> String {
    let total_ms = (seconds.max(0.0) * 1000.0).round() as u64;
    let minutes = total_ms / 60_000;
    let secs = (total_ms % 60_000) / 1000;
    let millis = total_ms % 1000;
    format!("[{minutes:02}:{secs:02}.{millis:02}]")
}

/// Write the translation sidecar: the original timestamps with the
/// translated text, so the player aligns it line-for-line.
pub fn write_translation_sidecar(
    audio_path: &Path,
    original: &[LrcLine],
    translations: &[String],
) -> Result<PathBuf, String> {
    write_translation_sidecar_for_lang(audio_path, original, translations, "")
}

/// Write the translation sidecar for `lang` (per-language file name when
/// set, so several languages can coexist next to the song).
pub fn write_translation_sidecar_for_lang(
    audio_path: &Path,
    original: &[LrcLine],
    translations: &[String],
    lang: &str,
) -> Result<PathBuf, String> {
    let mut out = String::from("[ti:Translation]\n");
    for (idx, line) in original.iter().enumerate() {
        let text = translations.get(idx).map(|s| s.trim()).unwrap_or("");
        if text.is_empty() {
            continue;
        }
        out.push_str(&format_timestamp(line.timestamp_seconds));
        out.push_str(text);
        out.push('\n');
    }
    let path = translation_sidecar_path_for_lang(audio_path, lang);
    std::fs::write(&path, out).map_err(|e| format!("Could not write {}: {e}", path.display()))?;
    Ok(path)
}

/// Plain-text form of a translation (one translated line per original
/// line), for the editor's translation box.
pub fn aligned_plain_text(original: &[LrcLine], audio_path: &Path) -> String {
    aligned_plain_text_for_lang(original, audio_path, "")
}

/// Plain-text form of the `lang` translation (per-language sidecar first,
/// legacy fallback), for the editor's translation box.
pub fn aligned_plain_text_for_lang(original: &[LrcLine], audio_path: &Path, lang: &str) -> String {
    let translation = load_translation_lines_for_lang(audio_path, lang);
    if translation.is_empty() {
        return String::new();
    }
    align_translations(original, &translation).join("\n")
}

/// Translate lines with the MyMemory free API (no key needed; anonymous
/// quota applies). Lines are translated together (newline-joined) in
/// batches the API accepts; the caller caches the result in a sidecar.
/// `source_lang`/`target_lang` are language codes ("en", "es", ...);
/// "auto" source is sent as-is and MyMemory detects.
pub fn translate_lines(
    texts: &[String],
    source_lang: &str,
    target_lang: &str,
) -> Result<Vec<String>, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| format!("Translation client: {e}"))?;
    let mut results: Vec<String> = Vec::with_capacity(texts.len());
    // MyMemory caps `q` at 500 chars; batch by cumulative length.
    let mut batch: Vec<&String> = Vec::new();
    let mut batch_len = 0usize;
    let flush = |batch: &[&String],
                 client: &reqwest::blocking::Client,
                 results: &mut Vec<String>|
     -> Result<(), String> {
        if batch.is_empty() {
            return Ok(());
        }
        let query = batch
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let url = format!(
            "https://api.mymemory.translated.net/get?q={}&langpair={}|{}",
            url_encode(&query),
            url_encode(source_lang),
            url_encode(target_lang)
        );
        let response: serde_json::Value = client
            .get(&url)
            .send()
            .and_then(|r| r.json())
            .map_err(|e| format!("Translation request failed: {e}"))?;
        let translated = response["responseData"]["translatedText"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let mut parts = translated.split('\n');
        for _ in batch {
            results.push(parts.next().unwrap_or_default().trim().to_string());
        }
        Ok(())
    };
    for text in texts {
        let needed = text.chars().count() + 1;
        if batch_len + needed > 450 && !batch.is_empty() {
            flush(&batch, &client, &mut results)?;
            batch.clear();
            batch_len = 0;
        }
        batch.push(text);
        batch_len += needed;
    }
    flush(&batch, &client, &mut results)?;
    if results.len() != texts.len() {
        results.resize(texts.len(), String::new());
    }
    Ok(results)
}

fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(ts: f64, text: &str) -> LrcLine {
        LrcLine {
            timestamp_seconds: ts,
            text: text.into(),
            words: Vec::new(),
        }
    }

    #[test]
    fn timed_translation_aligns_by_timestamp() {
        let original = vec![line(0.0, "Hello"), line(10.0, "World"), line(20.0, "Again")];
        let translation = vec![line(0.1, "Hola"), line(19.8, "Otra vez")];
        let aligned = align_translations(&original, &translation);
        assert_eq!(
            aligned,
            vec!["Hola".to_string(), "".to_string(), "Otra vez".into()]
        );
    }

    #[test]
    fn plain_translation_aligns_by_index() {
        let original = vec![line(0.0, "Hello"), line(10.0, "World")];
        let translation = vec![line(0.0, "Hola"), line(0.0, "Mundo"), line(0.0, "extra")];
        let aligned = align_translations(&original, &translation);
        assert_eq!(aligned, vec!["Hola".to_string(), "Mundo".into()]);
    }

    #[test]
    fn far_timestamps_do_not_align() {
        let original = vec![line(0.0, "Hello")];
        let translation = vec![line(30.0, "Hola")];
        assert_eq!(
            align_translations(&original, &translation),
            vec!["".to_string()]
        );
    }

    #[test]
    fn sidecar_round_trip() {
        let dir =
            std::env::temp_dir().join(format!("synced-lyrics-trans-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let audio = dir.join("song.mp3");
        let original = vec![line(1.5, "Hello"), line(65.25, "World")];
        let path = write_translation_sidecar(
            &audio,
            &original,
            &["Hola".to_string(), "Mundo".to_string()],
        )
        .unwrap();
        assert!(path.ends_with("song.trans.lrc"));
        let loaded = load_translation_lines(&audio);
        assert_eq!(loaded.len(), 2);
        let aligned = align_translations(&original, &loaded);
        assert_eq!(aligned, vec!["Hola".to_string(), "Mundo".into()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn per_language_sidecars_coexist_and_fall_back() {
        let dir = std::env::temp_dir().join(format!(
            "synced-lyrics-trans-lang-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let audio = dir.join("song.mp3");
        let original = vec![line(1.5, "Hello")];

        // Candidate order: per-language first, legacy after; empty lang is legacy.
        let es = translation_candidates_for_lang(&audio, "ES ");
        assert!(es[0].ends_with("song.trans.es.lrc"), "{es:?}");
        assert!(es[1].ends_with("song.es.lrc"), "{es:?}");
        assert_eq!(
            translation_candidates_for_lang(&audio, "")[0],
            translation_candidates(&audio)[0]
        );

        // Spanish and German sidecars coexist; each load finds its own.
        write_translation_sidecar_for_lang(
            &audio,
            &original,
            &["Hola".to_string()],
            "es",
        )
        .unwrap();
        write_translation_sidecar_for_lang(
            &audio,
            &original,
            &["Hallo".to_string()],
            "de",
        )
        .unwrap();
        assert!(dir.join("song.trans.es.lrc").exists());
        assert!(dir.join("song.trans.de.lrc").exists());
        let es_lines = load_translation_lines_for_lang(&audio, "es");
        assert_eq!(es_lines.len(), 1);
        assert_eq!(es_lines[0].text, "Hola");
        let de_lines = load_translation_lines_for_lang(&audio, "de");
        assert_eq!(de_lines[0].text, "Hallo");
        // No French sidecar and no legacy file: empty rather than wrong language.
        assert!(load_translation_lines_for_lang(&audio, "fr").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
