//! Fallback album-tracklist sources used when MusicBrainz is unavailable or
//! has no release for an album. Keyless sources (Deezer, iTunes Search API,
//! QQ Music, JioSaavn) always run; token-gated catalogs (Discogs, Last.fm,
//! Genius, Musixmatch, Spotify) only run when their credential is configured.
//! Results are mapped onto the same [`MusicBrainzRelease`] shape so the
//! missing-track diff and tag matching work unchanged.

use crate::tags::{
    fetch_musicbrainz_release, musicbrainz_cache_get_at, musicbrainz_cache_path,
    musicbrainz_cache_put_at, unix_now, MusicBrainzRelease, MusicBrainzReleaseSummary,
    MusicBrainzReleaseTrack,
};
use serde_json::Value;
use std::time::Duration;

fn http_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent(concat!(
            "SyncedLyricsGUI/",
            env!("CARGO_PKG_VERSION"),
            " +https://github.com/Sandeep2062/Synced-Lyrics-GUI"
        ))
        .build()
        .map_err(|error| format!("HTTP client setup failed: {error}"))
}

fn get_json(
    url: &str,
    query: &[(&str, &str)],
    cache_key: &str,
    headers: &[(&str, &str)],
) -> Result<Value, String> {
    get_json_cacheable(url, query, cache_key, headers, |_| true)
}

/// Like [`get_json`], but only reads/writes the shared cache when `cacheable`
/// accepts the body. Musixmatch reports auth/rate-limit errors as HTTP 200
/// with a non-200 `status_code` inside the JSON, so those bodies must never
/// be cached (a bad key would otherwise keep failing for the cache TTL).
fn get_json_cacheable(
    url: &str,
    query: &[(&str, &str)],
    cache_key: &str,
    headers: &[(&str, &str)],
    cacheable: fn(&Value) -> bool,
) -> Result<Value, String> {
    let cache_path = musicbrainz_cache_path();
    let now = unix_now();
    if let Some(path) = cache_path.as_deref() {
        if let Some(body) = musicbrainz_cache_get_at(path, cache_key, now) {
            if cacheable(&body) {
                return Ok(body);
            }
        }
    }
    let client = http_client()?;
    let mut request = client.get(url).query(query);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = request
        .send()
        .map_err(|error| format!("Request failed: {}", error.without_url()))?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    let body: Value = response
        .json()
        .map_err(|error| format!("Reply was not JSON: {}", error.without_url()))?;
    if let Some(path) = cache_path.as_deref() {
        if cacheable(&body) {
            musicbrainz_cache_put_at(path, cache_key, &body, now);
        }
    }
    Ok(body)
}

fn json_text(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string()
}

fn year_from_date(value: &Value, key: &str) -> Option<u32> {
    value
        .get(key)
        .and_then(|v| v.as_str())
        .and_then(|date| date.get(0..4))
        .and_then(|year| year.parse::<u32>().ok())
}

/// Search Deezer albums by artist + album name.
pub fn search_deezer_albums(
    artist: &str,
    album: &str,
) -> Result<Vec<MusicBrainzReleaseSummary>, String> {
    let term = format!("{} {}", artist.trim(), album.trim())
        .trim()
        .to_string();
    if term.is_empty() {
        return Err("Enter an album name first, then search releases.".to_string());
    }
    let cache_key = format!("deezer:search:{}", term.to_lowercase());
    let body = get_json(
        "https://api.deezer.com/search/album",
        &[("q", term.as_str()), ("limit", "10")],
        &cache_key,
        &[],
    )?;
    Ok(parse_deezer_album_summaries(&body))
}

fn parse_deezer_album_summaries(body: &Value) -> Vec<MusicBrainzReleaseSummary> {
    let mut summaries = Vec::new();
    for item in body
        .get("data")
        .and_then(|d| d.as_array())
        .cloned()
        .unwrap_or_default()
    {
        let Some(id) = item.get("id").and_then(|v| v.as_u64()) else {
            continue;
        };
        let title = json_text(&item, "title");
        if title.trim().is_empty() {
            continue;
        }
        let artist_name = item
            .get("artist")
            .map(|a| json_text(a, "name"))
            .unwrap_or_default();
        summaries.push(MusicBrainzReleaseSummary {
            id: format!("deezer:{id}"),
            title,
            artist: artist_name,
            track_count: item
                .get("nb_tracks")
                .and_then(|v| v.as_u64())
                .map(|v| v as u32),
            status: "Deezer".to_string(),
            ..Default::default()
        });
    }
    summaries
}

/// Fetch one Deezer album with its full tracklist.
pub fn fetch_deezer_album(id: &str) -> Result<MusicBrainzRelease, String> {
    let id = id.trim().trim_start_matches("deezer:");
    if id.is_empty() {
        return Err("No Deezer album id to fetch.".to_string());
    }
    let album = get_json(
        &format!("https://api.deezer.com/album/{id}"),
        &[],
        &format!("deezer:album:{id}"),
        &[],
    )?;
    let tracks_body = get_json(
        &format!("https://api.deezer.com/album/{id}/tracks"),
        &[("limit", "200")],
        &format!("deezer:tracks:{id}"),
        &[],
    )?;
    parse_deezer_album(&album, &tracks_body, id)
}

fn parse_deezer_album(
    album: &Value,
    tracks_body: &Value,
    id: &str,
) -> Result<MusicBrainzRelease, String> {
    let title = json_text(album, "title");
    let artist = album
        .get("artist")
        .map(|a| json_text(a, "name"))
        .unwrap_or_default();
    let track_items = tracks_body
        .get("data")
        .and_then(|d| d.as_array())
        .cloned()
        .unwrap_or_default();
    if track_items.is_empty() {
        return Err("Deezer returned no tracks for this album.".to_string());
    }
    let disc_total = track_items
        .iter()
        .filter_map(|t| t.get("disk_number").and_then(|v| v.as_u64()))
        .max()
        .unwrap_or(1) as u32;
    let mut tracks = Vec::with_capacity(track_items.len());
    for (index, item) in track_items.iter().enumerate() {
        let position = item
            .get("track_position")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32)
            .unwrap_or(index as u32 + 1);
        let disc_number = item
            .get("disk_number")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32)
            .unwrap_or(1);
        let track_title = json_text(item, "title");
        let track_artist = item
            .get("artist")
            .map(|a| json_text(a, "name"))
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| artist.clone());
        let isrc = json_text(item, "isrc").trim().to_string();
        tracks.push(MusicBrainzReleaseTrack {
            disc_number,
            disc_total,
            position,
            number: position.to_string(),
            title: track_title,
            length_ms: item
                .get("duration")
                .and_then(|v| v.as_u64())
                .map(|secs| secs * 1000),
            artist: track_artist,
            isrcs: if isrc.is_empty() {
                Vec::new()
            } else {
                vec![isrc]
            },
            ..Default::default()
        });
    }
    let summary = MusicBrainzReleaseSummary {
        id: format!("deezer:{id}"),
        title,
        artist,
        year: year_from_date(album, "release_date"),
        track_count: Some(tracks.len() as u32),
        status: "Deezer".to_string(),
        ..Default::default()
    };
    Ok(MusicBrainzRelease { summary, tracks })
}

/// Search iTunes albums by artist + album name.
pub fn search_itunes_albums(
    artist: &str,
    album: &str,
) -> Result<Vec<MusicBrainzReleaseSummary>, String> {
    let term = format!("{} {}", artist.trim(), album.trim())
        .trim()
        .to_string();
    if term.is_empty() {
        return Err("Enter an album name first, then search releases.".to_string());
    }
    let cache_key = format!("itunes:search:{}", term.to_lowercase());
    let body = get_json(
        "https://itunes.apple.com/search",
        &[
            ("term", term.as_str()),
            ("entity", "album"),
            ("limit", "10"),
        ],
        &cache_key,
        &[],
    )?;
    Ok(parse_itunes_album_summaries(&body))
}

fn parse_itunes_album_summaries(body: &Value) -> Vec<MusicBrainzReleaseSummary> {
    let mut summaries = Vec::new();
    for item in body
        .get("results")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default()
    {
        let Some(id) = item.get("collectionId").and_then(|v| v.as_u64()) else {
            continue;
        };
        let title = json_text(&item, "collectionName");
        if title.trim().is_empty() {
            continue;
        }
        summaries.push(MusicBrainzReleaseSummary {
            id: format!("itunes:{id}"),
            title,
            artist: json_text(&item, "artistName"),
            year: year_from_date(&item, "releaseDate"),
            track_count: item
                .get("trackCount")
                .and_then(|v| v.as_u64())
                .map(|v| v as u32),
            status: "iTunes".to_string(),
            ..Default::default()
        });
    }
    summaries
}

/// Fetch one iTunes album with its full tracklist.
pub fn fetch_itunes_album(id: &str) -> Result<MusicBrainzRelease, String> {
    let id = id.trim().trim_start_matches("itunes:");
    if id.is_empty() {
        return Err("No iTunes album id to fetch.".to_string());
    }
    let body = get_json(
        "https://itunes.apple.com/lookup",
        &[("id", id), ("entity", "song"), ("limit", "200")],
        &format!("itunes:lookup:{id}"),
        &[],
    )?;
    parse_itunes_album(&body, id)
}

fn parse_itunes_album(body: &Value, id: &str) -> Result<MusicBrainzRelease, String> {
    let results = body
        .get("results")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default();
    let mut collection_title = String::new();
    let mut collection_artist = String::new();
    let mut year = None;
    for item in &results {
        if item.get("wrapperType").and_then(|v| v.as_str()) == Some("collection") {
            collection_title = json_text(item, "collectionName");
            collection_artist = json_text(item, "artistName");
            year = year_from_date(item, "releaseDate");
        }
    }
    let mut disc_total = 1u32;
    let mut tracks = Vec::new();
    for item in &results {
        if item.get("wrapperType").and_then(|v| v.as_str()) != Some("track") {
            continue;
        }
        let position = item
            .get("trackNumber")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32)
            .unwrap_or(0);
        let disc_number = item
            .get("discNumber")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32)
            .unwrap_or(1);
        disc_total = disc_total.max(
            item.get("discCount")
                .and_then(|v| v.as_u64())
                .map(|v| v as u32)
                .unwrap_or(1),
        );
        let title = json_text(item, "trackName");
        let artist_name = json_text(item, "artistName");
        if collection_title.is_empty() {
            collection_title = json_text(item, "collectionName");
        }
        if collection_artist.is_empty() {
            collection_artist = artist_name.clone();
        }
        tracks.push(MusicBrainzReleaseTrack {
            disc_number,
            disc_total,
            position,
            number: position.to_string(),
            title,
            length_ms: item.get("trackTimeMillis").and_then(|v| v.as_u64()),
            artist: artist_name,
            ..Default::default()
        });
    }
    if tracks.is_empty() {
        return Err("iTunes returned no tracks for this album.".to_string());
    }
    for track in &mut tracks {
        track.disc_total = disc_total;
    }
    let summary = MusicBrainzReleaseSummary {
        id: format!("itunes:{id}"),
        title: collection_title,
        artist: collection_artist,
        year,
        track_count: Some(tracks.len() as u32),
        status: "iTunes".to_string(),
        ..Default::default()
    };
    Ok(MusicBrainzRelease { summary, tracks })
}

/// Search QQ Music albums by artist + album name.
pub fn search_qq_albums(
    artist: &str,
    album: &str,
) -> Result<Vec<MusicBrainzReleaseSummary>, String> {
    let term = format!("{} {}", artist.trim(), album.trim())
        .trim()
        .to_string();
    if term.is_empty() {
        return Err("Enter an album name first, then search releases.".to_string());
    }
    let cache_key = format!("qq:search:{}", term.to_lowercase());
    let body = get_json(
        "https://c.y.qq.com/soso/fcgi-bin/client_search_cp",
        &[
            ("p", "1"),
            ("n", "10"),
            ("w", term.as_str()),
            ("t", "8"),
            ("format", "json"),
        ],
        &cache_key,
        &[("Referer", "https://y.qq.com/")],
    )?;
    Ok(parse_qq_album_summaries(&body))
}

fn parse_qq_album_summaries(body: &Value) -> Vec<MusicBrainzReleaseSummary> {
    let mut summaries = Vec::new();
    for item in body
        .get("data")
        .and_then(|d| d.get("album"))
        .and_then(|a| a.get("list"))
        .and_then(|l| l.as_array())
        .cloned()
        .unwrap_or_default()
    {
        let Some(mid) = item.get("albumMID").and_then(|v| v.as_str()) else {
            continue;
        };
        if mid.trim().is_empty() {
            continue;
        }
        let title = json_text(&item, "albumName");
        if title.trim().is_empty() {
            continue;
        }
        summaries.push(MusicBrainzReleaseSummary {
            id: format!("qq:{mid}"),
            title,
            artist: json_text(&item, "singerName"),
            year: year_from_date(&item, "publicTime").filter(|year| *year > 0),
            track_count: item
                .get("song_count")
                .and_then(|v| v.as_u64())
                .map(|v| v as u32),
            status: "QQ Music".to_string(),
            ..Default::default()
        });
    }
    summaries
}

/// Fetch one QQ Music album with its full tracklist.
pub fn fetch_qq_album(id: &str) -> Result<MusicBrainzRelease, String> {
    let id = id.trim().trim_start_matches("qq:");
    if id.is_empty() {
        return Err("No QQ Music album id to fetch.".to_string());
    }
    let body = get_json(
        "https://c.y.qq.com/v8/fcg-bin/fcg_v8_album_info_cp.fcg",
        &[
            ("albummid", id),
            ("format", "json"),
            ("inCharset", "utf8"),
            ("outCharset", "utf-8"),
        ],
        &format!("qq:album:{id}"),
        &[("Referer", "https://y.qq.com/")],
    )?;
    parse_qq_album(&body, id)
}

fn parse_qq_album(body: &Value, id: &str) -> Result<MusicBrainzRelease, String> {
    let data = body
        .get("data")
        .filter(|d| d.is_object())
        .ok_or_else(|| "QQ Music returned no album data.".to_string())?;
    let items = data
        .get("list")
        .and_then(|l| l.as_array())
        .cloned()
        .unwrap_or_default();
    if items.is_empty() {
        return Err("QQ Music returned no tracks for this album.".to_string());
    }
    let title = json_text(data, "name");
    let artist = json_text(data, "singername");
    let year = year_from_date(data, "aDate").filter(|year| *year > 0);
    let mut disc_total = 1u32;
    let mut tracks = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        // QQ's `cdIdx` is the 0-based disc index and `belongCD` the 1-based
        // track number across the album.
        let disc_number = item
            .get("cdIdx")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32 + 1)
            .unwrap_or(1);
        disc_total = disc_total.max(disc_number);
        let position = item
            .get("belongCD")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32)
            .filter(|v| *v > 0)
            .unwrap_or(index as u32 + 1);
        let track_artist = item
            .get("singer")
            .and_then(|s| s.as_array())
            .map(|singers| {
                singers
                    .iter()
                    .filter_map(|s| s.get("name").and_then(|n| n.as_str()))
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| artist.clone());
        tracks.push(MusicBrainzReleaseTrack {
            disc_number,
            disc_total,
            position,
            number: position.to_string(),
            title: json_text(item, "songname"),
            length_ms: item
                .get("interval")
                .and_then(|v| v.as_u64())
                .filter(|secs| *secs > 0)
                .map(|secs| secs * 1000),
            artist: track_artist,
            ..Default::default()
        });
    }
    for track in &mut tracks {
        track.disc_total = disc_total;
    }
    let summary = MusicBrainzReleaseSummary {
        id: format!("qq:{id}"),
        title,
        artist,
        year,
        track_count: Some(tracks.len() as u32),
        status: "QQ Music".to_string(),
        ..Default::default()
    };
    Ok(MusicBrainzRelease { summary, tracks })
}

