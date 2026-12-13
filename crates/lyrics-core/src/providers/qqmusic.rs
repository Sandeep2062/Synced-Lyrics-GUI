use super::{
    non_empty_text, plain_from_synced, retry_after_seconds, LyricsProvider, ProviderError,
    ProviderName,
};
use crate::lrc::{is_synced, qrc_to_enhanced_lrc};
use crate::matching::Candidate;
use crate::model::Track;
use base64::Engine;
use reqwest::blocking::Client;
use serde::Deserialize;
use std::time::Duration;

/// QQ Music direct (c.y.qq.com): the public smartbox search plus the
/// `fcg_query_lyric_new` lyric endpoint. No key; the lyric endpoint wants
/// a browser `Referer` (without it QQ answers -1310). Payloads are base64
/// QRC (word-timed) or plain LRC depending on the track.
pub struct QqMusicProvider {
    client: Client,
    search_url: String,
    lyric_url: String,
}

impl QqMusicProvider {
    pub fn new() -> Result<Self, ProviderError> {
        Self::with_base("https://c.y.qq.com")
    }

    pub fn with_base(base_url: &str) -> Result<Self, ProviderError> {
        let client = Client::builder()
            .timeout(Duration::from_secs(15))
            .user_agent(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                 (KHTML, like Gecko) Chrome/124.0 Safari/537.36",
            )
            .build()
            .map_err(|error| ProviderError::Request(error.to_string()))?;
        let base = base_url.trim_end_matches('/');
        Ok(Self {
            client,
            search_url: format!("{base}/splcloud/fcgi-bin/smartbox_new.fcg"),
            lyric_url: format!("{base}/lyric/fcgi-bin/fcg_query_lyric_new.fcg"),
        })
    }
}

const COMMON_PARAMS: [(&str, &str); 8] = [
    ("g_tk", "5381"),
    ("loginUin", "0"),
    ("hostUin", "0"),
    ("inCharset", "utf8"),
    ("outCharset", "utf-8"),
    ("notice", "0"),
    ("platform", "yqq.json"),
    ("needNewCode", "0"),
];

impl LyricsProvider for QqMusicProvider {
    fn name(&self) -> ProviderName {
        ProviderName::QqMusic
    }

    fn search(&self, track: &Track) -> Result<Vec<Candidate>, ProviderError> {
        let keyword = format!("{} {}", track.search_title(), track.search_artist());
        let mut params: Vec<(&str, &str)> = COMMON_PARAMS.to_vec();
        params.push(("key", keyword.trim()));
        params.push(("format", "json"));

        let response = self
            .client
            .get(&self.search_url)
            .query(&params)
            .send()
            .map_err(|error| ProviderError::Request(error.to_string()))?;
        if response.status().as_u16() == 429 {
            return Err(ProviderError::RateLimited {
                retry_after_seconds: retry_after_seconds(response.headers()),
            });
        }
        if !response.status().is_success() {
            return Err(ProviderError::Request(format!(
                "QQ Music search returned HTTP {}",
                response.status()
            )));
        }
        let payload: QqSearchResponse = response
            .json()
            .map_err(|error| ProviderError::Parse(error.to_string()))?;
        let Some(song) = payload
            .data
            .and_then(|data| data.song)
            .and_then(|song| song.itemlist)
            .and_then(|mut items| {
                items.retain(|item| item.mid.as_deref().is_some_and(|mid| !mid.is_empty()));
                if items.is_empty() {
                    None
                } else {
                    Some(items.remove(0))
                }
            })
        else {
            return Ok(Vec::new());
        };
        let mid = song.mid.clone().expect("retained non-empty mid");

        let mut lyric_params: Vec<(&str, &str)> = COMMON_PARAMS.to_vec();
        lyric_params.push(("songmid", mid.as_str()));
        lyric_params.push(("format", "json"));
        let response = self
            .client
            .get(&self.lyric_url)
            .header("Referer", "https://y.qq.com/portal/player.html")
            .query(&lyric_params)
            .send()
            .map_err(|error| ProviderError::Request(error.to_string()))?;
        if response.status().as_u16() == 429 {
            return Err(ProviderError::RateLimited {
                retry_after_seconds: retry_after_seconds(response.headers()),
            });
        }
        if !response.status().is_success() {
            return Err(ProviderError::Request(format!(
                "QQ Music lyric returned HTTP {}",
                response.status()
            )));
        }
        let payload: QqLyricResponse = response
            .json()
            .map_err(|error| ProviderError::Parse(error.to_string()))?;
        Ok(parse_lyric(payload, &song, track).into_iter().collect())
    }
}

