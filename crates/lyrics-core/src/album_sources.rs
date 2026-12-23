//! Fallback album-tracklist sources (Deezer, iTunes Search API) used when
//! MusicBrainz is unavailable or has no release for an album. Results are
//! mapped onto the same [`MusicBrainzRelease`] shape so the missing-track
//! diff and tag matching work unchanged.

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

fn get_json(url: &str, query: &[(&str, &str)], cache_key: &str) -> Result<Value, String> {
    let cache_path = musicbrainz_cache_path();
    let now = unix_now();
    if let Some(path) = cache_path.as_deref() {
        if let Some(body) = musicbrainz_cache_get_at(path, cache_key, now) {
            return Ok(body);
        }
    }
    let client = http_client()?;
    let response = client
        .get(url)
        .query(query)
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
    )?;
    let tracks_body = get_json(
        &format!("https://api.deezer.com/album/{id}/tracks"),
        &[("limit", "200")],
        &format!("deezer:tracks:{id}"),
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

/// Fetch a release by its id, whichever source it came from: MusicBrainz
/// MBIDs have no prefix, Deezer ids start with `deezer:` and iTunes ids with
/// `itunes:`.
pub fn fetch_album_release(id: &str) -> Result<MusicBrainzRelease, String> {
    let id = id.trim();
    if let Some(rest) = id.strip_prefix("deezer:") {
        fetch_deezer_album(rest)
    } else if let Some(rest) = id.strip_prefix("itunes:") {
        fetch_itunes_album(rest)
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