/// Search JioSaavn albums by artist + album name.
pub fn search_jiosaavn_albums(
    artist: &str,
    album: &str,
) -> Result<Vec<MusicBrainzReleaseSummary>, String> {
    let term = format!("{} {}", artist.trim(), album.trim())
        .trim()
        .to_string();
    if term.is_empty() {
        return Err("Enter an album name first, then search releases.".to_string());
    }
    let cache_key = format!("jiosaavn:search:{}", term.to_lowercase());
    let body = get_json(
        "https://www.jiosaavn.com/api.php",
        &[
            ("__call", "search.getAlbumResults"),
            ("q", term.as_str()),
            ("_format", "json"),
            ("_marker", "0"),
            ("api_version", "4"),
            ("ctx", "web6dot0"),
            ("n", "10"),
            ("p", "1"),
        ],
        &cache_key,
        &[],
    )?;
    Ok(parse_jiosaavn_album_summaries(&body))
}

fn parse_jiosaavn_album_summaries(body: &Value) -> Vec<MusicBrainzReleaseSummary> {
    let mut summaries = Vec::new();
    for item in body
        .get("results")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default()
    {
        let Some(id) = item.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        if id.trim().is_empty() {
            continue;
        }
        let title = decode_html_entities(&json_text(&item, "title"));
        if title.trim().is_empty() {
            continue;
        }
        let track_count = item
            .get("more_info")
            .and_then(|m| m.get("song_count"))
            .and_then(|v| {
                v.as_u64()
                    .map(|n| n as u32)
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u32>().ok()))
            });
        summaries.push(MusicBrainzReleaseSummary {
            id: format!("jiosaavn:{id}"),
            title,
            artist: decode_html_entities(&json_text(&item, "subtitle")),
            year: year_from_any(item.get("year")),
            track_count,
            status: "JioSaavn".to_string(),
            ..Default::default()
        });
    }
    summaries
}

/// Fetch one JioSaavn album with its full tracklist.
pub fn fetch_jiosaavn_album(id: &str) -> Result<MusicBrainzRelease, String> {
    let id = id.trim().trim_start_matches("jiosaavn:");
    if id.is_empty() {
        return Err("No JioSaavn album id to fetch.".to_string());
    }
    let body = get_json(
        "https://www.jiosaavn.com/api.php",
        &[
            ("__call", "content.getAlbumDetails"),
            ("albumid", id),
            ("_format", "json"),
            ("_marker", "0"),
            ("api_version", "4"),
            ("ctx", "web6dot0"),
        ],
        &format!("jiosaavn:album:{id}"),
        &[],
    )?;
    parse_jiosaavn_album(&body, id)
}

fn parse_jiosaavn_album(body: &Value, id: &str) -> Result<MusicBrainzRelease, String> {
    let items = body
        .get("list")
        .and_then(|l| l.as_array())
        .cloned()
        .unwrap_or_default();
    if items.is_empty() {
        return Err("JioSaavn returned no tracks for this album.".to_string());
    }
    let title = decode_html_entities(&json_text(body, "title"));
    let artist = decode_html_entities(&json_text(body, "subtitle"));
    let year = year_from_any(body.get("year"));
    let mut tracks = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let position = index as u32 + 1;
        let more = item.get("more_info");
        let track_artist = more
            .and_then(|m| m.get("artistMap"))
            .and_then(|m| m.get("primary_artists"))
            .and_then(|a| a.as_array())
            .map(|artists| {
                artists
                    .iter()
                    .filter_map(|a| a.get("name").and_then(|n| n.as_str()))
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| artist.clone());
        let length_ms = more
            .and_then(|m| m.get("duration"))
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
            })
            .filter(|secs| *secs > 0)
            .map(|secs| secs * 1000);
        tracks.push(MusicBrainzReleaseTrack {
            disc_number: 1,
            disc_total: 1,
            position,
            number: position.to_string(),
            title: decode_html_entities(&json_text(item, "title")),
            length_ms,
            artist: track_artist,
            ..Default::default()
        });
    }
    let summary = MusicBrainzReleaseSummary {
        id: format!("jiosaavn:{id}"),
        title,
        artist,
        year,
        track_count: Some(tracks.len() as u32),
        status: "JioSaavn".to_string(),
        ..Default::default()
    };
    Ok(MusicBrainzRelease { summary, tracks })
}

fn year_from_any(value: Option<&Value>) -> Option<u32> {
    let value = value?;
    value
        .as_u64()
        .map(|v| v as u32)
        .or_else(|| value.as_str().and_then(|s| s.trim().parse::<u32>().ok()))
        .filter(|year| *year > 0)
}

fn decode_html_entities(text: &str) -> String {
    text.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#039;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

/// Optional API credentials for the token-gated album catalogs. Every field
/// is empty by default; a catalog only runs when its credential is set, so
/// the missing-track search keeps working with or without any of them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AlbumSourceCredentials {
    pub discogs_token: String,
    pub lastfm_api_key: String,
    pub genius_token: String,
    pub musixmatch_api_key: String,
    pub spotify_client_id: String,
    pub spotify_client_secret: String,
}

impl AlbumSourceCredentials {
    /// Credentials from the saved app settings (empty fields stay empty).
    pub fn from_settings(settings: &crate::config::AppSettings) -> Self {
        Self {
            discogs_token: settings.discogs_token.trim().to_string(),
            lastfm_api_key: settings.lastfm_api_key.trim().to_string(),
            genius_token: settings.genius_api_token.trim().to_string(),
            musixmatch_api_key: settings.musixmatch_api_key.trim().to_string(),
            spotify_client_id: settings.spotify_client_id.trim().to_string(),
            spotify_client_secret: settings.spotify_client_secret.trim().to_string(),
        }
    }

    pub fn discogs_configured(&self) -> bool {
        !self.discogs_token.trim().is_empty()
    }

    pub fn lastfm_configured(&self) -> bool {
        !self.lastfm_api_key.trim().is_empty()
    }

    pub fn genius_configured(&self) -> bool {
        !self.genius_token.trim().is_empty()
    }

    pub fn musixmatch_configured(&self) -> bool {
        !self.musixmatch_api_key.trim().is_empty()
    }

    pub fn spotify_configured(&self) -> bool {
        !self.spotify_client_id.trim().is_empty() && !self.spotify_client_secret.trim().is_empty()
    }
}

/// Labels of every catalog the missing-track search will try with these
/// credentials: the keyless sources always, plus each token-gated catalog
/// whose credential is configured.
pub fn active_album_source_labels(credentials: &AlbumSourceCredentials) -> Vec<&'static str> {
    let mut labels = vec!["MusicBrainz", "Deezer", "iTunes", "QQ Music", "JioSaavn"];
    if credentials.discogs_configured() {
        labels.push("Discogs");
    }
    if credentials.lastfm_configured() {
        labels.push("Last.fm");
    }
    if credentials.genius_configured() {
        labels.push("Genius");
    }
    if credentials.musixmatch_configured() {
        labels.push("Musixmatch");
    }
    if credentials.spotify_configured() {
        labels.push("Spotify");
    }
    labels
}

/// Result of checking one configured credential against its provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumSourceCheck {
    pub source: &'static str,
    pub ok: bool,
    pub message: String,
}

/// Check every configured token-gated catalog credential with a lightweight
/// API call. Unconfigured sources are skipped (not included in the result).
pub fn validate_album_source_credentials(
    credentials: &AlbumSourceCredentials,
) -> Vec<AlbumSourceCheck> {
    let mut checks = Vec::new();
    if credentials.discogs_configured() {
        checks.push(check_result(
            "Discogs",
            validate_discogs_token(&credentials.discogs_token),
        ));
    }
    if credentials.lastfm_configured() {
        checks.push(check_result(
            "Last.fm",
            validate_lastfm_api_key(&credentials.lastfm_api_key),
        ));
    }
    if credentials.genius_configured() {
        checks.push(check_result(
            "Genius",
            validate_genius_token(&credentials.genius_token),
        ));
    }
    if credentials.musixmatch_configured() {
        checks.push(check_result(
            "Musixmatch",
            validate_musixmatch_api_key(&credentials.musixmatch_api_key),
        ));
    }
    if credentials.spotify_configured() {
        checks.push(check_result(
            "Spotify",
            validate_spotify_credentials(
                &credentials.spotify_client_id,
                &credentials.spotify_client_secret,
            ),
        ));
    }
    checks
}

fn check_result(source: &'static str, result: Result<(), String>) -> AlbumSourceCheck {
    match result {
        Ok(()) => AlbumSourceCheck {
            source,
            ok: true,
            message: "verified".to_string(),
        },
        Err(message) => AlbumSourceCheck {
            source,
            ok: false,
            message,
        },
    }
}

/// Uncached GET returning the HTTP status, parsed JSON body (or Null), and
/// the raw response text. Used only by credential validation so a bad key is
/// reported immediately; some providers (Spotify) send plain-text errors.
fn probe_json(
    url: &str,
    query: &[(&str, &str)],
    headers: &[(&str, &str)],
) -> Result<(u16, Value, String), String> {
    let client = http_client()?;
    let mut request = client.get(url).query(query);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = request
        .send()
        .map_err(|error| format!("Request failed: {}", error.without_url()))?;
    let status = response.status().as_u16();
    let text = response.text().unwrap_or_default();
    let body = serde_json::from_str::<Value>(&text).unwrap_or(Value::Null);
    Ok((status, body, text))
}

fn validate_discogs_token(token: &str) -> Result<(), String> {
    let token = token.trim();
    if token.is_empty() {
        return Err("Discogs token is not configured.".to_string());
    }
    let (status, _, _) = probe_json(
        "https://api.discogs.com/database/search",
        &[
            ("type", "release"),
            ("q", "test"),
            ("per_page", "1"),
            ("token", token),
        ],
        &[],
    )?;
    match status {
        200 => Ok(()),
        401 | 403 => Err("Discogs rejected the token.".to_string()),
        429 => Err("Discogs rate limit reached — try again in a minute.".to_string()),
        other => Err(format!("Discogs returned HTTP {other}.")),
    }
}

fn validate_lastfm_api_key(api_key: &str) -> Result<(), String> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err("Last.fm API key is not configured.".to_string());
    }
    let (status, body, _) = probe_json(
        "https://ws.audioscrobbler.com/2.0/",
        &[
            ("method", "album.search"),
            ("album", "test"),
            ("api_key", api_key),
            ("format", "json"),
            ("limit", "1"),
        ],
        &[],
    )?;
    if let Some(error) = body.get("error").and_then(|v| v.as_u64()) {
        return Err(match error {
            10 => "Last.fm rejected the API key.".to_string(),
            26 => "Last.fm suspended this API key.".to_string(),
            29 => "Last.fm rate limit reached — try again later.".to_string(),
            33 => "Last.fm requires Last.fm Pro on the key owner's account — free keys can't use album lookups.".to_string(),
            other => format!("Last.fm returned error {other}."),
        });
    }
    match status {
        200 => Ok(()),
        403 => Err("Last.fm rejected the API key.".to_string()),
        other => Err(format!("Last.fm returned HTTP {other}.")),
    }
}

/// Map a Last.fm API error body to a user-facing message. Error 33 means the
/// key owner lacks an active Last.fm Pro subscription (required since
/// December 2026 for new keys and every non-scrobbling method).
fn lastfm_error_message(error: u64, message: &str) -> String {
    if error == 33 {
        return "Last.fm requires Last.fm Pro on the key owner's account — free keys can't use album lookups."
            .to_string();
    }
    if message.trim().is_empty() {
        format!("Last.fm returned error {error}.")
    } else {
        format!("Last.fm error: {message}")
    }
}

fn validate_genius_token(token: &str) -> Result<(), String> {
    let token = token.trim();
    if token.is_empty() {
        return Err("Genius token is not configured.".to_string());
    }
    let auth = format!("Bearer {token}");
    let (status, _, _) = probe_json(
        "https://api.genius.com/search",
        &[("q", "test")],
        &[("Authorization", auth.as_str())],
    )?;
    match status {
        200 => Ok(()),
        401 => Err("Genius rejected the access token.".to_string()),
        403 => Err("Genius denied access for this token.".to_string()),
        429 => Err("Genius rate limit reached — try again later.".to_string()),
        other => Err(format!("Genius returned HTTP {other}.")),
    }
}

fn validate_musixmatch_api_key(api_key: &str) -> Result<(), String> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err("Musixmatch API key is not configured.".to_string());
    }
    let (status, body, _) = probe_json(
        "https://api.musixmatch.com/ws/1.1/artist.search",
        &[
            ("q_artist", "test"),
            ("page_size", "1"),
            ("apikey", api_key),
            ("format", "json"),
        ],
        &[],
    )?;
    if status != 200 {
        return Err(match status {
            401 | 403 => "Musixmatch rejected the API key.".to_string(),
            429 => "Musixmatch rate limit reached — try again later.".to_string(),
            other => format!("Musixmatch returned HTTP {other}."),
        });
    }
    match musixmatch_status(&body) {
        200 | 404 => Ok(()),
        other => Err(musixmatch_status_error(other)),
    }
}

fn validate_spotify_credentials(client_id: &str, client_secret: &str) -> Result<(), String> {
    let client_id = client_id.trim();
    let client_secret = client_secret.trim();
    if client_id.is_empty() || client_secret.is_empty() {
        return Err("Spotify client credentials are not configured.".to_string());
    }
    clear_spotify_token();
    let token = spotify_access_token(client_id, client_secret)?;
    let auth = format!("Bearer {token}");
    let (status, body, raw_text) = probe_json(
        "https://api.spotify.com/v1/search",
        &[("q", "test"), ("type", "album"), ("limit", "1")],
        &[("Authorization", auth.as_str())],
    )?;
    if status == 200 {
        return Ok(());
    }
    Err(spotify_error_from_response(status, &body, &raw_text))
}

/// Map a non-200 Spotify Web API reply to a user-facing error. Spotify sends
/// JSON errors for most failures but plain text for the Premium block, so both
/// the parsed body and the raw response text are inspected.
fn spotify_error_from_response(status: u16, body: &Value, raw_text: &str) -> String {
    let json_message = body
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(|m| m.as_str())
        .unwrap_or_default();
    let message = if json_message.trim().is_empty() {
        raw_text.trim()
    } else {
        json_message.trim()
    };
    if message.to_lowercase().contains("premium") {
        return "Spotify requires the app owner to have Spotify Premium — the Web API is blocked for free accounts."
            .to_string();
    }
    match status {
        401 => "Spotify rejected the access token.".to_string(),
        403 => {
            if message.is_empty() {
                "Spotify denied access for this app.".to_string()
            } else {
                let snippet: String = message.chars().take(200).collect();
                format!("Spotify: {snippet}")
            }
        }
        429 => "Spotify rate limit reached — try again later.".to_string(),
        other => format!("Spotify returned HTTP {other}."),
    }
}

