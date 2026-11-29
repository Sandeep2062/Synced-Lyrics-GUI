use super::{LyricsProvider, ProviderError, ProviderName};
use crate::matching::Candidate;
use crate::model::Track;
use reqwest::blocking::Client;
use scraper::{Html, Selector};
use serde::Deserialize;
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

static LYRICS_CONTAINER_SELECTOR: OnceLock<Option<Selector>> = OnceLock::new();
static EXCLUDE_FROM_SELECTION_SELECTOR: OnceLock<Option<Selector>> = OnceLock::new();

fn lyrics_container_selector() -> Option<&'static Selector> {
    LYRICS_CONTAINER_SELECTOR
        .get_or_init(|| Selector::parse("[data-lyrics-container='true']").ok())
        .as_ref()
}

fn exclude_selector() -> Option<&'static Selector> {
    EXCLUDE_FROM_SELECTION_SELECTOR
        .get_or_init(|| Selector::parse("[data-exclude-from-selection='true']").ok())
        .as_ref()
}

const API_URL: &str = "https://api.genius.com/search";
const PUBLIC_SEARCH_URL: &str = "https://genius.com/api/search/multi";
const BROWSER_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

const TOP_N: usize = 3;

/// Cloudflare on some residential networks rejects reqwest's rustls TLS
/// fingerprint with a 403 while a real browser stack (which curl uses: Schannel
/// on Windows, OpenSSL on Linux) is served the same page with a 200. The public
/// endpoints below therefore retry through the platform curl binary before
/// reporting a block.
fn fetch_url_via_curl(url: &str) -> Result<(u16, String), ProviderError> {
    #[cfg(target_os = "windows")]
    let mut command = {
        use std::os::windows::process::CommandExt;
        let mut command = Command::new("curl.exe");
        // CREATE_NO_WINDOW: the fallback must never flash a console window.
        command.creation_flags(0x0800_0000);
        command
    };
    #[cfg(not(target_os = "windows"))]
    let mut command = Command::new("curl");

    let output = command
        .arg("-sS")
        .arg("-L")
        .arg("--max-time")
        .arg("15")
        .arg("-w")
        .arg("\n%{http_code}")
        .arg("-H")
        .arg(format!("User-Agent: {BROWSER_USER_AGENT}"))
        .arg("-H")
        .arg("Accept: application/json, text/plain, */*")
        .arg("-H")
        .arg("Accept-Language: en-US,en;q=0.9")
        .arg("-H")
        .arg("Referer: https://genius.com/")
        .arg(url)
        .output()
        .map_err(|error| ProviderError::Request(format!("curl request failed: {error}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(ProviderError::Request(format!(
            "curl exited with {}: {}",
            output.status,
            stderr.trim()
        )));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    split_curl_status_body(&stdout)
        .map(|(status, body)| (status, body.to_string()))
        .ok_or_else(|| ProviderError::Request("curl returned no HTTP status".to_string()))
}

/// Splits the trailing `\n<status_code>` line that `curl -w` appends to stdout
/// from the response body.
fn split_curl_status_body(raw: &str) -> Option<(u16, &str)> {
    let trimmed = raw.trim_end();
    let (body, status) = trimmed.rsplit_once('\n')?;
    let status = status.trim().parse::<u16>().ok()?;
    Some((status, body))
}

/// Fetches the public search endpoint through curl and maps its status onto the
/// same outcomes as the reqwest path.
fn search_body_from_curl(url: &str) -> Result<String, ProviderError> {
    let (status, body) = fetch_url_via_curl(url)?;
    match status {
        200..=299 => Ok(body),
        429 => Err(ProviderError::RateLimited {
            retry_after_seconds: Some(60),
        }),
        401 | 403 => Err(ProviderError::Request(
            "Genius blocked by Cloudflare (HTTP 403) — add a Genius token in Settings or disable Genius"
                .to_string(),
        )),
        other => Err(ProviderError::Request(format!(
            "Genius public API returned HTTP {other}"
        ))),
    }
}

pub struct GeniusProvider {
    client: Client,
    token: String,
}

impl GeniusProvider {
    pub fn new(token: impl Into<String>) -> Result<Self, ProviderError> {
        let client = Client::builder()
            .timeout(Duration::from_secs(15))
            .user_agent(BROWSER_USER_AGENT)
            .build()
            .map_err(|error| ProviderError::Request(error.to_string()))?;
        Ok(Self {
            client,
            token: token.into(),
        })
    }

    pub fn from_client(client: Client, token: impl Into<String>) -> Self {
        Self {
            client,
            token: token.into(),
        }
    }

