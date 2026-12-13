use super::{plain_from_synced, retry_after_seconds, LyricsProvider, ProviderError, ProviderName};
use crate::lrc::ttml_to_enhanced_lrc;
use crate::matching::Candidate;
use crate::model::Track;
use reqwest::blocking::Client;
use serde::Deserialize;
use std::time::Duration;

/// AMLL TTML Database (api.amll.dev): volunteer hand-timed TTML lyrics.
/// Search returns metadata only; the best entry is then fetched by id.
/// The corpus is small — most tracks miss here — but where it has the
/// song, the timing is the most accurate available.
pub struct AmllProvider {
    client: Client,
    base_url: String,
}

impl AmllProvider {
    pub fn new() -> Result<Self, ProviderError> {
        Self::with_base("https://api.amll.dev")
    }

    pub fn with_base(base_url: &str) -> Result<Self, ProviderError> {
        let client = Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent(concat!("SyncedLyricsGUI/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| ProviderError::Request(error.to_string()))?;
        Ok(Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
        })
    }
}

impl LyricsProvider for AmllProvider {
    fn name(&self) -> ProviderName {
        ProviderName::Amll
    }

    fn search(&self, track: &Track) -> Result<Vec<Candidate>, ProviderError> {
        let search_url = format!("{}/v1/lyrics/search", self.base_url);
        let response = self
            .client
            .get(&search_url)
            .query(&[
                ("musicName", track.search_title().as_str()),
                ("artistName", track.search_artist().as_str()),
            ])
            .send()
            .map_err(|error| ProviderError::Request(error.to_string()))?;
        if response.status().as_u16() == 429 {
            return Err(ProviderError::RateLimited {
                retry_after_seconds: retry_after_seconds(response.headers()),
            });
        }
        if response.status().as_u16() == 404 {
            return Ok(Vec::new());
        }
        if !response.status().is_success() {
            return Err(ProviderError::Request(format!(
                "AMLL search returned HTTP {}",
                response.status()
            )));
        }
        let payload: AmllSearchResponse = response
            .json()
            .map_err(|error| ProviderError::Parse(error.to_string()))?;
        let Some(item) = payload
            .data
            .and_then(|data| data.items)
            .and_then(|mut items| {
                if items.is_empty() {
                    None
                } else {
                    Some(items.remove(0))
                }
            })
        else {
            return Ok(Vec::new());
        };
        let Some(id) = item.id else {
            return Ok(Vec::new());
        };

        let get_url = format!("{}/v1/lyrics/get", self.base_url);
        let response = self
            .client
            .get(&get_url)
            .query(&[("id", id.to_string().as_str())])
            .send()
            .map_err(|error| ProviderError::Request(error.to_string()))?;
        if response.status().as_u16() == 404 {
            return Ok(Vec::new());
        }
        if !response.status().is_success() {
            return Err(ProviderError::Request(format!(
                "AMLL get returned HTTP {}",
                response.status()
            )));
        }
        let payload: AmllGetResponse = response
            .json()
            .map_err(|error| ProviderError::Parse(error.to_string()))?;
        Ok(parse_get(payload, &item, track).into_iter().collect())
    }
}

#[derive(Debug, Deserialize)]
pub struct AmllSearchResponse {
    #[serde(default)]
    pub data: Option<AmllSearchData>,
}

#[derive(Debug, Deserialize)]
pub struct AmllSearchData {
    #[serde(default)]
    pub items: Option<Vec<AmllItem>>,
}

#[derive(Debug, Deserialize)]
pub struct AmllItem {
    #[serde(default)]
    pub id: Option<i64>,
    #[serde(default, rename = "musicNames")]
    pub music_names: Option<Vec<String>>,
    #[serde(default, rename = "artistNames")]
    pub artist_names: Option<Vec<String>>,
    #[serde(default, rename = "albumNames")]
    pub album_names: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
pub struct AmllGetResponse {
    #[serde(default)]
    pub data: Option<AmllGetData>,
}

#[derive(Debug, Deserialize)]
pub struct AmllGetData {
    #[serde(default)]
    pub lyrics: Option<String>,
}

fn first_non_empty(values: &Option<Vec<String>>) -> Option<String> {
    values
        .as_ref()
        .and_then(|items| items.iter().find(|value| !value.trim().is_empty()).cloned())
}

fn parse_get(payload: AmllGetResponse, item: &AmllItem, track: &Track) -> Option<Candidate> {
    let ttml = payload.data.and_then(|data| data.lyrics)?;
    let synced = ttml_to_enhanced_lrc(&ttml)?;
    let plain = plain_from_synced(&synced);
    Some(Candidate {
        title: first_non_empty(&item.music_names).unwrap_or_else(|| track.title.clone()),
        artist: first_non_empty(&item.artist_names).unwrap_or_else(|| track.artist.clone()),
        album: first_non_empty(&item.album_names),
        duration_seconds: track.duration_seconds,
        synced: Some(synced),
        plain,
        provider: ProviderName::Amll,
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
    fn parses_search_and_get_payloads() {
        let search: AmllSearchResponse = serde_json::from_str(
            r#"{"status":200,"data":{"items":[{"id":8269588720193923,"musicNames":["Blinding Lights"],"artistNames":["The Weeknd"],"albumNames":["Blinding Lights"]}]}}"#,
        )
        .unwrap();
        let item = search
            .data
            .unwrap()
            .items
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        assert_eq!(item.id, Some(8269588720193923));

        let get: AmllGetResponse = serde_json::from_str(
            r#"{"data":{"lyrics":"<p begin=\"1.000\" end=\"2.000\"><span begin=\"1.000\">hi</span></p>"}}"#,
        )
        .unwrap();
        let cand = parse_get(get, &item, &track()).expect("candidate");
        assert_eq!(cand.provider, ProviderName::Amll);
        assert_eq!(cand.title, "Blinding Lights");
        assert_eq!(cand.synced.as_deref(), Some("[00:01.00]<00:01.00>hi"));
    }

    #[test]
    fn empty_search_and_missing_lyrics_are_none() {
        let search: AmllSearchResponse = serde_json::from_str(r#"{"data":{"items":[]}}"#).unwrap();
        assert!(search
            .data
            .and_then(|data| data.items)
            .map(|items| items.is_empty())
            .unwrap_or(false));
        let item = AmllItem {
            id: Some(1),
            music_names: None,
            artist_names: None,
            album_names: None,
        };
        let get: AmllGetResponse = serde_json::from_str(r#"{"data":{}}"#).unwrap();
        assert!(parse_get(get, &item, &track()).is_none());
    }
}