fn encode_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn decode_component(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
            if let Some(byte) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn json_array_or_single(value: Option<&Value>) -> Vec<Value> {
    match value {
        Some(Value::Array(items)) => items.clone(),
        Some(item @ Value::Object(_)) => vec![item.clone()],
        _ => Vec::new(),
    }
}

fn year_from_text(text: &str) -> Option<u32> {
    text.split(|ch: char| !ch.is_ascii_digit())
        .filter(|token| token.len() == 4)
        .filter_map(|token| token.parse::<u32>().ok())
        .find(|year| (1900..=2100).contains(year))
}

fn strip_trailing_number_suffix(name: &str) -> String {
    let trimmed = name.trim();
    if let Some(open) = trimmed.rfind(" (") {
        if trimmed.ends_with(')') {
            let inner = &trimmed[open + 2..trimmed.len() - 1];
            if !inner.is_empty() && inner.chars().all(|ch| ch.is_ascii_digit()) {
                return trimmed[..open].trim().to_string();
            }
        }
    }
    trimmed.to_string()
}

fn parse_duration_ms(duration: &str) -> Option<u64> {
    let duration = duration.trim();
    if duration.is_empty() {
        return None;
    }
    let mut seconds = 0u64;
    let mut parts = 0usize;
    for part in duration.split(':') {
        let value = part.trim().parse::<u64>().ok()?;
        seconds = seconds.checked_mul(60)?.checked_add(value)?;
        parts += 1;
    }
    if parts == 0 || seconds == 0 {
        return None;
    }
    Some(seconds * 1000)
}

fn parse_discogs_position(position: &str) -> Option<(u32, u32)> {
    let position = position.trim();
    if position.is_empty() {
        return None;
    }
    if let Some((disc, track)) = position.split_once('-') {
        if let (Ok(disc), Ok(track)) = (disc.trim().parse::<u32>(), track.trim().parse::<u32>()) {
            if disc > 0 && track > 0 {
                return Some((disc, track));
            }
        }
    }
    let digits_start = position.find(|ch: char| ch.is_ascii_digit())?;
    let (prefix, digits) = position.split_at(digits_start);
    let track = digits.trim().parse::<u32>().ok().filter(|v| *v > 0)?;
    if prefix.is_empty() {
        return Some((1, track));
    }
    let mut disc = 0u32;
    for ch in prefix.chars() {
        let upper = ch.to_ascii_uppercase();
        if !upper.is_ascii_uppercase() {
            return Some((1, track));
        }
        disc = disc * 26 + (upper as u32 - 'A' as u32 + 1);
    }
    Some((disc.max(1), track))
}

/// Search Discogs releases by artist + album name. Requires a free Discogs
/// API token; returns an error before any network call when it is empty.
pub fn search_discogs_albums(
    artist: &str,
    album: &str,
    token: &str,
) -> Result<Vec<MusicBrainzReleaseSummary>, String> {
    let token = token.trim();
    if token.is_empty() {
        return Err("Discogs token is not configured.".to_string());
    }
    let artist = artist.trim();
    let album = album.trim();
    if artist.is_empty() && album.is_empty() {
        return Err("Enter an album name first, then search releases.".to_string());
    }
    let cache_key = format!(
        "discogs:search:{}|{}",
        artist.to_lowercase(),
        album.to_lowercase()
    );
    let mut query: Vec<(&str, &str)> = vec![("type", "release"), ("per_page", "10")];
    if !artist.is_empty() {
        query.push(("artist", artist));
    }
    if !album.is_empty() {
        query.push(("release_title", album));
    }
    query.push(("token", token));
    let body = get_json(
        "https://api.discogs.com/database/search",
        &query,
        &cache_key,
        &[],
    )?;
    Ok(parse_discogs_album_summaries(&body))
}

fn parse_discogs_album_summaries(body: &Value) -> Vec<MusicBrainzReleaseSummary> {
    let mut summaries = Vec::new();
    for item in body
        .get("results")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default()
    {
        let Some(id) = item.get("id").and_then(|v| v.as_u64()) else {
            continue;
        };
        let raw_title = json_text(&item, "title");
        let (artist, title) = match raw_title.split_once(" - ") {
            Some((artist, title)) => (
                strip_trailing_number_suffix(artist.trim()),
                title.trim().to_string(),
            ),
            None => (String::new(), raw_title.trim().to_string()),
        };
        if title.is_empty() {
            continue;
        }
        summaries.push(MusicBrainzReleaseSummary {
            id: format!("discogs:{id}"),
            title,
            artist,
            year: year_from_any(item.get("year")),
            track_count: None,
            status: "Discogs".to_string(),
            ..Default::default()
        });
    }
    summaries
}

/// Fetch one Discogs release with its full tracklist.
pub fn fetch_discogs_album(id: &str, token: &str) -> Result<MusicBrainzRelease, String> {
    let token = token.trim();
    if token.is_empty() {
        return Err("Discogs token is not configured.".to_string());
    }
    let id = id.trim().trim_start_matches("discogs:");
    if id.is_empty() {
        return Err("No Discogs release id to fetch.".to_string());
    }
    let body = get_json(
        &format!("https://api.discogs.com/releases/{id}"),
        &[("token", token)],
        &format!("discogs:release:{id}"),
        &[],
    )?;
    parse_discogs_album(&body, id)
}

fn parse_discogs_album(body: &Value, id: &str) -> Result<MusicBrainzRelease, String> {
    let title = json_text(body, "title");
    let artist = {
        let sort = json_text(body, "artists_sort");
        if !sort.trim().is_empty() {
            strip_trailing_number_suffix(sort.trim())
        } else {
            body.get("artists")
                .and_then(|a| a.as_array())
                .map(|artists| {
                    artists
                        .iter()
                        .filter_map(|a| a.get("name").and_then(|n| n.as_str()))
                        .map(|name| strip_trailing_number_suffix(name.trim()))
                        .filter(|name| !name.is_empty())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default()
        }
    };
    let year = year_from_any(body.get("year"));
    let items = body
        .get("tracklist")
        .and_then(|t| t.as_array())
        .cloned()
        .unwrap_or_default();
    let mut tracks = Vec::new();
    let mut disc_total = 1u32;
    for (index, item) in items.iter().enumerate() {
        if item.get("type_").and_then(|v| v.as_str()) != Some("track") {
            continue;
        }
        let track_title = json_text(item, "title");
        if track_title.trim().is_empty() {
            continue;
        }
        let (disc_number, position) =
            parse_discogs_position(&json_text(item, "position")).unwrap_or((1, index as u32 + 1));
        disc_total = disc_total.max(disc_number);
        let track_artist = item
            .get("artists")
            .and_then(|a| a.as_array())
            .map(|artists| {
                artists
                    .iter()
                    .filter_map(|a| a.get("name").and_then(|n| n.as_str()))
                    .map(|name| strip_trailing_number_suffix(name.trim()))
                    .filter(|name| !name.is_empty())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| artist.clone());
        tracks.push(MusicBrainzReleaseTrack {
            disc_number,
            disc_total,
            position,
            number: position.to_string(),
            title: track_title,
            length_ms: parse_duration_ms(&json_text(item, "duration")),
            artist: track_artist,
            ..Default::default()
        });
    }
    if tracks.is_empty() {
        return Err("Discogs returned no tracks for this release.".to_string());
    }
    for track in &mut tracks {
        track.disc_total = disc_total;
    }
    let summary = MusicBrainzReleaseSummary {
        id: format!("discogs:{id}"),
        title,
        artist,
        year,
        track_count: Some(tracks.len() as u32),
        status: "Discogs".to_string(),
        ..Default::default()
    };
    Ok(MusicBrainzRelease { summary, tracks })
}

/// Search Last.fm albums by artist + album name. Requires a free Last.fm API
/// key; returns an error before any network call when it is empty.
pub fn search_lastfm_albums(
    artist: &str,
    album: &str,
    api_key: &str,
) -> Result<Vec<MusicBrainzReleaseSummary>, String> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err("Last.fm API key is not configured.".to_string());
    }
    let artist = artist.trim();
    let album = album.trim();
    if artist.is_empty() && album.is_empty() {
        return Err("Enter an album name first, then search releases.".to_string());
    }
    let combined = format!("{artist} {album}").trim().to_string();
    let mut summaries = lastfm_album_search(&combined, api_key)?;
    if summaries.is_empty() && !artist.is_empty() && !album.is_empty() {
        summaries = lastfm_album_search(album, api_key)?;
    }
    Ok(summaries)
}

fn lastfm_cacheable(body: &Value) -> bool {
    body.get("error").is_none()
}

fn lastfm_album_search(
    term: &str,
    api_key: &str,
) -> Result<Vec<MusicBrainzReleaseSummary>, String> {
    let cache_key = format!("lastfm:search:{}", term.to_lowercase());
    let body = get_json_cacheable(
        "https://ws.audioscrobbler.com/2.0/",
        &[
            ("method", "album.search"),
            ("album", term),
            ("api_key", api_key),
            ("format", "json"),
            ("limit", "10"),
        ],
        &cache_key,
        &[],
        lastfm_cacheable,
    )?;
    if let Some(error) = body.get("error") {
        let message = json_text(&body, "message");
        return Err(lastfm_error_message(error.as_u64().unwrap_or(0), &message));
    }
    Ok(parse_lastfm_album_summaries(&body))
}

fn parse_lastfm_album_summaries(body: &Value) -> Vec<MusicBrainzReleaseSummary> {
    let mut summaries = Vec::new();
    let mut seen: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
    for item in json_array_or_single(
        body.get("results")
            .and_then(|r| r.get("albummatches"))
            .and_then(|m| m.get("album")),
    ) {
        let title = json_text(&item, "name");
        let artist = json_text(&item, "artist");
        if title.trim().is_empty() || artist.trim().is_empty() {
            continue;
        }
        if !seen.insert((artist.to_lowercase(), title.to_lowercase())) {
            continue;
        }
        summaries.push(MusicBrainzReleaseSummary {
            id: format!(
                "lastfm:{}|{}",
                encode_component(artist.trim()),
                encode_component(title.trim())
            ),
            title,
            artist,
            year: None,
            track_count: None,
            status: "Last.fm".to_string(),
            ..Default::default()
        });
    }
    summaries
}

/// Fetch one Last.fm album with its full tracklist.
pub fn fetch_lastfm_album(id: &str, api_key: &str) -> Result<MusicBrainzRelease, String> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err("Last.fm API key is not configured.".to_string());
    }
    let rest = id.trim().trim_start_matches("lastfm:");
    let (artist, album) = rest
        .split_once('|')
        .map(|(artist, album)| (decode_component(artist), decode_component(album)))
        .ok_or_else(|| "No Last.fm album to fetch.".to_string())?;
    let artist = artist.trim().to_string();
    let album = album.trim().to_string();
    if artist.is_empty() || album.is_empty() {
        return Err("No Last.fm album to fetch.".to_string());
    }
    let cache_key = format!(
        "lastfm:album:{}|{}",
        artist.to_lowercase(),
        album.to_lowercase()
    );
    let body = get_json_cacheable(
        "https://ws.audioscrobbler.com/2.0/",
        &[
            ("method", "album.getinfo"),
            ("artist", artist.as_str()),
            ("album", album.as_str()),
            ("api_key", api_key),
            ("format", "json"),
        ],
        &cache_key,
        &[],
        lastfm_cacheable,
    )?;
    if let Some(error) = body.get("error") {
        let message = json_text(&body, "message");
        return Err(lastfm_error_message(error.as_u64().unwrap_or(0), &message));
    }
    parse_lastfm_album(&body, &artist, &album)
}

fn parse_lastfm_album(
    body: &Value,
    fallback_artist: &str,
    fallback_title: &str,
) -> Result<MusicBrainzRelease, String> {
    let album = body
        .get("album")
        .filter(|a| a.is_object())
        .ok_or_else(|| "Last.fm returned no album data.".to_string())?;
    let title = {
        let name = json_text(album, "name");
        if name.trim().is_empty() {
            fallback_title.to_string()
        } else {
            name
        }
    };
    let artist = {
        let name = json_text(album, "artist");
        if name.trim().is_empty() {
            fallback_artist.to_string()
        } else {
            name
        }
    };
    let year = album
        .get("releasedate")
        .and_then(|v| v.as_str())
        .and_then(year_from_text)
        .or_else(|| {
            album
                .get("wiki")
                .and_then(|w| w.get("published"))
                .and_then(|v| v.as_str())
                .and_then(year_from_text)
        });
    let items = json_array_or_single(album.get("tracks").and_then(|t| t.get("track")));
    let mut tracks = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let track_title = json_text(item, "name");
        if track_title.trim().is_empty() {
            continue;
        }
        let position = item
            .get("@attr")
            .and_then(|a| a.get("rank"))
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
            })
            .map(|v| v as u32)
            .filter(|v| *v > 0)
            .unwrap_or(index as u32 + 1);
        let track_artist = item
            .get("artist")
            .map(|value| match value {
                Value::String(name) => name.trim().to_string(),
                Value::Object(_) => json_text(value, "name"),
                _ => String::new(),
            })
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| artist.clone());
        let length_ms = item
            .get("duration")
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
            })
            .filter(|secs| *secs > 0)
            .map(|secs| secs * 1000);
        tracks.push(MusicBrainzReleaseTrack {
            disc_number: 1,
            disc_total: 1,
            position,
            number: position.to_string(),
            title: track_title,
            length_ms,
            artist: track_artist,
            ..Default::default()
        });
    }
    if tracks.is_empty() {
        return Err("Last.fm returned no tracks for this album.".to_string());
    }
    let summary = MusicBrainzReleaseSummary {
        id: format!(
            "lastfm:{}|{}",
            encode_component(artist.trim()),
            encode_component(title.trim())
        ),
        title,
        artist,
        year,
        track_count: Some(tracks.len() as u32),
        status: "Last.fm".to_string(),
        ..Default::default()
    };
    Ok(MusicBrainzRelease { summary, tracks })
}

/// Search Genius albums through the official API. Requires a Genius client
/// access token; returns an error before any network call when it is empty.
pub fn search_genius_albums(
    artist: &str,
    album: &str,
    token: &str,
) -> Result<Vec<MusicBrainzReleaseSummary>, String> {
    let token = token.trim();
    if token.is_empty() {
        return Err("Genius token is not configured.".to_string());
    }
    let term = format!("{} {}", artist.trim(), album.trim())
        .trim()
        .to_string();
    if term.is_empty() {
        return Err("Enter an album name first, then search releases.".to_string());
    }
    let auth = format!("Bearer {token}");
    let cache_key = format!("genius:search:{}", term.to_lowercase());
    let body = get_json(
        "https://api.genius.com/search",
        &[("q", term.as_str())],
        &cache_key,
        &[("Authorization", auth.as_str())],
    )?;
    Ok(parse_genius_album_summaries(&body))
}

