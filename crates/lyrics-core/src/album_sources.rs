//! Fallback album-tracklist sources (Deezer, iTunes Search API, QQ Music,
//! JioSaavn) used when MusicBrainz is unavailable or has no release for an
//! album. Results are mapped onto the same [`MusicBrainzRelease`] shape so the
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
        .user_agent(concat!("SyncedLyricsGUI/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| format!("HTTP client setup failed: {error}"))
}

fn get_json(
    url: &str,
    query: &[(&str, &str)],
    cache_key: &str,
    headers: &[(&str, &str)],
) -> Result<Value, String> {
    let cache_path = musicbrainz_cache_path();
    let now = unix_now();
    if let Some(path) = cache_path.as_deref() {
        if let Some(body) = musicbrainz_cache_get_at(path, cache_key, now) {
            return Ok(body);
        }
    }
    let client = http_client()?;
    let mut request = client.get(url).query(query);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = request
        .send()
        .map_err(|error| format!("Request failed: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    let body: Value = response
        .json()
        .map_err(|error| format!("Reply was not JSON: {error}"))?;
    if let Some(path) = cache_path.as_deref() {
        musicbrainz_cache_put_at(path, cache_key, &body, now);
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

/// Fetch a release by its id, whichever source it came from: MusicBrainz
/// MBIDs have no prefix, Deezer ids start with `deezer:`, iTunes ids with
/// `itunes:`, QQ Music ids with `qq:` and JioSaavn ids with `jiosaavn:`.
pub fn fetch_album_release(id: &str) -> Result<MusicBrainzRelease, String> {
    let id = id.trim();
    if let Some(rest) = id.strip_prefix("deezer:") {
        fetch_deezer_album(rest)
    } else if let Some(rest) = id.strip_prefix("itunes:") {
        fetch_itunes_album(rest)
    } else if let Some(rest) = id.strip_prefix("qq:") {
        fetch_qq_album(rest)
    } else if let Some(rest) = id.strip_prefix("jiosaavn:") {
        fetch_jiosaavn_album(rest)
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
    } else {
        "MusicBrainz"
    }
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
}