    fn search_public(&self, track: &Track) -> Result<Vec<Candidate>, ProviderError> {
        let query = format!("{} {}", track.search_title(), track.search_artist());
        let url = reqwest::Url::parse_with_params(
            PUBLIC_SEARCH_URL,
            &[("q", query.as_str()), ("per_page", "5")],
        )
        .map_err(|error| ProviderError::Request(error.to_string()))?;

        let primary = self
            .client
            .get(url.clone())
            .header(reqwest::header::USER_AGENT, BROWSER_USER_AGENT)
            .header(reqwest::header::ACCEPT, "application/json, text/plain, */*")
            .header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
            .header(reqwest::header::REFERER, "https://genius.com/")
            .send();

        let body = match primary {
            Ok(response) => {
                let status = response.status().as_u16();
                if status == 429 {
                    return Err(ProviderError::RateLimited {
                        retry_after_seconds: Some(60),
                    });
                }
                if matches!(status, 401 | 403) {
                    search_body_from_curl(url.as_str())?
                } else if !response.status().is_success() {
                    return Err(ProviderError::Request(format!(
                        "Genius public API returned HTTP {status}"
                    )));
                } else {
                    response
                        .text()
                        .map_err(|error| ProviderError::Request(error.to_string()))?
                }
            }
            // A transport failure is exactly what the rustls fingerprint
            // problem looks like from reqwest's side, so retry through curl.
            Err(_) => search_body_from_curl(url.as_str())?,
        };

        let multi = serde_json::from_str::<MultiSearchResponse>(&body)
            .map_err(|error| ProviderError::Parse(error.to_string()))?;

        let hits = multi
            .response
            .and_then(|r| r.sections)
            .and_then(|sections| {
                sections
                    .into_iter()
                    .find(|s| s.section_type.as_deref() == Some("song"))
                    .and_then(|s| s.hits)
            })
            .unwrap_or_default();

        let mut candidates = Vec::new();
        for hit in hits.into_iter().take(TOP_N) {
            let cand_title = hit.result.title.unwrap_or_else(|| track.title.clone());
            let cand_artist = hit
                .result
                .artist_names
                .or_else(|| hit.result.primary_artist.and_then(|a| a.name))
                .unwrap_or_else(|| track.artist.clone());

            if let Ok(Some(lyrics)) = self.fetch_lyrics_from_page(&hit.result.url) {
                candidates.push(Candidate {
                    title: cand_title,
                    artist: cand_artist,
                    album: None,
                    duration_seconds: None,
                    synced: None,
                    plain: Some(lyrics),
                    provider: ProviderName::Genius,
                });
                // One non-empty lyrics result is enough for a batch download; each
                // further hit costs another page fetch (and a possible curl
                // fallback), so stop before paying for secondary hits.
                break;
            }
        }

        Ok(candidates)
    }

    fn search_with_token(&self, track: &Track) -> Result<Vec<Candidate>, ProviderError> {
        let query = format!("{} {}", track.search_title(), track.search_artist());
        let response = self
            .client
            .get(API_URL)
            .bearer_auth(&self.token)
            .header(reqwest::header::USER_AGENT, BROWSER_USER_AGENT)
            .query(&[("q", query.as_str())])
            .send()
            .map_err(|error| ProviderError::Request(error.to_string()))?;

        if response.status().as_u16() == 429 {
            return Err(ProviderError::RateLimited {
                retry_after_seconds: Some(60),
            });
        }
        if !response.status().is_success() {
            return Err(ProviderError::Request(format!(
                "Genius returned HTTP {}",
                response.status()
            )));
        }

        let search = response
            .json::<SearchResponse>()
            .map_err(|error| ProviderError::Parse(error.to_string()))?;

        let hits = search
            .response
            .map(|response| response.hits)
            .unwrap_or_default();

        let mut candidates = Vec::new();
        let mut last_page_error = None;
        for hit in hits.into_iter().take(TOP_N) {
            let cand_title = hit.result.title.unwrap_or_else(|| track.title.clone());
            let cand_artist = hit
                .result
                .artist_names
                .or_else(|| hit.result.primary_artist.and_then(|a| a.name))
                .unwrap_or_else(|| track.artist.clone());

            match self.fetch_lyrics_from_page(&hit.result.url) {
                Ok(Some(lyrics)) => candidates.push(Candidate {
                    title: cand_title,
                    artist: cand_artist,
                    album: None,
                    duration_seconds: None,
                    synced: None,
                    plain: Some(lyrics),
                    provider: ProviderName::Genius,
                }),
                Ok(None) => {}
                Err(error) => last_page_error = Some(error),
            }
        }

        // The API found songs but every lyrics page failed (e.g. Cloudflare
        // blocked the network). Surfacing that error keeps the caller from
        // retrying the tokenless public endpoint, which would wrongly report
        // "add a token" to a user who already has one.
        match (candidates.is_empty(), last_page_error) {
            (true, Some(error)) => Err(error),
            _ => Ok(candidates),
        }
    }