fn parse_genius_album_summaries(body: &Value) -> Vec<MusicBrainzReleaseSummary> {
    let mut summaries = Vec::new();
    let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
    for hit in body
        .get("response")
        .and_then(|r| r.get("hits"))
        .and_then(|h| h.as_array())
        .cloned()
        .unwrap_or_default()
    {
        let Some(result) = hit.get("result") else {
            continue;
        };
        let Some(album) = result.get("album").filter(|a| a.is_object()) else {
            continue;
        };
        let Some(album_id) = album.get("id").and_then(|v| v.as_u64()) else {
            continue;
        };
        if !seen.insert(album_id) {
            continue;
        }
        let title = json_text(album, "name");
        if title.trim().is_empty() {
            continue;
        }
        let artist = result
            .get("primary_artist")
            .map(|a| json_text(a, "name"))
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| json_text(result, "artist_names"));
        summaries.push(MusicBrainzReleaseSummary {
            id: format!(
                "genius:{album_id}|{}|{}",
                encode_component(title.trim()),
                encode_component(artist.trim())
            ),
            title,
            artist,
            year: None,
            track_count: None,
            status: "Genius".to_string(),
            ..Default::default()
        });
    }
    summaries
}

/// Fetch one Genius album with its full tracklist.
pub fn fetch_genius_album(id: &str, token: &str) -> Result<MusicBrainzRelease, String> {
    let token = token.trim();
    if token.is_empty() {
        return Err("Genius token is not configured.".to_string());
    }
    let rest = id.trim().trim_start_matches("genius:");
    let mut parts = rest.splitn(3, '|');
    let album_id = parts.next().unwrap_or_default().trim();
    if album_id.is_empty() {
        return Err("No Genius album id to fetch.".to_string());
    }
    let mut album_title = parts.next().map(decode_component).unwrap_or_default();
    let mut album_artist = parts.next().map(decode_component).unwrap_or_default();
    let auth = format!("Bearer {token}");
    if album_title.trim().is_empty() {
        if let Ok(album_body) = get_json(
            &format!("https://api.genius.com/albums/{album_id}"),
            &[],
            &format!("genius:album:{album_id}"),
            &[("Authorization", auth.as_str())],
        ) {
            if let Some(album) = album_body
                .get("response")
                .and_then(|r| r.get("album"))
                .filter(|a| a.is_object())
            {
                album_title = json_text(album, "name");
                if album_artist.trim().is_empty() {
                    album_artist = album
                        .get("artist")
                        .map(|a| json_text(a, "name"))
                        .unwrap_or_default();
                }
            }
        }
    }
    let mut tracks = Vec::new();
    for page in 1..=4u32 {
        let page_text = page.to_string();
        let body = get_json(
            &format!("https://api.genius.com/albums/{album_id}/tracks"),
            &[("per_page", "50"), ("page", page_text.as_str())],
            &format!("genius:tracks:{album_id}:{page}"),
            &[("Authorization", auth.as_str())],
        )?;
        let page_tracks = parse_genius_tracks(&body, &album_artist, tracks.len());
        let count = page_tracks.len();
        tracks.extend(page_tracks);
        let has_next = body
            .get("response")
            .and_then(|r| r.get("next_page"))
            .map(|v| v.as_u64().unwrap_or(0) > 0);
        let done = match has_next {
            Some(has_next) => !has_next,
            None => count < 50,
        };
        if done {
            break;
        }
    }
    if tracks.is_empty() {
        return Err("Genius returned no tracks for this album.".to_string());
    }
    let summary = MusicBrainzReleaseSummary {
        id: format!(
            "genius:{album_id}|{}|{}",
            encode_component(album_title.trim()),
            encode_component(album_artist.trim())
        ),
        title: album_title,
        artist: album_artist,
        year: None,
        track_count: Some(tracks.len() as u32),
        status: "Genius".to_string(),
        ..Default::default()
    };
    Ok(MusicBrainzRelease { summary, tracks })
}

fn parse_genius_tracks(
    body: &Value,
    album_artist: &str,
    start_index: usize,
) -> Vec<MusicBrainzReleaseTrack> {
    let mut tracks = Vec::new();
    for (offset, item) in body
        .get("response")
        .and_then(|r| r.get("tracks"))
        .and_then(|t| t.as_array())
        .cloned()
        .unwrap_or_default()
        .iter()
        .enumerate()
    {
        // The official API wraps each entry as `{ "number": 1, "song": {…} }`;
        // older/flat replies put the song fields directly on the entry.
        let song = item.get("song").filter(|s| s.is_object()).unwrap_or(item);
        let title = json_text(song, "title");
        if title.trim().is_empty() {
            continue;
        }
        let position = item
            .get("number")
            .or_else(|| song.get("number"))
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
            })
            .map(|v| v as u32)
            .filter(|v| *v > 0)
            .unwrap_or((start_index + offset + 1) as u32);
        let artist = song
            .get("primary_artist")
            .map(|a| json_text(a, "name"))
            .filter(|name| !name.trim().is_empty())
            .or_else(|| {
                song.get("song_artists")
                    .and_then(|a| a.as_array())
                    .map(|artists| {
                        artists
                            .iter()
                            .filter_map(|a| match a {
                                Value::String(name) => Some(name.trim().to_string()),
                                Value::Object(_) => Some(json_text(a, "name")),
                                _ => None,
                            })
                            .filter(|name| !name.is_empty())
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .filter(|name| !name.is_empty())
            })
            .or_else(|| {
                let names = json_text(song, "artist_names");
                (!names.trim().is_empty()).then_some(names)
            })
            .unwrap_or_else(|| album_artist.to_string());
        tracks.push(MusicBrainzReleaseTrack {
            disc_number: 1,
            disc_total: 1,
            position,
            number: position.to_string(),
            title,
            length_ms: None,
            artist,
            ..Default::default()
        });
    }
    tracks
}

fn musixmatch_status(body: &Value) -> u64 {
    body.get("message")
        .and_then(|m| m.get("header"))
        .and_then(|h| h.get("status_code"))
        .and_then(|v| v.as_u64())
        .unwrap_or(200)
}

fn musixmatch_cacheable(body: &Value) -> bool {
    musixmatch_status(body) == 200
}

fn musixmatch_status_error(status: u64) -> String {
    match status {
        401 => "Musixmatch rejected the API key.".to_string(),
        403 => "Musixmatch denied access for this API key.".to_string(),
        404 => "Musixmatch found no results.".to_string(),
        429 => "Musixmatch rate limit reached.".to_string(),
        other => format!("Musixmatch returned status {other}."),
    }
}

/// Search Musixmatch albums through the official API. Requires a Musixmatch
/// API key; returns an error before any network call when it is empty.
///
/// The official API has no album-search endpoint, so this resolves the artist
/// via `artist.search` and lists that artist's albums via `artist.albums.get`
/// (falling back to `track.search` when no artist is known), then keeps the
/// albums whose names are close to the requested one.
pub fn search_musixmatch_albums(
    artist: &str,
    album: &str,
    api_key: &str,
) -> Result<Vec<MusicBrainzReleaseSummary>, String> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err("Musixmatch API key is not configured.".to_string());
    }
    let artist = artist.trim();
    let album = album.trim();
    if artist.is_empty() && album.is_empty() {
        return Err("Enter an album name first, then search releases.".to_string());
    }
    if artist.is_empty() {
        return musixmatch_album_search_by_track(album, api_key);
    }
    let artist_cache_key = format!("musixmatch:artist:{}", artist.to_lowercase());
    let artist_body = get_json_cacheable(
        "https://api.musixmatch.com/ws/1.1/artist.search",
        &[
            ("q_artist", artist),
            ("page_size", "5"),
            ("page", "1"),
            ("apikey", api_key),
            ("format", "json"),
        ],
        &artist_cache_key,
        &[],
        musixmatch_cacheable,
    )?;
    match musixmatch_status(&artist_body) {
        200 => {}
        404 => return Ok(Vec::new()),
        status => return Err(musixmatch_status_error(status)),
    }
    let mut summaries: Vec<MusicBrainzReleaseSummary> = Vec::new();
    let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
    for artist_id in parse_musixmatch_artist_ids(&artist_body)
        .into_iter()
        .take(2)
    {
        let artist_id_text = artist_id.to_string();
        let albums_body = get_json_cacheable(
            "https://api.musixmatch.com/ws/1.1/artist.albums.get",
            &[
                ("artist_id", artist_id_text.as_str()),
                ("page_size", "100"),
                ("page", "1"),
                ("s_release_date", "desc"),
                ("apikey", api_key),
                ("format", "json"),
            ],
            &format!("musixmatch:artist-albums:{artist_id}"),
            &[],
            musixmatch_cacheable,
        )?;
        match musixmatch_status(&albums_body) {
            200 => {}
            404 => continue,
            status => return Err(musixmatch_status_error(status)),
        }
        for summary in parse_musixmatch_album_summaries(&albums_body) {
            let album_id = summary
                .id
                .strip_prefix("musixmatch:")
                .and_then(|id| id.parse::<u64>().ok());
            if let Some(album_id) = album_id {
                if !seen.insert(album_id) {
                    continue;
                }
            }
            summaries.push(summary);
        }
    }
    if !album.is_empty() {
        summaries.retain(|summary| crate::matching::similarity(album, &summary.title) >= 0.55);
        summaries.sort_by(|a, b| {
            crate::matching::similarity(album, &b.title)
                .partial_cmp(&crate::matching::similarity(album, &a.title))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    }
    summaries.truncate(10);
    Ok(summaries)
}

fn parse_musixmatch_artist_ids(body: &Value) -> Vec<u64> {
    let mut ids = Vec::new();
    for item in body
        .get("message")
        .and_then(|m| m.get("body"))
        .and_then(|b| b.get("artist_list"))
        .and_then(|l| l.as_array())
        .cloned()
        .unwrap_or_default()
    {
        let Some(artist) = item.get("artist").filter(|a| a.is_object()) else {
            continue;
        };
        if let Some(id) = artist.get("artist_id").and_then(|v| v.as_u64()) {
            if id > 0 && !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    ids
}

fn musixmatch_album_search_by_track(
    album: &str,
    api_key: &str,
) -> Result<Vec<MusicBrainzReleaseSummary>, String> {
    let cache_key = format!("musixmatch:track-search:{}", album.to_lowercase());
    let body = get_json_cacheable(
        "https://api.musixmatch.com/ws/1.1/track.search",
        &[
            ("q", album),
            ("page_size", "20"),
            ("page", "1"),
            ("s_track_rating", "desc"),
            ("apikey", api_key),
            ("format", "json"),
        ],
        &cache_key,
        &[],
        musixmatch_cacheable,
    )?;
    match musixmatch_status(&body) {
        200 => Ok(parse_musixmatch_track_albums(&body, album)),
        404 => Ok(Vec::new()),
        status => Err(musixmatch_status_error(status)),
    }
}

fn parse_musixmatch_track_albums(body: &Value, album: &str) -> Vec<MusicBrainzReleaseSummary> {
    let mut summaries = Vec::new();
    let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
    for item in body
        .get("message")
        .and_then(|m| m.get("body"))
        .and_then(|b| b.get("track_list"))
        .and_then(|l| l.as_array())
        .cloned()
        .unwrap_or_default()
    {
        let Some(track) = item.get("track").filter(|t| t.is_object()) else {
            continue;
        };
        let Some(album_id) = track.get("album_id").and_then(|v| v.as_u64()) else {
            continue;
        };
        if album_id == 0 || !seen.insert(album_id) {
            continue;
        }
        let title = json_text(track, "album_name");
        if title.trim().is_empty() {
            continue;
        }
        if crate::matching::similarity(album, &title) < 0.55 {
            continue;
        }
        summaries.push(MusicBrainzReleaseSummary {
            id: format!("musixmatch:{album_id}"),
            title,
            artist: json_text(track, "artist_name"),
            year: None,
            track_count: None,
            status: "Musixmatch".to_string(),
            ..Default::default()
        });
    }
    summaries.truncate(10);
    summaries
}

fn parse_musixmatch_album_summaries(body: &Value) -> Vec<MusicBrainzReleaseSummary> {
    let mut summaries = Vec::new();
    for item in body
        .get("message")
        .and_then(|m| m.get("body"))
        .and_then(|b| b.get("album_list"))
        .and_then(|l| l.as_array())
        .cloned()
        .unwrap_or_default()
    {
        let Some(album) = item.get("album").filter(|a| a.is_object()) else {
            continue;
        };
        let Some(id) = album.get("album_id").and_then(|v| v.as_u64()) else {
            continue;
        };
        let title = json_text(album, "album_name");
        if title.trim().is_empty() {
            continue;
        }
        let year = album
            .get("album_release_date")
            .and_then(|v| v.as_str())
            .and_then(|date| date.get(0..4))
            .and_then(|year| year.parse::<u32>().ok())
            .or_else(|| {
                album
                    .get("album_release_year")
                    .and_then(|v| v.as_u64())
                    .map(|year| year as u32)
            })
            .filter(|year| *year > 0);
        summaries.push(MusicBrainzReleaseSummary {
            id: format!("musixmatch:{id}"),
            title,
            artist: json_text(album, "artist_name"),
            year,
            track_count: album
                .get("album_track_count")
                .and_then(|v| v.as_u64())
                .map(|v| v as u32)
                .filter(|v| *v > 0),
            status: "Musixmatch".to_string(),
            ..Default::default()
        });
    }
    summaries
}

/// Fetch one Musixmatch album with its full tracklist.
pub fn fetch_musixmatch_album(id: &str, api_key: &str) -> Result<MusicBrainzRelease, String> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err("Musixmatch API key is not configured.".to_string());
    }
    let id = id.trim().trim_start_matches("musixmatch:");
    if id.is_empty() {
        return Err("No Musixmatch album id to fetch.".to_string());
    }
    let album_body = get_json_cacheable(
        "https://api.musixmatch.com/ws/1.1/album.get",
        &[("album_id", id), ("apikey", api_key), ("format", "json")],
        &format!("musixmatch:album:{id}"),
        &[],
        musixmatch_cacheable,
    )
    .ok()
    .filter(|body| musixmatch_status(body) == 200)
    .unwrap_or(Value::Null);
    let tracks_body = get_json_cacheable(
        "https://api.musixmatch.com/ws/1.1/album.tracks.get",
        &[
            ("album_id", id),
            ("page_size", "100"),
            ("page", "1"),
            ("apikey", api_key),
            ("format", "json"),
        ],
        &format!("musixmatch:tracks:{id}"),
        &[],
        musixmatch_cacheable,
    )?;
    match musixmatch_status(&tracks_body) {
        200 => parse_musixmatch_album(&album_body, &tracks_body, id),
        404 => Err("Musixmatch returned no tracks for this album.".to_string()),
        status => Err(musixmatch_status_error(status)),
    }
}

fn parse_musixmatch_album(
    album_body: &Value,
    tracks_body: &Value,
    id: &str,
) -> Result<MusicBrainzRelease, String> {
    let album = album_body
        .get("message")
        .and_then(|m| m.get("body"))
        .and_then(|b| b.get("album"))
        .filter(|a| a.is_object());
    let title = album
        .map(|a| json_text(a, "album_name"))
        .unwrap_or_default();
    let artist = album
        .map(|a| json_text(a, "artist_name"))
        .unwrap_or_default();
    let year = album
        .and_then(|a| a.get("album_release_date"))
        .and_then(|v| v.as_str())
        .and_then(|date| date.get(0..4))
        .and_then(|year| year.parse::<u32>().ok())
        .filter(|year| *year > 0);
    let items = tracks_body
        .get("message")
        .and_then(|m| m.get("body"))
        .and_then(|b| b.get("track_list"))
        .and_then(|l| l.as_array())
        .cloned()
        .unwrap_or_default();
    let mut tracks = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let Some(track) = item.get("track").filter(|t| t.is_object()) else {
            continue;
        };
        let track_title = json_text(track, "track_name");
        if track_title.trim().is_empty() {
            continue;
        }
        let position = track
            .get("track_number")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32)
            .filter(|v| *v > 0)
            .unwrap_or(index as u32 + 1);
        let track_artist = json_text(track, "artist_name");
        let track_artist = if track_artist.trim().is_empty() {
            artist.clone()
        } else {
            track_artist
        };
        let length_ms = track
            .get("track_length")
            .and_then(|v| v.as_u64())
            .filter(|secs| *secs > 0)
            .map(|secs| secs * 1000);
        tracks.push(MusicBrainzReleaseTrack {
            disc_number: 1,
            disc_total: 1,
            position,
            number: position.to_string(),
            title: track_title,
            length_ms,
            artist: track_artist,
            ..Default::default()
        });
    }
    if tracks.is_empty() {
        return Err("Musixmatch returned no tracks for this album.".to_string());
    }
    let summary = MusicBrainzReleaseSummary {
        id: format!("musixmatch:{id}"),
        title,
        artist,
        year,
        track_count: Some(tracks.len() as u32),
        status: "Musixmatch".to_string(),
        ..Default::default()
    };
    Ok(MusicBrainzRelease { summary, tracks })
}

