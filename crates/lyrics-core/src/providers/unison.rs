use super::{
    non_empty_text, plain_from_synced, retry_after_seconds, LyricsProvider, ProviderError,
    ProviderName,
};
use crate::lrc::{parse_timestamps, ttml_to_enhanced_lrc};
use crate::matching::Candidate;
use crate::model::Track;
use reqwest::blocking::Client;
use serde::Deserialize;
use std::time::Duration;

/// Unison (unison.betterlyrics.org): Better Lyrics' community uploads —
/// TTML (word-timed) or LRC (line-synced), whichever was submitted. No key.
pub struct UnisonProvider {
    client: Client,
    get_url: String,
}

impl UnisonProvider {
    pub fn new() -> Result<Self, ProviderError> {
        Self::with_base("https://unison.betterlyrics.org")
    }

    pub fn with_base(base_url: &str) -> Result<Self, ProviderError> {
        let client = Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent(concat!("SyncedLyricsGUI/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| ProviderError::Request(error.to_string()))?;
        Ok(Self {
            client,
            get_url: format!("{}/lyrics", base_url.trim_end_matches('/')),
        })
    }
}

impl LyricsProvider for UnisonProvider {
    fn name(&self) -> ProviderName {
        ProviderName::Unison
    }

    fn search(&self, track: &Track) -> Result<Vec<Candidate>, ProviderError> {
        let mut params = vec![
            ("song", track.search_title()),
            ("artist", track.search_artist()),
        ];
        if !track.album.trim().is_empty() {
            params.push(("album", track.album.clone()));
        }
        let duration;
        if let Some(dur) = track.duration_seconds {
            duration = format!("{dur:.0}");
            params.push(("duration", duration.clone()));
        }
        let owned: Vec<(&str, &str)> = params.iter().map(|(k, v)| (*k, v.as_str())).collect();

        let response = self
            .client
            .get(&self.get_url)
            .query(&owned)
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
                    "Unison returned HTTP {status}"
                )));
            }
        }

        let payload: UnisonResponse = response
            .json()
            .map_err(|error| ProviderError::Parse(error.to_string()))?;
        Ok(parse_response(payload, track).into_iter().collect())
    }
}

#[derive(Debug, Deserialize)]
pub struct UnisonResponse {
    #[serde(default)]
    pub success: Option<bool>,
    #[serde(default)]
    pub data: Option<UnisonData>,
}

#[derive(Debug, Deserialize)]
pub struct UnisonData {
    #[serde(default)]
    pub lyrics: Option<String>,
    #[serde(default)]
    pub song: Option<String>,
    #[serde(default)]
    pub artist: Option<String>,
    #[serde(default)]
    pub album: Option<String>,
}

fn parse_response(payload: UnisonResponse, track: &Track) -> Option<Candidate> {
    if payload.success == Some(false) {
        return None;
    }
    let data = payload.data?;
    let lyrics = data.lyrics.filter(|value| !value.trim().is_empty())?;

    let trimmed = lyrics.trim_start();
    let (synced, plain) = if trimmed.starts_with('<') {
        // TTML upload.
        let converted = ttml_to_enhanced_lrc(&lyrics)?;
        let plain = plain_from_synced(&converted);
        (Some(converted), plain)
    } else if !parse_timestamps(&lyrics).is_empty() {
        let plain = plain_from_synced(&lyrics);
        (Some(lyrics), plain)
    } else {
        (None, Some(lyrics))
    };

    Some(Candidate {
        title: non_empty_text(data.song).unwrap_or_else(|| track.title.clone()),
        artist: non_empty_text(data.artist).unwrap_or_else(|| track.artist.clone()),
        album: non_empty_text(data.album),
        duration_seconds: track.duration_seconds,
        synced,
        plain,
        provider: ProviderName::Unison,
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
            album: "".to_string(),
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
    fn parses_ttml_upload() {
        let payload: UnisonResponse = serde_json::from_str(
            r#"{"success":true,"data":{"song":"Blinding Lights","artist":"The Weeknd","lyrics":"<p begin=\"1.000\" end=\"2.000\"><span begin=\"1.000\">hi</span></p>"}}"#,
        )
        .unwrap();
        let cand = parse_response(payload, &track()).expect("candidate");
        assert_eq!(cand.provider, ProviderName::Unison);
        assert_eq!(cand.synced.as_deref(), Some("[00:01.00]<00:01.00>hi"));
    }

    #[test]
    fn parses_lrc_and_plain_uploads() {
        let payload: UnisonResponse =
            serde_json::from_str(r#"{"success":true,"data":{"lyrics":"[00:01.00]synced line"}}"#)
                .unwrap();
        let cand = parse_response(payload, &track()).expect("candidate");
        assert_eq!(cand.synced.as_deref(), Some("[00:01.00]synced line"));
        assert_eq!(cand.plain.as_deref(), Some("synced line"));

        let payload: UnisonResponse =
            serde_json::from_str(r#"{"success":true,"data":{"lyrics":"just words"}}"#).unwrap();
        let cand = parse_response(payload, &track()).expect("candidate");
        assert!(cand.synced.is_none());
        assert_eq!(cand.plain.as_deref(), Some("just words"));

        let payload: UnisonResponse =
            serde_json::from_str(r#"{"success":false,"data":null}"#).unwrap();
        assert!(parse_response(payload, &track()).is_none());
    }
}