#[derive(Debug, Deserialize)]
pub struct QqSearchResponse {
    #[serde(default)]
    pub data: Option<QqSearchData>,
}

#[derive(Debug, Deserialize)]
pub struct QqSearchData {
    #[serde(default)]
    pub song: Option<QqSongList>,
}

#[derive(Debug, Deserialize)]
pub struct QqSongList {
    #[serde(default)]
    pub itemlist: Option<Vec<QqSongItem>>,
}

#[derive(Debug, Deserialize)]
pub struct QqSongItem {
    #[serde(default)]
    pub mid: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub singer: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct QqLyricResponse {
    #[serde(default)]
    pub code: Option<i64>,
    #[serde(default)]
    pub lyric: Option<String>,
}

fn parse_lyric(payload: QqLyricResponse, song: &QqSongItem, track: &Track) -> Option<Candidate> {
    if payload.code.unwrap_or(0) != 0 {
        return None;
    }
    let encoded = payload.lyric.filter(|value| !value.trim().is_empty())?;
    let decoded_bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .ok()?;
    let text = String::from_utf8_lossy(&decoded_bytes).to_string();
    if text.trim().is_empty() {
        return None;
    }

    let (synced, plain) = match qrc_to_enhanced_lrc(&text) {
        Some(converted) => {
            let plain = plain_from_synced(&converted);
            (Some(converted), plain)
        }
        None if is_synced(&text) => {
            let plain = plain_from_synced(&text);
            (Some(text), plain)
        }
        None => (None, Some(plain_lines_only(&text))),
    };

    Some(Candidate {
        title: non_empty_text(song.name.clone()).unwrap_or_else(|| track.title.clone()),
        artist: non_empty_text(song.singer.clone()).unwrap_or_else(|| track.artist.clone()),
        album: None,
        duration_seconds: track.duration_seconds,
        synced,
        plain,
        provider: ProviderName::QqMusic,
    })
}

/// Plain-text fallback: lyric lines with `[tag]` metadata lines dropped.
fn plain_lines_only(text: &str) -> String {
    text.lines()
        .filter(|line| {
            let line = line.trim();
            if line.is_empty() {
                return false;
            }
            // Metadata lines look like `[ti:...]` / `[offset:0]`; lyric
            // lines reaching this fallback have no `[mm:ss]` timestamps
            // (those take the synced path), so any alphabetic-tagged
            // bracket line is metadata.
            if let Some(rest) = line.strip_prefix('[') {
                if let Some(header) = rest.split(']').next() {
                    if header
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_alphabetic())
                    {
                        return false;
                    }
                }
            }
            true
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::LyricsStatus;
    use base64::Engine;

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

    fn song() -> QqSongItem {
        QqSongItem {
            mid: Some("000th8ka2NdnID".to_string()),
            name: Some("Blinding Lights".to_string()),
            singer: Some("The Weeknd".to_string()),
        }
    }

    #[test]
    fn decodes_base64_qrc_lyric() {
        let qrc = "[ti:Blinding Lights]\n[0,4690]Blinding(0,521) (521,521)Lights(1042,521)";
        let encoded = base64::engine::general_purpose::STANDARD.encode(qrc);
        let payload: QqLyricResponse =
            serde_json::from_str(&format!(r#"{{"code":0,"lyric":"{encoded}"}}"#)).unwrap();
        let cand = parse_lyric(payload, &song(), &track()).expect("candidate");
        assert_eq!(cand.provider, ProviderName::QqMusic);
        assert_eq!(
            cand.synced.as_deref(),
            Some("[00:00.00]<00:00.00>Blinding<00:00.52> <00:01.04>Lights")
        );
        assert_eq!(cand.plain.as_deref(), Some("Blinding Lights"));
    }

    #[test]
    fn nonzero_code_and_bad_base64_are_none() {
        let payload: QqLyricResponse =
            serde_json::from_str(r#"{"code":-1310,"lyric":""}"#).unwrap();
        assert!(parse_lyric(payload, &song(), &track()).is_none());
        let payload: QqLyricResponse =
            serde_json::from_str(r#"{"code":0,"lyric":"!!!not-base64!!!"}"#).unwrap();
        assert!(parse_lyric(payload, &song(), &track()).is_none());
    }
}