type SpotifyTokenCache = std::sync::Mutex<Option<(String, String, std::time::Instant)>>;

static SPOTIFY_TOKEN: std::sync::OnceLock<SpotifyTokenCache> = std::sync::OnceLock::new();

fn spotify_token_cache() -> &'static SpotifyTokenCache {
    SPOTIFY_TOKEN.get_or_init(|| std::sync::Mutex::new(None))
}

fn clear_spotify_token() {
    if let Ok(mut guard) = spotify_token_cache().lock() {
        *guard = None;
    }
}

fn spotify_access_token(client_id: &str, client_secret: &str) -> Result<String, String> {
    if let Ok(guard) = spotify_token_cache().lock() {
        if let Some((cached_id, token, fetched_at)) = guard.as_ref() {
            if cached_id == client_id && fetched_at.elapsed() < Duration::from_secs(50 * 60) {
                return Ok(token.clone());
            }
        }
    }
    let client = http_client()?;
    let response = client
        .post("https://accounts.spotify.com/api/token")
        .basic_auth(client_id, Some(client_secret))
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body("grant_type=client_credentials")
        .send()
        .map_err(|error| format!("Spotify token request failed: {}", error.without_url()))?;
    let status = response.status();
    if status.as_u16() == 400 || status.as_u16() == 401 {
        return Err("Spotify rejected the client credentials.".to_string());
    }
    if !status.is_success() {
        let body: Value = response.json().unwrap_or(Value::Null);
        let message = body
            .get("error_description")
            .and_then(|v| v.as_str())
            .or_else(|| {
                body.get("error").and_then(|e| {
                    e.get("message")
                        .and_then(|m| m.as_str())
                        .or_else(|| e.as_str())
                })
            })
            .unwrap_or_default();
        if message.to_lowercase().contains("premium") {
            return Err(
                "Spotify requires the app owner to have Spotify Premium — the Web API is blocked for free accounts."
                    .to_string(),
            );
        }
        if !message.trim().is_empty() {
            return Err(format!("Spotify token request failed: {message}"));
        }
        return Err(format!("Spotify token request returned HTTP {status}"));
    }
    let body: Value = response
        .json()
        .map_err(|error| format!("Spotify token reply was not JSON: {}", error.without_url()))?;
    let token = json_text(&body, "access_token");
    if token.trim().is_empty() {
        return Err("Spotify returned no access token.".to_string());
    }
    if let Ok(mut guard) = spotify_token_cache().lock() {
        *guard = Some((
            client_id.to_string(),
            token.clone(),
            std::time::Instant::now(),
        ));
    }
    Ok(token)
}

fn spotify_get_json(
    url: &str,
    query: &[(&str, &str)],
    cache_key: &str,
    client_id: &str,
    client_secret: &str,
) -> Result<Value, String> {
    let cache_path = musicbrainz_cache_path();
    let now = unix_now();
    if let Some(path) = cache_path.as_deref() {
        if let Some(body) = musicbrainz_cache_get_at(path, cache_key, now) {
            return Ok(body);
        }
    }
    let mut token = spotify_access_token(client_id, client_secret)?;
    for attempt in 0..2 {
        let auth = format!("Bearer {token}");
        let client = http_client()?;
        let response = client
            .get(url)
            .query(query)
            .header("Authorization", auth.as_str())
            .send()
            .map_err(|error| format!("Request failed: {}", error.without_url()))?;
        let status = response.status().as_u16();
        if status == 401 && attempt == 0 {
            clear_spotify_token();
            token = spotify_access_token(client_id, client_secret)?;
            continue;
        }
        if status == 401 || status == 403 {
            let text = response.text().unwrap_or_default();
            let body = serde_json::from_str::<Value>(&text).unwrap_or(Value::Null);
            return Err(spotify_error_from_response(status, &body, &text));
        }
        if !(200..300).contains(&status) {
            return Err(format!("HTTP {status}"));
        }
        let body: Value = response
            .json()
            .map_err(|error| format!("Reply was not JSON: {}", error.without_url()))?;
        if let Some(path) = cache_path.as_deref() {
            musicbrainz_cache_put_at(path, cache_key, &body, now);
        }
        return Ok(body);
    }
    Err("Spotify rejected the access token.".to_string())
}

fn spotify_artists(value: &Value) -> String {
    value
        .get("artists")
        .and_then(|a| a.as_array())
        .map(|artists| {
            artists
                .iter()
                .filter_map(|a| a.get("name").and_then(|n| n.as_str()))
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

/// Search Spotify albums through the official Web API. Requires a Spotify
/// developer app's client id and secret; returns an error before any network
/// call when either is empty.
pub fn search_spotify_albums(
    artist: &str,
    album: &str,
    client_id: &str,
    client_secret: &str,
) -> Result<Vec<MusicBrainzReleaseSummary>, String> {
    let client_id = client_id.trim();
    let client_secret = client_secret.trim();
    if client_id.is_empty() || client_secret.is_empty() {
        return Err("Spotify client credentials are not configured.".to_string());
    }
    let term = format!("{} {}", artist.trim(), album.trim())
        .trim()
        .to_string();
    if term.is_empty() {
        return Err("Enter an album name first, then search releases.".to_string());
    }
    let cache_key = format!("spotify:search:{}", term.to_lowercase());
    let body = spotify_get_json(
        "https://api.spotify.com/v1/search",
        &[("q", term.as_str()), ("type", "album"), ("limit", "10")],
        &cache_key,
        client_id,
        client_secret,
    )?;
    Ok(parse_spotify_album_summaries(&body))
}

fn parse_spotify_album_summaries(body: &Value) -> Vec<MusicBrainzReleaseSummary> {
    let mut summaries = Vec::new();
    for item in body
        .get("albums")
        .and_then(|a| a.get("items"))
        .and_then(|i| i.as_array())
        .cloned()
        .unwrap_or_default()
    {
        let Some(id) = item.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        if id.trim().is_empty() {
            continue;
        }
        let title = json_text(&item, "name");
        if title.trim().is_empty() {
            continue;
        }
        summaries.push(MusicBrainzReleaseSummary {
            id: format!("spotify:{id}"),
            title,
            artist: spotify_artists(&item),
            year: year_from_date(&item, "release_date").filter(|year| *year > 0),
            track_count: item
                .get("total_tracks")
                .and_then(|v| v.as_u64())
                .map(|v| v as u32),
            status: "Spotify".to_string(),
            ..Default::default()
        });
    }
    summaries
}

/// Fetch one Spotify album with its full tracklist.
pub fn fetch_spotify_album(
    id: &str,
    client_id: &str,
    client_secret: &str,
) -> Result<MusicBrainzRelease, String> {
    let client_id = client_id.trim();
    let client_secret = client_secret.trim();
    if client_id.is_empty() || client_secret.is_empty() {
        return Err("Spotify client credentials are not configured.".to_string());
    }
    let id = id.trim().trim_start_matches("spotify:");
    if id.is_empty() {
        return Err("No Spotify album id to fetch.".to_string());
    }
    let album_body = spotify_get_json(
        &format!("https://api.spotify.com/v1/albums/{id}"),
        &[],
        &format!("spotify:album:{id}"),
        client_id,
        client_secret,
    )?;
    let mut items: Vec<Value> = Vec::new();
    for page in 0..5u32 {
        let offset = (page * 50).to_string();
        let body = spotify_get_json(
            &format!("https://api.spotify.com/v1/albums/{id}/tracks"),
            &[("limit", "50"), ("offset", offset.as_str())],
            &format!("spotify:tracks:{id}:{page}"),
            client_id,
            client_secret,
        )?;
        let page_items = body
            .get("items")
            .and_then(|i| i.as_array())
            .cloned()
            .unwrap_or_default();
        let count = page_items.len();
        items.extend(page_items);
        if count < 50 {
            break;
        }
    }
    parse_spotify_album(&album_body, &items, id)
}

fn parse_spotify_album(
    album: &Value,
    items: &[Value],
    id: &str,
) -> Result<MusicBrainzRelease, String> {
    let title = json_text(album, "name");
    let artist = spotify_artists(album);
    let year = year_from_date(album, "release_date").filter(|year| *year > 0);
    let mut tracks = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let track_title = json_text(item, "name");
        if track_title.trim().is_empty() {
            continue;
        }
        let position = item
            .get("track_number")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32)
            .filter(|v| *v > 0)
            .unwrap_or(index as u32 + 1);
        let disc_number = item
            .get("disc_number")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32)
            .unwrap_or(1)
            .max(1);
        let track_artist = spotify_artists(item);
        let track_artist = if track_artist.trim().is_empty() {
            artist.clone()
        } else {
            track_artist
        };
        tracks.push(MusicBrainzReleaseTrack {
            disc_number,
            disc_total: 1,
            position,
            number: position.to_string(),
            title: track_title,
            length_ms: item.get("duration_ms").and_then(|v| v.as_u64()),
            artist: track_artist,
            ..Default::default()
        });
    }
    if tracks.is_empty() {
        return Err("Spotify returned no tracks for this album.".to_string());
    }
    let disc_total = tracks.iter().map(|t| t.disc_number).max().unwrap_or(1);
    for track in &mut tracks {
        track.disc_total = disc_total;
    }
    let summary = MusicBrainzReleaseSummary {
        id: format!("spotify:{id}"),
        title,
        artist,
        year,
        track_count: Some(tracks.len() as u32),
        status: "Spotify".to_string(),
        ..Default::default()
    };
    Ok(MusicBrainzRelease { summary, tracks })
}

/// Fetch a release by its id, whichever source it came from: MusicBrainz
/// MBIDs have no prefix, Deezer ids start with `deezer:`, iTunes ids with
/// `itunes:`, QQ Music ids with `qq:`, JioSaavn ids with `jiosaavn:`, and the
/// token-gated catalogs use `discogs:`, `lastfm:`, `genius:`, `musixmatch:`
/// and `spotify:`.
pub fn fetch_album_release(id: &str) -> Result<MusicBrainzRelease, String> {
    fetch_album_release_with_credentials(id, &AlbumSourceCredentials::default())
}

/// Like [`fetch_album_release`], with credentials for the token-gated
/// catalogs. Keyless sources ignore the credentials; a token-gated id fails
/// before any network call when its credential is empty.
pub fn fetch_album_release_with_credentials(
    id: &str,
    credentials: &AlbumSourceCredentials,
) -> Result<MusicBrainzRelease, String> {
    let id = id.trim();
    if let Some(rest) = id.strip_prefix("deezer:") {
        fetch_deezer_album(rest)
    } else if let Some(rest) = id.strip_prefix("itunes:") {
        fetch_itunes_album(rest)
    } else if let Some(rest) = id.strip_prefix("qq:") {
        fetch_qq_album(rest)
    } else if let Some(rest) = id.strip_prefix("jiosaavn:") {
        fetch_jiosaavn_album(rest)
    } else if let Some(rest) = id.strip_prefix("discogs:") {
        fetch_discogs_album(rest, &credentials.discogs_token)
    } else if let Some(rest) = id.strip_prefix("lastfm:") {
        fetch_lastfm_album(rest, &credentials.lastfm_api_key)
    } else if let Some(rest) = id.strip_prefix("genius:") {
        fetch_genius_album(rest, &credentials.genius_token)
    } else if let Some(rest) = id.strip_prefix("musixmatch:") {
        fetch_musixmatch_album(rest, &credentials.musixmatch_api_key)
    } else if let Some(rest) = id.strip_prefix("spotify:") {
        fetch_spotify_album(
            rest,
            &credentials.spotify_client_id,
            &credentials.spotify_client_secret,
        )
    } else {
        fetch_musicbrainz_release(id)
    }
}

/// Human label for where a release tracklist came from.
pub fn release_source_label(release: &MusicBrainzRelease) -> &'static str {
    let id = release.summary.id.as_str();
    if id.starts_with("deezer:") {
        "Deezer"
    } else if id.starts_with("itunes:") {
        "iTunes"
    } else if id.starts_with("qq:") {
        "QQ Music"
    } else if id.starts_with("jiosaavn:") {
        "JioSaavn"
    } else if id.starts_with("discogs:") {
        "Discogs"
    } else if id.starts_with("lastfm:") {
        "Last.fm"
    } else if id.starts_with("genius:") {
        "Genius"
    } else if id.starts_with("musixmatch:") {
        "Musixmatch"
    } else if id.starts_with("spotify:") {
        "Spotify"
    } else {
        "MusicBrainz"
    }
}

// ---------------------------------------------------------------------------
// Cover art sources
// ---------------------------------------------------------------------------

/// One cover source's answer for an album.
#[derive(Debug, Clone, PartialEq)]
pub struct CoverSourceAttempt {
    /// `musicbrainz`, `itunes`, `deezer`, `lastfm`, `spotify`, or `discogs`.
    pub source: &'static str,
    /// `Ok(Some(bytes))` = cover found; `Ok(None)` = the source answered but
    /// has no cover for this album; `Err` = the source could not be queried.
    pub outcome: Result<Option<Vec<u8>>, String>,
}

