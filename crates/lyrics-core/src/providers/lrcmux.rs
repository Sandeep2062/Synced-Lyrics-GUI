use super::{
    non_empty_text, plain_from_synced, retry_after_seconds, LyricsProvider, ProviderError,
    ProviderName,
};
use crate::lrc::cs_timestamp;
use crate::matching::Candidate;
use crate::model::Track;
use reqwest::blocking::Client;
use serde::Deserialize;
use std::time::Duration;

/// LRCmux (api.lrcmux.dev): a free aggregator that asks Deezer, KuGou and
/// YouTube Music and returns the best match with word-level timings when
/// available. No API key; documented limit 60 req/min with cache hits free
/// (enforced client-side by the shared per-provider rate limiter).
/// Endpoint: `GET /get?artist=&title=` → JSON with `track`, `meta.level`
/// (`word`|`line`|`none`) and timed `lines[]` with per-word timings.
pub struct LrcmuxProvider {
    client: Client,
    get_url: String,
}

impl LrcmuxProvider {
    pub fn new() -> Result<Self, ProviderError> {
        Self::with_base("https://api.lrcmux.dev")
    }

    pub fn with_base(base_url: &str) -> Result<Self, ProviderError> {
        let client = Client::builder()
            .timeout(Duration::from_secs(15))
            .user_agent(concat!("SyncedLyricsGUI/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| ProviderError::Request(error.to_string()))?;
        Ok(Self {
            client,
            get_url: format!("{}/get", base_url.trim_end_matches('/')),
        })
    }
}

impl LyricsProvider for LrcmuxProvider {
    fn name(&self) -> ProviderName {
        ProviderName::Lrcmux
    }

    fn search(&self, track: &Track) -> Result<Vec<Candidate>, ProviderError> {
        let response = self
            .client
            .get(&self.get_url)
            .query(&[
                ("artist", track.search_artist().as_str()),
                ("title", track.search_title().as_str()),
            ])
            .send()
            .map_err(|error| ProviderError::Request(error.to_string()))?;

        match response.status().as_u16() {
            404 => return Ok(Vec::new()),
            429 => {
                return Err(ProviderError::RateLimited {
                    retry_after_seconds: retry_after_seconds(response.headers()),
                });
            }
            _ if response.status().is_success() => {}
            status => {
                return Err(ProviderError::Request(format!(
                    "LRCmux returned HTTP {status}"
                )));
            }
        }

        let payload: LrcmuxResponse = response
            .json()
            .map_err(|error| ProviderError::Parse(error.to_string()))?;
        Ok(parse_response(payload, track).into_iter().collect())
    }
}

#[derive(Debug, Deserialize)]
pub struct LrcmuxResponse {
    #[serde(default)]
    pub track: Option<LrcmuxTrack>,
    #[serde(default)]
    pub meta: Option<LrcmuxMeta>,
    #[serde(default)]
    pub lines: Option<Vec<LrcmuxLine>>,
}

#[derive(Debug, Deserialize)]
pub struct LrcmuxTrack {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub artist: Option<String>,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub duration: Option<f64>,
}

#[derive(Debug, Deserialize)]
pub struct LrcmuxMeta {
    #[serde(default)]
    pub level: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct LrcmuxLine {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub start: Option<i64>,
    #[serde(default)]
    pub words: Option<Vec<LrcmuxWord>>,
}

#[derive(Debug, Deserialize)]
pub struct LrcmuxWord {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub start: Option<i64>,
}

fn parse_response(payload: LrcmuxResponse, track: &Track) -> Option<Candidate> {
    let lines = payload.lines.filter(|lines| !lines.is_empty())?;
    let level = payload.meta.and_then(|meta| meta.level).unwrap_or_default();
    let timed = level == "word" || level == "line";

    let synced = if timed {
        let mut out: Vec<String> = Vec::new();
        for line in &lines {
            let Some(start) = line.start.filter(|value| *value >= 0) else {
                continue;
            };
            let mut rendered = format!("[{}]", cs_timestamp(start as u64));
            let mut wrote_word = false;
            if let Some(words) = &line.words {
                for word in words {
                    if let (Some(text), Some(word_start)) = (&word.text, word.start) {
                        if word_start >= 0 {
                            rendered.push_str(&format!(
                                "<{}>{}",
                                cs_timestamp(word_start as u64),
                                text
                            ));
                            wrote_word = true;
                        }
                    }
                }
            }
            if !wrote_word {
                rendered.push_str(line.text.as_deref().unwrap_or(""));
            }
            out.push(rendered);
        }
        if out.is_empty() {
            None
        } else {
            Some(out.join("\n"))
        }
    } else {
        None
    };

    let plain_text: Vec<String> = lines
        .iter()
        .filter_map(|line| line.text.clone())
        .filter(|text| !text.trim().is_empty())
        .collect();
    let plain = if plain_text.is_empty() {
        synced.as_deref().and_then(plain_from_synced)
    } else {
        Some(plain_text.join("\n"))
    };

    if synced.is_none() && plain.is_none() {
        return None;
    }

    let meta = payload.track;
    let duration_seconds = meta
        .as_ref()
        .and_then(|track| track.duration)
        .or(track.duration_seconds);
    Some(Candidate {
        title: meta
            .as_ref()
            .and_then(|track| non_empty_text(track.title.clone()))
            .unwrap_or_else(|| track.title.clone()),
        artist: meta
            .as_ref()
            .and_then(|track| non_empty_text(track.artist.clone()))
            .unwrap_or_else(|| track.artist.clone()),
        album: meta.and_then(|track| non_empty_text(track.album)),
        duration_seconds,
        synced,
        plain,
        provider: ProviderName::Lrcmux,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::LyricsStatus;

    fn track() -> Track {
        Track {
            audio_path: "test.mp3".to_string(),
            lrc_path: "test.lrc".to_string(),
            artist: "The Weeknd".to_string(),
            title: "Blinding Lights".to_string(),
            album: "After Hours".to_string(),
            duration_seconds: Some(200.0),
            status: LyricsStatus::Missing,
            mtime: None,
            last_checked: None,
            suspicious_reason: None,
            lyrics_offset_ms: 0,
            audit_approved: false,
        }
    }

    #[test]
    fn parses_word_level_response_into_enhanced_lrc() {
        // Shape trimmed from a real api.lrcmux.dev response.
        let payload: LrcmuxResponse = serde_json::from_str(
            r#"{"track":{"title":"Blinding Lights","artist":"The Weeknd","album":"After Hours","duration":200},
                "meta":{"source":{"id":"kugou","name":"KuGou"},"level":"word"},
                "lines":[
                  {"text":"I've been tryna call","start":27672,"end":28824,"words":[
                    {"text":"I've ","start":27672,"end":27872},
                    {"text":"been ","start":27872,"end":28016},
                    {"text":"call","start":28192,"end":28824}]},
                  {"text":"Yeah","start":14075,"end":14252,"words":[{"text":"Yeah","start":14075,"end":14252}]}
                ]}"#,
        )
        .unwrap();
        let cand = parse_response(payload, &track()).expect("candidate");
        assert_eq!(cand.provider, ProviderName::Lrcmux);
        assert_eq!(cand.title, "Blinding Lights");
        assert_eq!(cand.duration_seconds, Some(200.0));
        assert_eq!(
            cand.synced.as_deref(),
            Some(
                "[00:27.67]<00:27.67>I've <00:27.87>been <00:28.19>call\n[00:14.08]<00:14.08>Yeah"
            )
        );
        assert_eq!(cand.plain.as_deref(), Some("I've been tryna call\nYeah"));
    }

    #[test]
    fn plain_level_response_has_no_synced_text() {
        let payload: LrcmuxResponse = serde_json::from_str(
            r#"{"track":{"title":"Song","artist":"Artist"},"meta":{"level":"none"},
                "lines":[{"text":"just words","start":0}]}
                "#,
        )
        .unwrap();
        let cand = parse_response(payload, &track()).expect("candidate");
        assert!(cand.synced.is_none());
        assert_eq!(cand.plain.as_deref(), Some("just words"));
    }

    #[test]
    fn empty_lines_parse_to_none() {
        let payload: LrcmuxResponse =
            serde_json::from_str(r#"{"track":{},"meta":{"level":"word"},"lines":[]}"#).unwrap();
        assert!(parse_response(payload, &track()).is_none());
    }
}