    fn fetch_lyrics_from_page(&self, url: &str) -> Result<Option<String>, ProviderError> {
        let primary_page = self
            .client
            .get(url)
            .header(reqwest::header::USER_AGENT, BROWSER_USER_AGENT)
            .send()
            .ok()
            .filter(|response| response.status().is_success())
            .and_then(|response| response.text().ok());

        // A Cloudflare interstitial can arrive as a 200 page with no lyrics
        // markup, so an empty extraction is retried through curl as well.
        if let Some(page) = primary_page {
            let lyrics = extract_lyrics(&page);
            if !lyrics.is_empty() {
                return Ok(Some(lyrics));
            }
        }

        let (status, body) = fetch_url_via_curl(url)?;
        match status {
            200..=299 => {
                let lyrics = extract_lyrics(&body);
                Ok((!lyrics.is_empty()).then_some(lyrics))
            }
            401 | 403 => Err(ProviderError::Request(
                "Genius lyrics page blocked by Cloudflare (HTTP 403)".to_string(),
            )),
            other => Err(ProviderError::Request(format!(
                "Genius lyrics page returned HTTP {other}"
            ))),
        }
    }
}

impl LyricsProvider for GeniusProvider {
    fn name(&self) -> ProviderName {
        ProviderName::Genius
    }