/// Result of querying every enabled cover source for one album. `attempts`
/// keeps the priority order of the requested sources, so [`Self::best`]
/// returns the highest-priority cover that was found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CoverFetchResult {
    pub attempts: Vec<CoverSourceAttempt>,
}

impl CoverFetchResult {
    /// First cover found, in the priority order the sources were requested.
    pub fn best(&self) -> Option<(&'static str, &[u8])> {
        self.attempts
            .iter()
            .find_map(|attempt| match &attempt.outcome {
                Ok(Some(bytes)) => Some((attempt.source, bytes.as_slice())),
                _ => None,
            })
    }

    /// True when every source answered "no cover" (no transport/HTTP errors).
    pub fn all_not_found(&self) -> bool {
        !self.attempts.is_empty()
            && self
                .attempts
                .iter()
                .all(|attempt| matches!(attempt.outcome, Ok(None)))
    }
}

/// Human label for a cover source key.
pub fn cover_source_label(source: &str) -> &'static str {
    match source {
        "musicbrainz" => "MusicBrainz",
        "itunes" => "iTunes",
        "deezer" => "Deezer",
        "lastfm" => "Last.fm",
        "spotify" => "Spotify",
        "discogs" => "Discogs",
        _ => "Unknown",
    }
}

/// Cover sources that will run with these credentials, in priority order:
/// the keyless sources always, plus each token-gated catalog whose
/// credential is configured.
pub fn active_cover_sources(credentials: &AlbumSourceCredentials) -> Vec<&'static str> {
    let mut sources = vec!["musicbrainz", "itunes", "deezer"];
    if credentials.spotify_configured() {
        sources.push("spotify");
    }
    if credentials.lastfm_configured() {
        sources.push("lastfm");
    }
    if credentials.discogs_configured() {
        sources.push("discogs");
    }
    sources
}

/// MusicBrainz asks clients to stay at or below one request per second.
static MUSICBRAINZ_THROTTLE: std::sync::Mutex<Option<std::time::Instant>> =
    std::sync::Mutex::new(None);

fn throttle_musicbrainz() {
    let mut guard = match MUSICBRAINZ_THROTTLE.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Some(last) = *guard {
        let min_gap = Duration::from_millis(1100);
        let elapsed = last.elapsed();
        if elapsed < min_gap {
            std::thread::sleep(min_gap - elapsed);
        }
    }
    *guard = Some(std::time::Instant::now());
}

fn cover_http_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .user_agent(concat!(
            "SyncedLyricsGUI/",
            env!("CARGO_PKG_VERSION"),
            " +https://github.com/Sandeep2062/Synced-Lyrics-GUI"
        ))
        .build()
        .map_err(|error| format!("cover lookup setup failed: {error}"))
}

fn download_cover_image(
    client: &reqwest::blocking::Client,
    url: &str,
) -> Result<Option<Vec<u8>>, String> {
    let response = client
        .get(url)
        .send()
        .map_err(|error| format!("download failed: {}", error.without_url()))?;
    let status = response.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(format!("HTTP {status}"));
    }
    let bytes = response
        .bytes()
        .map_err(|error| format!("download failed: {}", error.without_url()))?
        .to_vec();
    Ok(crate::tags::cover_info_for_bytes(&bytes)
        .is_some()
        .then_some(bytes))
}

/// Try each URL in order until one yields a readable image. Returns `Ok(None)`
/// when at least one URL was a clean 404 and none produced an image, and the
/// last error when every URL failed.
fn first_cover_from_urls(
    client: &reqwest::blocking::Client,
    urls: impl IntoIterator<Item = String>,
) -> Result<Option<Vec<u8>>, String> {
    let mut last_error: Option<String> = None;
    let mut saw_not_found = false;
    for url in urls {
        let url = url.trim();
        if url.is_empty() {
            continue;
        }
        match download_cover_image(client, url) {
            Ok(Some(bytes)) => return Ok(Some(bytes)),
            Ok(None) => saw_not_found = true,
            Err(error) => last_error = Some(error),
        }
    }
    if saw_not_found {
        Ok(None)
    } else if let Some(error) = last_error {
        Err(error)
    } else {
        Ok(None)
    }
}

/// iTunes artwork URLs are 100×100 thumbnails; the same path serves larger
/// renditions by swapping the size segment.
fn itunes_artwork_url(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return String::new();
    }
    raw.replace("100x100bb", "1000x1000bb")
        .replace("100x100-75", "1000x1000-75")
}

fn itunes_cover_urls(body: &Value) -> Vec<String> {
    body.get("results")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|item| itunes_artwork_url(&json_text(item, "artworkUrl100")))
        .filter(|url| !url.is_empty())
        .collect()
}

fn deezer_cover_urls(body: &Value) -> Vec<String> {
    body.get("data")
        .and_then(|d| d.as_array())
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|item| {
            let xl = json_text(item, "cover_xl");
            if xl.is_empty() {
                json_text(item, "cover_big")
            } else {
                xl
            }
        })
        .filter(|url| !url.is_empty())
        .collect()
}

fn is_lastfm_placeholder(url: &str) -> bool {
    url.contains("2a96cbd8b46e442fc41c2b86b821562f")
        || url.contains("4128a6eb29f94943c7b408c1cae031ea")
        || url.contains("default_album")
}

fn lastfm_cover_urls(body: &Value) -> Vec<String> {
    let images = body
        .get("album")
        .and_then(|a| a.get("image"))
        .and_then(|i| i.as_array())
        .cloned()
        .unwrap_or_default();
    let mut ordered: Vec<(u8, String)> = images
        .iter()
        .filter_map(|image| {
            let size = json_text(image, "size");
            let url = image
                .get("#text")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .trim()
                .to_string();
            if url.is_empty() || is_lastfm_placeholder(&url) {
                return None;
            }
            let rank = match size.as_str() {
                "mega" => 5,
                "extralarge" => 4,
                "large" => 3,
                "medium" => 2,
                "small" => 1,
                _ => 0,
            };
            Some((rank, url))
        })
        .collect();
    ordered.sort_by_key(|a| std::cmp::Reverse(a.0));
    ordered.into_iter().map(|(_, url)| url).collect()
}

fn spotify_cover_urls(body: &Value) -> Vec<String> {
    let mut urls = Vec::new();
    for item in body
        .get("albums")
        .and_then(|a| a.get("items"))
        .and_then(|i| i.as_array())
        .cloned()
        .unwrap_or_default()
    {
        let mut images: Vec<(u64, String)> = item
            .get("images")
            .and_then(|i| i.as_array())
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(|image| {
                let url = json_text(image, "url");
                if url.trim().is_empty() {
                    return None;
                }
                Some((
                    image.get("width").and_then(|w| w.as_u64()).unwrap_or(0),
                    url,
                ))
            })
            .collect();
        images.sort_by_key(|a| std::cmp::Reverse(a.0));
        urls.extend(images.into_iter().map(|(_, url)| url));
    }
    urls
}

fn discogs_cover_urls(body: &Value) -> Vec<String> {
    body.get("results")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|item| json_text(item, "cover_image"))
        .filter(|url| !url.is_empty())
        .collect()
}

fn cover_from_musicbrainz(
    client: &reqwest::blocking::Client,
    artist: &str,
    album: &str,
) -> Result<Option<Vec<u8>>, String> {
    let clean = |text: &str| text.replace('"', "'");
    let query = if artist.is_empty() {
        format!("release:{}", clean(album))
    } else {
        format!("artist:{} AND release:{}", clean(artist), clean(album))
    };
    let cache_key = format!(
        "cover:musicbrainz:{}|{}",
        artist.to_lowercase(),
        album.to_lowercase()
    );
    let now = unix_now();
    let cached =
        musicbrainz_cache_path().and_then(|path| musicbrainz_cache_get_at(&path, &cache_key, now));
    let body = match cached {
        Some(body) => body,
        None => {
            throttle_musicbrainz();
            get_json(
                "https://musicbrainz.org/ws/2/release/",
                &[("query", query.as_str()), ("fmt", "json"), ("limit", "5")],
                &cache_key,
                &[],
            )?
        }
    };
    let releases = body
        .get("releases")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default();
    let mut last_error: Option<String> = None;
    let mut saw_not_found = false;
    for release in releases.iter().take(3) {
        let release_id = json_text(release, "id");
        if release_id.is_empty() {
            continue;
        }
        let url = format!("https://coverartarchive.org/release/{release_id}/front-500");
        match download_cover_image(client, &url) {
            Ok(Some(bytes)) => return Ok(Some(bytes)),
            Ok(None) => saw_not_found = true,
            Err(error) => last_error = Some(error),
        }
    }
    if saw_not_found {
        Ok(None)
    } else if let Some(error) = last_error {
        Err(error)
    } else {
        Ok(None)
    }
}

fn cover_from_itunes(
    client: &reqwest::blocking::Client,
    artist: &str,
    album: &str,
) -> Result<Option<Vec<u8>>, String> {
    let term = format!("{} {}", artist.trim(), album.trim())
        .trim()
        .to_string();
    let cache_key = format!("cover:itunes:{}", term.to_lowercase());
    let body = get_json(
        "https://itunes.apple.com/search",
        &[("term", term.as_str()), ("entity", "album"), ("limit", "5")],
        &cache_key,
        &[],
    )?;
    first_cover_from_urls(client, itunes_cover_urls(&body))
}

fn cover_from_deezer(
    client: &reqwest::blocking::Client,
    artist: &str,
    album: &str,
) -> Result<Option<Vec<u8>>, String> {
    let term = format!("{} {}", artist.trim(), album.trim())
        .trim()
        .to_string();
    let cache_key = format!("cover:deezer:{}", term.to_lowercase());
    let body = get_json(
        "https://api.deezer.com/search/album",
        &[("q", term.as_str()), ("limit", "5")],
        &cache_key,
        &[],
    )?;
    first_cover_from_urls(client, deezer_cover_urls(&body))
}

fn cover_from_lastfm(
    client: &reqwest::blocking::Client,
    artist: &str,
    album: &str,
    api_key: &str,
) -> Result<Option<Vec<u8>>, String> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err("Last.fm API key is not configured.".to_string());
    }
    let cache_key = format!(
        "cover:lastfm:{}|{}",
        artist.to_lowercase(),
        album.to_lowercase()
    );
    let body = get_json_cacheable(
        "https://ws.audioscrobbler.com/2.0/",
        &[
            ("method", "album.getinfo"),
            ("artist", artist),
            ("album", album),
            ("api_key", api_key),
            ("format", "json"),
        ],
        &cache_key,
        &[],
        lastfm_cacheable,
    )?;
    if let Some(error) = body.get("error") {
        let message = json_text(&body, "message");
        return Err(lastfm_error_message(error.as_u64().unwrap_or(0), &message));
    }
    first_cover_from_urls(client, lastfm_cover_urls(&body))
}

fn cover_from_spotify(
    client: &reqwest::blocking::Client,
    artist: &str,
    album: &str,
    client_id: &str,
    client_secret: &str,
) -> Result<Option<Vec<u8>>, String> {
    let client_id = client_id.trim();
    let client_secret = client_secret.trim();
    if client_id.is_empty() || client_secret.is_empty() {
        return Err("Spotify client credentials are not configured.".to_string());
    }
    let term = format!("{} {}", artist.trim(), album.trim())
        .trim()
        .to_string();
    let cache_key = format!("cover:spotify:{}", term.to_lowercase());
    let body = spotify_get_json(
        "https://api.spotify.com/v1/search",
        &[("q", term.as_str()), ("type", "album"), ("limit", "5")],
        &cache_key,
        client_id,
        client_secret,
    )?;
    first_cover_from_urls(client, spotify_cover_urls(&body))
}

fn cover_from_discogs(
    client: &reqwest::blocking::Client,
    artist: &str,
    album: &str,
    token: &str,
) -> Result<Option<Vec<u8>>, String> {
    let token = token.trim();
    if token.is_empty() {
        return Err("Discogs token is not configured.".to_string());
    }
    let query = if artist.trim().is_empty() {
        album.trim().to_string()
    } else {
        format!("{} {}", artist.trim(), album.trim())
    };
    let cache_key = format!("cover:discogs:{}", query.to_lowercase());
    let body = get_json(
        "https://api.discogs.com/database/search",
        &[
            ("q", query.as_str()),
            ("type", "release"),
            ("token", token),
            ("per_page", "5"),
        ],
        &cache_key,
        &[],
    )?;
    first_cover_from_urls(client, discogs_cover_urls(&body))
}

