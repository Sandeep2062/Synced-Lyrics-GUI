use super::{plain_from_synced, retry_after_seconds, LyricsProvider, ProviderError, ProviderName};
use crate::lrc::ttml_to_enhanced_lrc;
use crate::matching::Candidate;
use crate::model::Track;
use reqwest::blocking::Client;
use serde::Deserialize;
use std::time::Duration;

/// Better Lyrics (api.betterlyrics.org): Apple-style TTML with word/syllable
/// timing, served cache-first with no API key. A cache miss currently
/// answers 401 — that means "not cached", not an error, so it falls back
/// to the next provider silently like a not-found.
pub struct BetterLyricsProvider {
    client: Client,
    get_url: String,
}

impl BetterLyricsProvider {
    pub fn new() -> Result<Self, ProviderError> {
        Self::with_base("https://api.betterlyrics.org")
    }

    pub fn with_base(base_url: &str) -> Result<Self, ProviderError> {
        let client = Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent(concat!("SyncedLyricsGUI/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| ProviderError::Request(error.to_string()))?;
        Ok(Self {
            client,
            get_url: format!("{}/getLyrics", base_url.trim_end_matches('/')),
        })
    }
}

impl LyricsProvider for BetterLyricsProvider {
    fn name(&self) -> ProviderName {
        ProviderName::BetterLyrics
    }

    fn search(&self, track: &Track) -> Result<Vec<Candidate>, ProviderError> {
        let mut params = vec![("s", track.search_title()), ("a", track.search_artist())];
        if !track.album.trim().is_empty() {
            params.push(("al", track.album.clone()));
        }
        let duration;
        if let Some(dur) = track.duration_seconds {
            duration = format!("{dur:.0}");
            params.push(("d", duration.clone()));
        }
        let owned: Vec<(&str, &str)> = params.iter().map(|(k, v)| (*k, v.as_str())).collect();

        let response = self
            .client
            .get(&self.get_url)
            .query(&owned)
            .send()
            .map_err(|error| ProviderError::Request(error.to_string()))?;

        match response.status().as_u16() {
            401 | 404 => return Ok(Vec::new()),
            429 => {
                return Err(ProviderError::RateLimited {
                    retry_after_seconds: retry_after_seconds(response.headers()),
                });
            }
            _ if response.status().is_success() => {}
            status => {
                return Err(ProviderError::Request(format!(
                    "BetterLyrics returned HTTP {status}"
                )));
            }
        }

        let payload: BetterLyricsResponse = response
            .json()
            .map_err(|error| ProviderError::Parse(error.to_string()))?;
        Ok(parse_response(payload, track).into_iter().collect())
    }
}

#[derive(Debug, Deserialize)]
pub struct BetterLyricsResponse {
    #[serde(default)]
    pub ttml: Option<String>,
}

fn parse_response(payload: BetterLyricsResponse, track: &Track) -> Option<Candidate> {
    let ttml = payload.ttml.filter(|value| !value.trim().is_empty())?;
    let synced = ttml_to_enhanced_lrc(&ttml)?;
    let plain = plain_from_synced(&synced);
    Some(Candidate {
        title: track.title.clone(),
        artist: track.artist.clone(),
        album: (!track.album.trim().is_empty()).then(|| track.album.clone()),
        duration_seconds: track.duration_seconds,
        synced: Some(synced),
        plain,
        provider: ProviderName::BetterLyrics,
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
    fn converts_ttml_payload_to_candidate() {
        let payload: BetterLyricsResponse = serde_json::from_str(
            r#"{"ttml":"<p begin=\"27.395\" end=\"28.960\"><span begin=\"27.395\">I</span> <span begin=\"27.549\">been</span></p>"}"#,
        )
        .unwrap();
        let cand = parse_response(payload, &track()).expect("candidate");
        assert_eq!(cand.provider, ProviderName::BetterLyrics);
        assert_eq!(
            cand.synced.as_deref(),
            Some("[00:27.40]<00:27.40>I <00:27.55>been")
        );
        assert_eq!(cand.plain.as_deref(), Some("I been"));
    }

    #[test]
    fn missing_or_unconvertible_ttml_is_none() {
        let payload: BetterLyricsResponse = serde_json::from_str(r#"{}"#).unwrap();
        assert!(parse_response(payload, &track()).is_none());
        let payload: BetterLyricsResponse =
            serde_json::from_str(r#"{"ttml":"<tt></tt>"}"#).unwrap();
        assert!(parse_response(payload, &track()).is_none());
    }
}