    fn search(&self, track: &Track) -> Result<Vec<Candidate>, ProviderError> {
        if self.token.trim().is_empty() {
            return self.search_public(track);
        }

        // The settings field is a client access token. A client id/secret pair,
        // an expired token, or a token copied with stray whitespace all make the
        // official endpoint fail while the public web API still answers. Prefer
        // real lyrics over surfacing an authentication error in that case.
        match self.search_with_token(track) {
            Ok(candidates) if !candidates.is_empty() => Ok(candidates),
            Ok(_) => self.search_public(track),
            Err(token_error) => self.search_public(track).or(Err(token_error)),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct SearchResponse {
    pub response: Option<SearchBody>,
}

#[derive(Debug, Deserialize)]
pub struct SearchBody {
    pub hits: Vec<Hit>,
}

#[derive(Debug, Deserialize)]
pub struct MultiSearchResponse {
    pub response: Option<MultiSearchBody>,
}

#[derive(Debug, Deserialize)]
pub struct MultiSearchBody {
    pub sections: Option<Vec<MultiSearchSection>>,
}

#[derive(Debug, Deserialize)]
pub struct MultiSearchSection {
    #[serde(rename = "type")]
    pub section_type: Option<String>,
    pub hits: Option<Vec<Hit>>,
}

#[derive(Debug, Deserialize)]
pub struct Hit {
    pub result: HitResult,
}

#[derive(Debug, Deserialize)]
pub struct HitResult {
    pub url: String,
    pub title: Option<String>,
    pub artist_names: Option<String>,
    pub primary_artist: Option<GeniusArtist>,
}

#[derive(Debug, Deserialize)]
pub struct GeniusArtist {
    pub name: Option<String>,
}

fn extract_lyrics(page: &str) -> String {
    let document = Html::parse_document(page);
    let Some(selector) = lyrics_container_selector() else {
        return String::new();
    };
    let exclude_sel = exclude_selector();

    document
        .select(selector)
        .filter_map(|container| {
            let mut html = container.inner_html();
            if let Some(ex_sel) = exclude_sel {
                for ex in container.select(ex_sel) {
                    let ex_html = ex.html();
                    html = html.replace(&ex_html, "");
                }
            }
            let html = html
                .replace("<br>", "\n")
                .replace("<br/>", "\n")
                .replace("<br />", "\n");
            let text = Html::parse_fragment(&html)
                .root_element()
                .text()
                .collect::<Vec<_>>()
                .join("");
            let trimmed = text.trim();
            if trimmed.is_empty() || trimmed == "[Music Video]" {
                None
            } else {
                Some(trimmed.to_string())
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_curl_status_from_body() {
        let raw = "{\"response\":null}\n200";
        assert_eq!(
            split_curl_status_body(raw),
            Some((200, "{\"response\":null}"))
        );
    }

    #[test]
    fn split_curl_status_handles_multiline_and_trailing_newline() {
        let raw = "<html>\n<body>blocked</body>\n</html>\n403\n";
        assert_eq!(
            split_curl_status_body(raw),
            Some((403, "<html>\n<body>blocked</body>\n</html>"))
        );
    }

    #[test]
    fn split_curl_status_rejects_missing_or_bad_status() {
        assert_eq!(split_curl_status_body(""), None);
        assert_eq!(split_curl_status_body("no status line"), None);
        assert_eq!(split_curl_status_body("body\nnot-a-number"), None);
    }

    #[test]
    fn parses_real_fixtures() {
        let multi_json = include_str!("../../tests/fixtures/genius/bohemian_rhapsody_search.json");
        let payload: MultiSearchResponse = serde_json::from_str(multi_json).unwrap();
        let sections = payload.response.unwrap().sections.unwrap();
        let song_sec = sections
            .into_iter()
            .find(|s| s.section_type.as_deref() == Some("song"))
            .unwrap();
        let hits = song_sec.hits.unwrap();
        assert!(!hits.is_empty());
        assert_eq!(hits[0].result.title.as_deref(), Some("Bohemian Rhapsody"));

        let html = include_str!("../../tests/fixtures/genius/lyrics_container.html");
        let lyrics = extract_lyrics(html);
        assert!(!lyrics.is_empty());
    }

    #[test]
    fn parses_search_response_and_lyrics_containers() {
        let response: SearchResponse = serde_json::from_str(
            r#"{"response":{"hits":[{"result":{"url":"https://example.test/song","title":"Song 1","artist_names":"Artist 1"}}]}}"#,
        )
        .unwrap();
        assert_eq!(
            response.response.unwrap().hits[0].result.url,
            "https://example.test/song"
        );
        assert_eq!(
            extract_lyrics("<div data-lyrics-container='true'>Hello<br>World</div>"),
            "Hello\nWorld"
        );
    }

    #[test]
    fn cleans_excluded_header_elements_from_lyrics() {
        let snippet = r#"<div data-lyrics-container="true">
            <span data-exclude-from-selection="true">Contributor Notes</span>
            [Verse 1]<br>Line 1<br>Line 2
        </div>"#;
        assert_eq!(extract_lyrics(snippet), "[Verse 1]\nLine 1\nLine 2");
    }

    #[test]
    fn parses_multi_search_response() {
        let payload: MultiSearchResponse = serde_json::from_str(
            r#"{
                "response": {
                    "sections": [
                        {
                            "type": "top_hit",
                            "hits": []
                        },
                        {
                            "type": "song",
                            "hits": [
                                {
                                    "result": {
                                        "url": "https://genius.com/test1",
                                        "title": "First Song",
                                        "artist_names": "First Artist"
                                    }
                                },
                                {
                                    "result": {
                                        "url": "https://genius.com/test2",
                                        "title": "Second Song",
                                        "artist_names": "Second Artist"
                                    }
                                }
                            ]
                        }
                    ]
                }
            }"#,
        )
        .unwrap();

        let hits = payload
            .response
            .unwrap()
            .sections
            .unwrap()
            .into_iter()
            .find(|s| s.section_type.as_deref() == Some("song"))
            .unwrap()
            .hits
            .unwrap();

        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].result.title.as_deref(), Some("First Song"));
        assert_eq!(hits[0].result.artist_names.as_deref(), Some("First Artist"));
        assert_eq!(hits[1].result.title.as_deref(), Some("Second Song"));
    }

    #[test]
    #[ignore = "requires network"]
    fn live_genius_public_search() {
        let provider = GeniusProvider::new("").unwrap();
        let track = Track {
            audio_path: "test.mp3".to_string(),
            lrc_path: "test.lrc".to_string(),
            artist: "Lil Peep".to_string(),
            title: "Rockstar".to_string(),
            album: "".to_string(),
            duration_seconds: None,
            status: crate::model::LyricsStatus::Missing,
            mtime: None,
            last_checked: None,
            suspicious_reason: None,
            lyrics_offset_ms: 0,
            audit_approved: false,
        };
        let result = provider.search(&track).unwrap();
        assert!(!result.is_empty());
        let lyrics = &result[0];
        assert!(lyrics.plain.is_some());
        assert!(!lyrics.plain.as_ref().unwrap().is_empty());
    }

    #[test]
    fn test_malformed_genius_html_and_json() {
        // HTML without lyrics container
        let html_no_container = "<html><body><div>No lyrics here</div></body></html>";
        assert_eq!(extract_lyrics(html_no_container), "");

        // Empty HTML
        assert_eq!(extract_lyrics(""), "");

        // Corrupted HTML with unclosed tags and nested scripts
        let html_corrupted = "<div data-lyrics-container=\"true\"><script>var x = 1;</script>Line 1<br/>Line 2</div>";
        let extracted = extract_lyrics(html_corrupted);
        assert!(extracted.contains("Line 1"));

        // Malformed Search JSON
        let malformed_jsons = [
            "{}",
            r#"{"response": null}"#,
            r#"{"response": {"hits": null}}"#,
            r#"{"response": {"hits": []}}"#,
            r#"{"response": {"sections": [{"type": "other"}]}}"#,
        ];

        for json_str in &malformed_jsons {
            let _ = serde_json::from_str::<SearchResponse>(json_str);
            let _ = serde_json::from_str::<MultiSearchResponse>(json_str);
        }
    }
}