/// Query every requested cover source for an album in parallel and return
/// each source's answer in the priority order of `sources`. A failing source
/// never blocks the others: its error is recorded in its own attempt.
pub fn fetch_cover_art_sources(
    artist: &str,
    album: &str,
    credentials: &AlbumSourceCredentials,
    sources: &[&'static str],
) -> CoverFetchResult {
    let artist = artist.trim();
    let album = album.trim();
    if album.is_empty() {
        return CoverFetchResult {
            attempts: sources
                .iter()
                .map(|&source| CoverSourceAttempt {
                    source,
                    outcome: Err("Enter an album name first, then fetch its cover.".to_string()),
                })
                .collect(),
        };
    }
    let client = match cover_http_client() {
        Ok(client) => client,
        Err(error) => {
            return CoverFetchResult {
                attempts: sources
                    .iter()
                    .map(|&source| CoverSourceAttempt {
                        source,
                        outcome: Err(error.clone()),
                    })
                    .collect(),
            };
        }
    };
    let attempts = std::thread::scope(|scope| {
        let handles: Vec<_> = sources
            .iter()
            .map(|&source| {
                let client = &client;
                scope.spawn(move || {
                    let outcome = match source {
                        "musicbrainz" => cover_from_musicbrainz(client, artist, album),
                        "itunes" => cover_from_itunes(client, artist, album),
                        "deezer" => cover_from_deezer(client, artist, album),
                        "lastfm" => {
                            cover_from_lastfm(client, artist, album, &credentials.lastfm_api_key)
                        }
                        "spotify" => cover_from_spotify(
                            client,
                            artist,
                            album,
                            &credentials.spotify_client_id,
                            &credentials.spotify_client_secret,
                        ),
                        "discogs" => {
                            cover_from_discogs(client, artist, album, &credentials.discogs_token)
                        }
                        other => Err(format!("Unknown cover source: {other}")),
                    };
                    CoverSourceAttempt { source, outcome }
                })
            })
            .collect();
        handles
            .into_iter()
            .zip(sources.iter())
            .map(|(handle, &source)| {
                handle.join().unwrap_or_else(|_| CoverSourceAttempt {
                    source,
                    outcome: Err("cover lookup thread panicked".to_string()),
                })
            })
            .collect::<Vec<_>>()
    });
    CoverFetchResult { attempts }
}

/// Keyless cover candidates from iTunes and Deezer for the cover picker.
pub fn fetch_cover_candidates_keyless(
    artist: &str,
    album: &str,
) -> Vec<crate::tags::CoverCandidate> {
    let artist = artist.trim();
    let album = album.trim();
    if album.is_empty() {
        return Vec::new();
    }
    let Ok(client) = cover_http_client() else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    let term = format!("{artist} {album}").trim().to_string();

    let itunes_cache = format!("cover:itunes:{}", term.to_lowercase());
    if let Ok(body) = get_json(
        "https://itunes.apple.com/search",
        &[("term", term.as_str()), ("entity", "album"), ("limit", "5")],
        &itunes_cache,
        &[],
    ) {
        for item in body
            .get("results")
            .and_then(|r| r.as_array())
            .cloned()
            .unwrap_or_default()
            .iter()
            .take(3)
        {
            let url = itunes_artwork_url(&json_text(item, "artworkUrl100"));
            let Ok(Some(bytes)) = download_cover_image(&client, &url) else {
                continue;
            };
            let title = json_text(item, "collectionName");
            let year = year_from_date(item, "releaseDate");
            candidates.push(crate::tags::CoverCandidate {
                source: "itunes".to_string(),
                label: match year {
                    Some(year) => format!("{title} ({year})"),
                    None => title.clone(),
                },
                artist: json_text(item, "artistName"),
                album: if title.is_empty() {
                    album.to_string()
                } else {
                    title
                },
                year,
                info: crate::tags::cover_info_for_bytes(&bytes),
                bytes,
            });
        }
    }

    let deezer_cache = format!("cover:deezer:{}", term.to_lowercase());
    if let Ok(body) = get_json(
        "https://api.deezer.com/search/album",
        &[("q", term.as_str()), ("limit", "5")],
        &deezer_cache,
        &[],
    ) {
        for item in body
            .get("data")
            .and_then(|d| d.as_array())
            .cloned()
            .unwrap_or_default()
            .iter()
            .take(3)
        {
            let xl = json_text(item, "cover_xl");
            let url = if xl.is_empty() {
                json_text(item, "cover_big")
            } else {
                xl
            };
            let Ok(Some(bytes)) = download_cover_image(&client, &url) else {
                continue;
            };
            let title = json_text(item, "title");
            let artist_name = item
                .get("artist")
                .map(|a| json_text(a, "name"))
                .unwrap_or_default();
            candidates.push(crate::tags::CoverCandidate {
                source: "deezer".to_string(),
                label: if title.is_empty() {
                    "Deezer album".to_string()
                } else {
                    title.clone()
                },
                artist: artist_name,
                album: if title.is_empty() {
                    album.to_string()
                } else {
                    title
                },
                year: None,
                info: crate::tags::cover_info_for_bytes(&bytes),
                bytes,
            });
        }
    }

    candidates
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_deezer_search_and_album_tracks() {
        let search = serde_json::json!({
            "data": [{
                "id": 6086513,
                "title": "200 KM/H In The Wrong Lane (10th Anniversary Edition)",
                "nb_tracks": 15,
                "artist": {"name": "t.A.T.u."}
            }]
        });
        let summaries = parse_deezer_album_summaries(&search);
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].id, "deezer:6086513");
        assert_eq!(summaries[0].artist, "t.A.T.u.");
        assert_eq!(summaries[0].track_count, Some(15));

        let album = serde_json::json!({
            "id": 6086513,
            "title": "200 KM/H In The Wrong Lane (10th Anniversary Edition)",
            "release_date": "2012-11-19",
            "artist": {"name": "t.A.T.u."}
        });
        let tracks = serde_json::json!({
            "data": [
                {"title": "A Simple Motion", "duration": 166, "track_position": 1, "disk_number": 1, "isrc": "RUA110100028", "artist": {"name": "t.A.T.u."}},
                {"title": "Not Gonna Get Us", "duration": 261, "track_position": 2, "disk_number": 1, "artist": {"name": "t.A.T.u."}}
            ]
        });
        let release = parse_deezer_album(&album, &tracks, "6086513").unwrap();
        assert_eq!(release.summary.id, "deezer:6086513");
        assert_eq!(release.summary.year, Some(2012));
        assert_eq!(release.summary.track_count, Some(2));
        assert_eq!(release.tracks[0].title, "A Simple Motion");
        assert_eq!(release.tracks[0].length_ms, Some(166_000));
        assert_eq!(release.tracks[0].isrcs, vec!["RUA110100028".to_string()]);
        assert_eq!(release.tracks[1].position, 2);
        assert_eq!(release_source_label(&release), "Deezer");
    }

    #[test]
    fn parses_itunes_search_and_lookup() {
        let search = serde_json::json!({
            "results": [{
                "collectionId": 1454026496,
                "collectionName": "200 KM/H In the Wrong Lane",
                "artistName": "t.A.T.u.",
                "trackCount": 12,
                "releaseDate": "2002-09-17T07:00:00Z"
            }]
        });
        let summaries = parse_itunes_album_summaries(&search);
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].id, "itunes:1454026496");
        assert_eq!(summaries[0].year, Some(2002));
        assert_eq!(summaries[0].track_count, Some(12));

        let lookup = serde_json::json!({
            "results": [
                {"wrapperType": "collection", "collectionName": "200 KM/H In the Wrong Lane", "artistName": "t.A.T.u.", "releaseDate": "2002-09-17T07:00:00Z"},
                {"wrapperType": "track", "trackName": "Not Gonna Get Us", "artistName": "t.A.T.u.", "trackNumber": 1, "discNumber": 1, "discCount": 1, "trackTimeMillis": 261200},
                {"wrapperType": "track", "trackName": "All the Things She Said", "artistName": "t.A.T.u.", "trackNumber": 2, "discNumber": 1, "discCount": 1, "trackTimeMillis": 213867}
            ]
        });
        let release = parse_itunes_album(&lookup, "1454026496").unwrap();
        assert_eq!(release.summary.id, "itunes:1454026496");
        assert_eq!(release.summary.title, "200 KM/H In the Wrong Lane");
        assert_eq!(release.summary.year, Some(2002));
        assert_eq!(release.tracks.len(), 2);
        assert_eq!(release.tracks[0].title, "Not Gonna Get Us");
        assert_eq!(release.tracks[0].length_ms, Some(261_200));
        assert_eq!(release.tracks[1].position, 2);
        assert_eq!(release_source_label(&release), "iTunes");
    }

    #[test]
    fn parses_qq_search_and_album_tracks() {
        let search = serde_json::json!({
            "data": {"album": {"list": [{
                "albumMID": "000pWLtM49ooCX",
                "albumName": "200 KM/H In The Wrong Lane (10th Anniversary Edition) [Explicit]",
                "singerName": "t.A.T.u.",
                "song_count": 15,
                "publicTime": "2012-01-01"
            }]}}
        });
        let summaries = parse_qq_album_summaries(&search);
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].id, "qq:000pWLtM49ooCX");
        assert_eq!(summaries[0].artist, "t.A.T.u.");
        assert_eq!(summaries[0].year, Some(2012));
        assert_eq!(summaries[0].track_count, Some(15));

        let album = serde_json::json!({
            "data": {
                "name": "200 KM/H In The Wrong Lane (10th Anniversary Edition)",
                "singername": "t.A.T.u.",
                "aDate": "2012-01-01",
                "list": [
                    {"songname": "A Simple Motion", "singer": [{"name": "t.A.T.u."}], "interval": 167, "belongCD": 1, "cdIdx": 0},
                    {"songname": "Not Gonna Get Us", "singer": [{"name": "t.A.T.u."}], "interval": 261, "belongCD": 2, "cdIdx": 1}
                ]
            }
        });
        let release = parse_qq_album(&album, "000pWLtM49ooCX").unwrap();
        assert_eq!(release.summary.id, "qq:000pWLtM49ooCX");
        assert_eq!(release.summary.year, Some(2012));
        assert_eq!(release.tracks.len(), 2);
        assert_eq!(release.tracks[0].title, "A Simple Motion");
        assert_eq!(release.tracks[0].length_ms, Some(167_000));
        assert_eq!(release.tracks[0].disc_number, 1);
        assert_eq!(release.tracks[1].disc_number, 2);
        assert_eq!(release.tracks[1].position, 2);
        assert_eq!(release.tracks[1].disc_total, 2);
        assert_eq!(release_source_label(&release), "QQ Music");
    }

    #[test]
    fn parses_jiosaavn_search_and_album_tracks() {
        let search = serde_json::json!({
            "results": [{
                "id": "69127785",
                "title": "2 AM",
                "subtitle": "Karan Aujla",
                "year": "2020",
                "more_info": {"song_count": "1"}
            }]
        });
        let summaries = parse_jiosaavn_album_summaries(&search);
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].id, "jiosaavn:69127785");
        assert_eq!(summaries[0].artist, "Karan Aujla");
        assert_eq!(summaries[0].year, Some(2020));
        assert_eq!(summaries[0].track_count, Some(1));

        let album = serde_json::json!({
            "title": "2 AM",
            "subtitle": "Karan Aujla",
            "year": "2020",
            "list": [
                {"title": "2 AM", "more_info": {"duration": "257", "artistMap": {"primary_artists": [{"name": "Karan Aujla"}]}}},
                {"title": "Next &amp; More", "more_info": {"duration": "180", "artistMap": {"primary_artists": [{"name": "Karan Aujla"}, {"name": "Guest"}]}}}
            ]
        });
        let release = parse_jiosaavn_album(&album, "69127785").unwrap();
        assert_eq!(release.summary.id, "jiosaavn:69127785");
        assert_eq!(release.summary.year, Some(2020));
        assert_eq!(release.tracks.len(), 2);
        assert_eq!(release.tracks[0].title, "2 AM");
        assert_eq!(release.tracks[0].length_ms, Some(257_000));
        assert_eq!(release.tracks[1].title, "Next & More");
        assert_eq!(release.tracks[1].artist, "Karan Aujla, Guest");
        assert_eq!(release.tracks[1].position, 2);
        assert_eq!(release_source_label(&release), "JioSaavn");
    }

    #[test]
    fn release_source_label_defaults_to_musicbrainz() {
        let release = MusicBrainzRelease {
            summary: MusicBrainzReleaseSummary {
                id: "76df3287-6cda-33eb-8e9a-044b5e15ffdd".to_string(),
                ..Default::default()
            },
            tracks: Vec::new(),
        };
        assert_eq!(release_source_label(&release), "MusicBrainz");
    }

    #[test]
    fn parses_discogs_search_and_release() {
        let search = serde_json::json!({
            "results": [{
                "id": 123456,
                "title": "t.A.T.u. (2) - 200 KM/H In The Wrong Lane",
                "year": "2002"
            }]
        });
        let summaries = parse_discogs_album_summaries(&search);
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].id, "discogs:123456");
        assert_eq!(summaries[0].title, "200 KM/H In The Wrong Lane");
        assert_eq!(summaries[0].artist, "t.A.T.u.");
        assert_eq!(summaries[0].year, Some(2002));

        let release_body = serde_json::json!({
            "id": 123456,
            "title": "200 KM/H In The Wrong Lane",
            "year": 2002,
            "artists_sort": "t.A.T.u.",
            "tracklist": [
                {"position": "", "type_": "heading", "title": "Side A", "duration": ""},
                {"position": "A1", "type_": "track", "title": "Not Gonna Get Us", "duration": "3:45"},
                {"position": "B2", "type_": "track", "title": "All the Things She Said", "duration": "1:02:03"}
            ]
        });
        let release = parse_discogs_album(&release_body, "123456").unwrap();
        assert_eq!(release.summary.id, "discogs:123456");
        assert_eq!(release.summary.artist, "t.A.T.u.");
        assert_eq!(release.summary.year, Some(2002));
        assert_eq!(release.tracks.len(), 2);
        assert_eq!(release.tracks[0].title, "Not Gonna Get Us");
        assert_eq!(release.tracks[0].disc_number, 1);
        assert_eq!(release.tracks[0].position, 1);
        assert_eq!(release.tracks[0].length_ms, Some(225_000));
        assert_eq!(release.tracks[1].disc_number, 2);
        assert_eq!(release.tracks[1].position, 2);
        assert_eq!(release.tracks[1].disc_total, 2);
        assert_eq!(release.tracks[1].length_ms, Some(3_723_000));
        assert_eq!(release_source_label(&release), "Discogs");
    }

    #[test]
    fn parses_discogs_positions_and_durations() {
        assert_eq!(parse_discogs_position("1"), Some((1, 1)));
        assert_eq!(parse_discogs_position("12"), Some((1, 12)));
        assert_eq!(parse_discogs_position("A1"), Some((1, 1)));
        assert_eq!(parse_discogs_position("B2"), Some((2, 2)));
        assert_eq!(parse_discogs_position("2-03"), Some((2, 3)));
        assert_eq!(parse_discogs_position(""), None);
        assert_eq!(parse_duration_ms("3:45"), Some(225_000));
        assert_eq!(parse_duration_ms("1:02:03"), Some(3_723_000));
        assert_eq!(parse_duration_ms(""), None);
        assert_eq!(parse_duration_ms("0:00"), None);
    }

    #[test]
    fn parses_lastfm_search_and_album() {
        let single = serde_json::json!({
            "results": {"albummatches": {"album": {
                "name": "2 AM", "artist": "Karan Aujla", "url": "https://last.fm/x"
            }}}
        });
        let summaries = parse_lastfm_album_summaries(&single);
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].title, "2 AM");
        assert_eq!(summaries[0].artist, "Karan Aujla");
        assert_eq!(summaries[0].id, "lastfm:Karan%20Aujla|2%20AM");
        assert_eq!(
            release_source_label(&MusicBrainzRelease {
                summary: summaries[0].clone(),
                tracks: Vec::new(),
            }),
            "Last.fm"
        );

        let album_body = serde_json::json!({
            "album": {
                "name": "2 AM",
                "artist": "Karan Aujla",
                "releasedate": "01 Jan 2020, 00:00",
                "tracks": {"track": [
                    {"name": "2 AM", "duration": 257, "artist": {"name": "Karan Aujla"}, "@attr": {"rank": "1"}},
                    {"name": "Next", "duration": 0, "artist": "Karan Aujla", "@attr": {"rank": "2"}}
                ]}
            }
        });
        let release = parse_lastfm_album(&album_body, "Karan Aujla", "2 AM").unwrap();
        assert_eq!(release.summary.year, Some(2020));
        assert_eq!(release.tracks.len(), 2);
        assert_eq!(release.tracks[0].position, 1);
        assert_eq!(release.tracks[0].length_ms, Some(257_000));
        assert_eq!(release.tracks[1].position, 2);
        assert_eq!(release.tracks[1].length_ms, None);
        assert_eq!(release.tracks[1].artist, "Karan Aujla");
    }

    #[test]
    fn parses_genius_search_and_tracks() {
        let search = serde_json::json!({
            "response": {"hits": [
                {"result": {
                    "primary_artist": {"name": "Karan Aujla"},
                    "album": {"id": 456, "name": "2 AM"}
                }},
                {"result": {
                    "primary_artist": {"name": "Karan Aujla"},
                    "album": {"id": 456, "name": "2 AM"}
                }},
                {"result": {"primary_artist": {"name": "Nobody"}, "album": null}}
            ]}
        });
        let summaries = parse_genius_album_summaries(&search);
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].id, "genius:456|2%20AM|Karan%20Aujla");
        assert_eq!(summaries[0].title, "2 AM");
        assert_eq!(summaries[0].artist, "Karan Aujla");

        let tracks_body = serde_json::json!({
            "response": {
                "next_page": null,
                "tracks": [
                    {"number": 1, "song": {"title": "2 AM", "primary_artist": {"name": "Karan Aujla"}}},
                    {"number": "2", "song": {"title": "Next", "artist_names": "Karan Aujla"}}
                ]
            }
        });
        let tracks = parse_genius_tracks(&tracks_body, "Karan Aujla", 0);
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].position, 1);
        assert_eq!(tracks[0].artist, "Karan Aujla");
        assert_eq!(tracks[1].position, 2);
        assert_eq!(tracks[1].artist, "Karan Aujla");

        let flat_tracks = serde_json::json!({
            "response": {"tracks": [
                {"number": 1, "title": "Flat", "song_artists": ["Karan Aujla"]}
            ]}
        });
        let tracks = parse_genius_tracks(&flat_tracks, "Karan Aujla", 0);
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].title, "Flat");
        assert_eq!(tracks[0].artist, "Karan Aujla");
    }

    #[test]
    fn parses_musixmatch_search_and_album() {
        let search = serde_json::json!({
            "message": {
                "header": {"status_code": 200},
                "body": {"album_list": [{"album": {
                    "album_id": 789,
                    "album_name": "2 AM",
                    "artist_name": "Karan Aujla",
                    "album_release_date": "2020-06-01T00:00:00Z"
                }}]}
            }
        });
        assert_eq!(musixmatch_status(&search), 200);
        let summaries = parse_musixmatch_album_summaries(&search);
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].id, "musixmatch:789");
        assert_eq!(summaries[0].year, Some(2020));

        let album_body = serde_json::json!({
            "message": {
                "header": {"status_code": 200},
                "body": {"album": {
                    "album_name": "2 AM",
                    "artist_name": "Karan Aujla",
                    "album_release_date": "2020-06-01T00:00:00Z"
                }}
            }
        });
        let tracks_body = serde_json::json!({
            "message": {
                "header": {"status_code": 200},
                "body": {"track_list": [
                    {"track": {"track_name": "2 AM", "artist_name": "Karan Aujla", "track_length": 257}},
                    {"track": {"track_name": "Next", "artist_name": "", "track_length": 0}}
                ]}
            }
        });
        let release = parse_musixmatch_album(&album_body, &tracks_body, "789").unwrap();
        assert_eq!(release.summary.id, "musixmatch:789");
        assert_eq!(release.summary.year, Some(2020));
        assert_eq!(release.tracks.len(), 2);
        assert_eq!(release.tracks[0].length_ms, Some(257_000));
        assert_eq!(release.tracks[1].position, 2);
        assert_eq!(release.tracks[1].artist, "Karan Aujla");
        assert_eq!(release_source_label(&release), "Musixmatch");
        assert_eq!(
            musixmatch_status_error(401),
            "Musixmatch rejected the API key."
        );

        let artists = serde_json::json!({
            "message": {
                "header": {"status_code": 200},
                "body": {"artist_list": [
                    {"artist": {"artist_id": 346898, "artist_name": "Adele"}},
                    {"artist": {"artist_id": 346898, "artist_name": "Adele"}},
                    {"artist": {"artist_id": 0, "artist_name": "Nobody"}}
                ]}
            }
        });
        assert_eq!(parse_musixmatch_artist_ids(&artists), vec![346898]);

        let track_search = serde_json::json!({
            "message": {
                "header": {"status_code": 200},
                "body": {"track_list": [
                    {"track": {"track_name": "2 AM", "album_id": 789, "album_name": "2 AM", "artist_name": "Karan Aujla"}},
                    {"track": {"track_name": "Other", "album_id": 790, "album_name": "Zzzz Qqqq", "artist_name": "Karan Aujla"}}
                ]}
            }
        });
        let albums = parse_musixmatch_track_albums(&track_search, "2 AM");
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].id, "musixmatch:789");
    }

    #[test]
    fn parses_spotify_search_and_album() {
        let search = serde_json::json!({
            "albums": {"items": [{
                "id": "abc123",
                "name": "2 AM",
                "artists": [{"name": "Karan Aujla"}],
                "release_date": "2020-06-01",
                "total_tracks": 2
            }]}
        });
        let summaries = parse_spotify_album_summaries(&search);
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].id, "spotify:abc123");
        assert_eq!(summaries[0].artist, "Karan Aujla");
        assert_eq!(summaries[0].year, Some(2020));
        assert_eq!(summaries[0].track_count, Some(2));

        let album_body = serde_json::json!({
            "name": "2 AM",
            "artists": [{"name": "Karan Aujla"}],
            "release_date": "2020-06-01"
        });
        let items = vec![
            serde_json::json!({"name": "2 AM", "track_number": 1, "disc_number": 1, "duration_ms": 257000, "artists": [{"name": "Karan Aujla"}]}),
            serde_json::json!({"name": "Next", "track_number": 1, "disc_number": 2, "duration_ms": 180000, "artists": []}),
        ];
        let release = parse_spotify_album(&album_body, &items, "abc123").unwrap();
        assert_eq!(release.summary.id, "spotify:abc123");
        assert_eq!(release.tracks.len(), 2);
        assert_eq!(release.tracks[0].disc_total, 2);
        assert_eq!(release.tracks[1].disc_number, 2);
        assert_eq!(release.tracks[1].artist, "Karan Aujla");
        assert_eq!(release_source_label(&release), "Spotify");
    }

    #[test]
    fn active_album_source_labels_lists_configured_catalogs() {
        let none = AlbumSourceCredentials::default();
        assert_eq!(
            active_album_source_labels(&none),
            vec!["MusicBrainz", "Deezer", "iTunes", "QQ Music", "JioSaavn"]
        );

        let partial = AlbumSourceCredentials {
            discogs_token: "d".to_string(),
            spotify_client_id: "id-only".to_string(),
            ..Default::default()
        };
        assert_eq!(
            active_album_source_labels(&partial),
            vec![
                "MusicBrainz",
                "Deezer",
                "iTunes",
                "QQ Music",
                "JioSaavn",
                "Discogs"
            ]
        );

        let all = AlbumSourceCredentials {
            discogs_token: "d".to_string(),
            lastfm_api_key: "l".to_string(),
            genius_token: "g".to_string(),
            musixmatch_api_key: "m".to_string(),
            spotify_client_id: "id".to_string(),
            spotify_client_secret: "secret".to_string(),
        };
        assert_eq!(
            active_album_source_labels(&all),
            vec![
                "MusicBrainz",
                "Deezer",
                "iTunes",
                "QQ Music",
                "JioSaavn",
                "Discogs",
                "Last.fm",
                "Genius",
                "Musixmatch",
                "Spotify"
            ]
        );
    }

    #[test]
    fn token_gated_sources_fail_before_network_without_credentials() {
        assert!(search_discogs_albums("a", "b", "  ")
            .unwrap_err()
            .contains("not configured"));
        assert!(fetch_discogs_album("1", "")
            .unwrap_err()
            .contains("not configured"));
        assert!(search_lastfm_albums("a", "b", "")
            .unwrap_err()
            .contains("not configured"));
        assert!(fetch_lastfm_album("a|b", "")
            .unwrap_err()
            .contains("not configured"));
        assert!(search_genius_albums("a", "b", "")
            .unwrap_err()
            .contains("not configured"));
        assert!(fetch_genius_album("1", "")
            .unwrap_err()
            .contains("not configured"));
        assert!(search_musixmatch_albums("a", "b", "")
            .unwrap_err()
            .contains("not configured"));
        assert!(fetch_musixmatch_album("1", "")
            .unwrap_err()
            .contains("not configured"));
        assert!(search_spotify_albums("a", "b", "", "")
            .unwrap_err()
            .contains("not configured"));
        assert!(fetch_spotify_album("1", "id", "")
            .unwrap_err()
            .contains("not configured"));
        assert!(fetch_album_release_with_credentials(
            "discogs:1",
            &AlbumSourceCredentials::default()
        )
        .unwrap_err()
        .contains("not configured"));
    }

    #[test]
    fn validation_skips_unconfigured_sources_and_rejects_empty_credentials() {
        let none = AlbumSourceCredentials::default();
        assert!(validate_album_source_credentials(&none).is_empty());
        assert!(validate_discogs_token("")
            .unwrap_err()
            .contains("not configured"));
        assert!(validate_lastfm_api_key("")
            .unwrap_err()
            .contains("not configured"));
        assert!(validate_genius_token("")
            .unwrap_err()
            .contains("not configured"));
        assert!(validate_musixmatch_api_key("")
            .unwrap_err()
            .contains("not configured"));
        assert!(validate_spotify_credentials("id", "")
            .unwrap_err()
            .contains("not configured"));
    }

    #[test]
    fn spotify_error_maps_plain_text_premium_block() {
        let plain = "Active premium subscription required for the owner of the app. When the subscription status changes, it can take a few hours before requests are allowed again.";
        let message = spotify_error_from_response(403, &Value::Null, plain);
        assert!(message.contains("Spotify Premium"));
        let json = serde_json::json!({
            "error": { "status": 403, "message": "Your application is blocked from accessing the Web API since you do not have a Spotify Premium subscription." }
        });
        let message = spotify_error_from_response(403, &json, "");
        assert!(message.contains("Spotify Premium"));
        let message = spotify_error_from_response(403, &Value::Null, "Access denied for this app.");
        assert_eq!(message, "Spotify: Access denied for this app.");
        let message = spotify_error_from_response(403, &Value::Null, "");
        assert_eq!(message, "Spotify denied access for this app.");
        assert_eq!(
            spotify_error_from_response(401, &Value::Null, ""),
            "Spotify rejected the access token."
        );
        assert!(spotify_error_from_response(429, &Value::Null, "").contains("rate limit"));
    }

    #[test]
    fn lastfm_error_maps_pro_requirement() {
        let message = lastfm_error_message(
            33,
            "Non Pro API Key - The owner of this API key must have an active Pro subscription to call this method",
        );
        assert!(message.contains("Last.fm Pro"));
        assert_eq!(
            lastfm_error_message(10, "Invalid API key"),
            "Last.fm error: Invalid API key"
        );
        assert_eq!(lastfm_error_message(29, ""), "Last.fm returned error 29.");
    }

    #[test]
    fn encode_decode_component_round_trips() {
        let original = "Karan Aujla & Guest / 2 AM (Live)";
        let encoded = encode_component(original);
        assert!(!encoded.contains(' '));
        assert!(!encoded.contains('&'));
        assert_eq!(decode_component(&encoded), original);
    }

    #[test]
    fn itunes_artwork_url_upscales_thumbnail() {
        assert_eq!(
            itunes_artwork_url("https://is1-ssl.mzstatic.com/image/thumb/x/100x100bb.jpg"),
            "https://is1-ssl.mzstatic.com/image/thumb/x/1000x1000bb.jpg"
        );
        assert_eq!(itunes_artwork_url(""), "");
    }

    #[test]
    fn cover_url_parsers_extract_each_source() {
        let itunes = serde_json::json!({
            "results": [
                {"artworkUrl100": "https://example.test/a/100x100bb.jpg"},
                {"artworkUrl100": ""}
            ]
        });
        assert_eq!(
            itunes_cover_urls(&itunes),
            vec!["https://example.test/a/1000x1000bb.jpg".to_string()]
        );

        let deezer = serde_json::json!({
            "data": [
                {"cover_xl": "https://example.test/xl.jpg", "cover_big": "https://example.test/big.jpg"},
                {"cover_big": "https://example.test/big2.jpg"}
            ]
        });
        assert_eq!(
            deezer_cover_urls(&deezer),
            vec![
                "https://example.test/xl.jpg".to_string(),
                "https://example.test/big2.jpg".to_string()
            ]
        );

        let lastfm = serde_json::json!({
            "album": {
                "image": [
                    {"size": "small", "#text": "https://example.test/s.jpg"},
                    {"size": "mega", "#text": "https://example.test/mega.jpg"},
                    {"size": "extralarge", "#text": "https://example.test/xl.jpg"},
                    {"size": "large", "#text": "https://lastfm.freetls.fastly.net/i/u/2a96cbd8b46e442fc41c2b86b821562f.png"}
                ]
            }
        });
        assert_eq!(
            lastfm_cover_urls(&lastfm),
            vec![
                "https://example.test/mega.jpg".to_string(),
                "https://example.test/xl.jpg".to_string(),
                "https://example.test/s.jpg".to_string()
            ]
        );

        let spotify = serde_json::json!({
            "albums": {"items": [{
                "images": [
                    {"url": "https://example.test/300.jpg", "width": 300},
                    {"url": "https://example.test/640.jpg", "width": 640}
                ]
            }]}
        });
        assert_eq!(
            spotify_cover_urls(&spotify),
            vec![
                "https://example.test/640.jpg".to_string(),
                "https://example.test/300.jpg".to_string()
            ]
        );

        let discogs = serde_json::json!({
            "results": [
                {"cover_image": "https://example.test/d1.jpg"},
                {"cover_image": ""}
            ]
        });
        assert_eq!(
            discogs_cover_urls(&discogs),
            vec!["https://example.test/d1.jpg".to_string()]
        );
    }

    #[test]
    fn cover_fetch_result_prefers_priority_order_and_detects_all_not_found() {
        let result = CoverFetchResult {
            attempts: vec![
                CoverSourceAttempt {
                    source: "musicbrainz",
                    outcome: Err("HTTP 503".to_string()),
                },
                CoverSourceAttempt {
                    source: "itunes",
                    outcome: Ok(None),
                },
                CoverSourceAttempt {
                    source: "deezer",
                    outcome: Ok(Some(vec![1, 2, 3])),
                },
            ],
        };
        assert_eq!(result.best(), Some(("deezer", &[1u8, 2, 3][..])));
        assert!(!result.all_not_found());

        let none = CoverFetchResult {
            attempts: vec![
                CoverSourceAttempt {
                    source: "musicbrainz",
                    outcome: Ok(None),
                },
                CoverSourceAttempt {
                    source: "itunes",
                    outcome: Ok(None),
                },
            ],
        };
        assert_eq!(none.best(), None);
        assert!(none.all_not_found());
    }

    #[test]
    fn active_cover_sources_adds_token_gated_only_when_configured() {
        let none = AlbumSourceCredentials::default();
        assert_eq!(
            active_cover_sources(&none),
            vec!["musicbrainz", "itunes", "deezer"]
        );
        let full = AlbumSourceCredentials {
            discogs_token: "d".to_string(),
            lastfm_api_key: "l".to_string(),
            spotify_client_id: "id".to_string(),
            spotify_client_secret: "secret".to_string(),
            ..Default::default()
        };
        assert_eq!(
            active_cover_sources(&full),
            vec![
                "musicbrainz",
                "itunes",
                "deezer",
                "spotify",
                "lastfm",
                "discogs"
            ]
        );
        assert_eq!(cover_source_label("itunes"), "iTunes");
        assert_eq!(cover_source_label("unknown"), "Unknown");
    }
}
