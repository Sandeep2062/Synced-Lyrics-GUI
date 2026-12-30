//! Album-completeness lookup ("Find missing tracks") and export formatting.
//!
//! Mirrors the desktop dialog: each local album is matched to a release
//! (MusicBrainz first, then keyless Deezer/iTunes/QQ Music/JioSaavn and any
//! configured token-gated catalogs), and the release tracks no local file
//! matched are reported with a YouTube search link. Exports match the GUI's
//! CSV, TXT, HTML and JSON formats.

use lyrics_core::{
    active_album_source_labels, fetch_album_release_with_credentials, fetch_musicbrainz_release,
    missing_release_tracks, rank_musicbrainz_releases, read_tags, release_source_label,
    search_deezer_albums, search_discogs_albums, search_genius_albums, search_itunes_albums,
    search_jiosaavn_albums, search_lastfm_albums, search_musicbrainz_releases,
    search_musixmatch_albums, search_qq_albums, search_spotify_albums, similarity,
    AlbumSourceCredentials, MusicBrainzRelease, MusicBrainzReleaseLocalTrack,
    MusicBrainzReleaseSummary, Track,
};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MissingTrackEntry {
    pub album: String,
    pub album_artist: String,
    pub title: String,
    pub display_title: String,
    pub detail: String,
    pub catalog: String,
    pub search_query: String,
    pub youtube_url: String,
}

pub fn percent_encode_query(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len() * 3);
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char);
            }
            b' ' => encoded.push('+'),
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

pub fn youtube_search_url(query: &str) -> String {
    format!(
        "https://www.youtube.com/results?search_query={}",
        percent_encode_query(query.trim())
    )
}

fn csv_escape(field: &str) -> String {
    if field.contains(',') || field.contains('"') || field.contains('\n') || field.contains('\r') {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_string()
    }
}

fn html_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

pub fn missing_tracks_album_count(entries: &[MissingTrackEntry]) -> usize {
    let mut seen: Vec<(&str, &str)> = Vec::new();
    for entry in entries {
        let key = (entry.album.as_str(), entry.album_artist.as_str());
        if !seen.contains(&key) {
            seen.push(key);
        }
    }
    seen.len()
}

pub fn missing_tracks_csv(entries: &[MissingTrackEntry]) -> String {
    let mut out = String::from(
        "Album,Album Artist,Track,Title,Detail,Catalog,Search Query,YouTube Search URL\n",
    );
    for entry in entries {
        out.push_str(&format!(
            "{},{},{},{},{},{},{},{}\n",
            csv_escape(&entry.album),
            csv_escape(&entry.album_artist),
            csv_escape(&entry.display_title),
            csv_escape(&entry.title),
            csv_escape(&entry.detail),
            csv_escape(&entry.catalog),
            csv_escape(&entry.search_query),
            csv_escape(&entry.youtube_url),
        ));
    }
    out
}

pub fn missing_tracks_txt(entries: &[MissingTrackEntry], exported_at: &str) -> String {
    let mut out = String::new();
    out.push_str("Missing tracks\n");
    out.push_str(&format!("Exported: {exported_at}\n"));
    let albums = missing_tracks_album_count(entries);
    out.push_str(&format!(
        "{albums} album(s) · {} missing song(s)\n",
        entries.len()
    ));
    let mut current_album: Option<(&str, &str)> = None;
    for entry in entries {
        let key = (entry.album.as_str(), entry.album_artist.as_str());
        if current_album != Some(key) {
            current_album = Some(key);
            let count = entries
                .iter()
                .filter(|e| e.album == entry.album && e.album_artist == entry.album_artist)
                .count();
            out.push_str(&format!(
                "\n{} — {} ({} missing, {})\n",
                entry.album, entry.album_artist, count, entry.catalog
            ));
        }
        out.push_str(&format!(
            "  {} — {}\n    {}\n",
            entry.display_title, entry.detail, entry.youtube_url
        ));
    }
    out.push_str("\nSearch list (Artist - Title)\n");
    for entry in entries {
        out.push_str(&format!(
            "{} - {}\n",
            entry.album_artist.trim(),
            entry.title.trim()
        ));
    }
    out
}

pub fn missing_tracks_html(entries: &[MissingTrackEntry], exported_at: &str) -> String {
    let albums = missing_tracks_album_count(entries);
    let mut rows = String::new();
    for entry in entries {
        rows.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td><a href=\"{}\" target=\"_blank\" rel=\"noopener\">Search ↗</a></td></tr>\n",
            html_escape(&entry.album),
            html_escape(&entry.album_artist),
            html_escape(&entry.display_title),
            html_escape(&entry.detail),
            html_escape(&entry.catalog),
            html_escape(&entry.youtube_url),
        ));
    }
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Missing tracks</title>
<style>
  :root {{ color-scheme: light dark; }}
  body {{ font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; margin: 32px auto; max-width: 1100px; padding: 0 20px; color: #1f2430; background: #ffffff; }}
  h1 {{ font-size: 22px; margin: 0 0 4px; }}
  .meta {{ color: #5b6475; font-size: 13px; margin-bottom: 20px; }}
  table {{ width: 100%; border-collapse: collapse; font-size: 13px; }}
  th {{ text-align: left; padding: 8px 10px; border-bottom: 2px solid #d7dbe4; font-size: 11px; letter-spacing: 0.04em; text-transform: uppercase; color: #5b6475; }}
  td {{ padding: 7px 10px; border-bottom: 1px solid #e6e9f0; vertical-align: top; }}
  tr:nth-child(even) td {{ background: #f7f8fb; }}
  a {{ color: #6d4aff; text-decoration: none; font-weight: 600; }}
  @media print {{
    body {{ margin: 0; max-width: none; }}
    a {{ color: inherit; }}
    tr {{ break-inside: avoid; }}
  }}
</style>
</head>
<body>
<h1>Missing tracks</h1>
<div class="meta">Exported {exported_at} · {albums} album(s) · {total} missing song(s)</div>
<table>
<thead><tr><th>Album</th><th>Artist</th><th>Track</th><th>Detail</th><th>Catalog</th><th>Search</th></tr></thead>
<tbody>
{rows}</tbody>
</table>
</body>
</html>
"#,
        exported_at = html_escape(exported_at),
        albums = albums,
        total = entries.len(),
        rows = rows,
    )
}

pub fn missing_tracks_json(entries: &[MissingTrackEntry], exported_at: &str) -> String {
    let payload = serde_json::json!({
        "exported_at": exported_at,
        "albums": missing_tracks_album_count(entries),
        "total_missing": entries.len(),
        "tracks": entries,
    });
    serde_json::to_string_pretty(&payload).unwrap_or_default()
}

pub struct ReleaseLookupContext {
    pub locals: Vec<MusicBrainzReleaseLocalTrack>,
    pub year: Option<u32>,
    pub release_id: Option<String>,
}

pub fn release_lookup_context(tracks: &[Track]) -> ReleaseLookupContext {
    let mut year: Option<u32> = None;
    let mut release_ids: BTreeMap<String, usize> = BTreeMap::new();
    let locals = tracks
        .iter()
        .map(|track| {
            let tags = read_tags(&track.audio_path).unwrap_or_default();
            if year.is_none() {
                year = tags.year.filter(|y| *y > 0);
            }
            let release_id = tags.musicbrainz_release_id.trim();
            if !release_id.is_empty() {
                *release_ids.entry(release_id.to_string()).or_insert(0) += 1;
            }
            MusicBrainzReleaseLocalTrack {
                path: track.audio_path.clone(),
                title: if tags.title.trim().is_empty() {
                    track.title.clone()
                } else {
                    tags.title.clone()
                },
                artist: if tags.artist.trim().is_empty() {
                    track.artist.clone()
                } else {
                    tags.artist.clone()
                },
                album: if tags.album.trim().is_empty() {
                    track.album.clone()
                } else {
                    tags.album.clone()
                },
                duration_secs: track.duration_seconds,
                track_number: tags.track_number,
                disc_number: tags.disc_number,
                recording_id: tags.musicbrainz_track_id.trim().to_string(),
                isrc: tags.isrc.trim().to_string(),
            }
        })
        .collect();
    let release_id = release_ids
        .into_iter()
        .max_by_key(|(_, count)| *count)
        .map(|(id, _)| id);
    ReleaseLookupContext {
        locals,
        year,
        release_id,
    }
}

pub fn matched_local_count(
    release: &MusicBrainzRelease,
    locals: &[MusicBrainzReleaseLocalTrack],
) -> usize {
    lyrics_core::plan_musicbrainz_release(release, locals)
        .iter()
        .filter(|entry| entry.release_track_index.is_some())
        .count()
}

fn fallback_summary_is_relevant(
    summary: &MusicBrainzReleaseSummary,
    artist: &str,
    album: &str,
) -> bool {
    let title_score = similarity(album, &summary.title);
    let artist_score = if artist.trim().is_empty() || summary.artist.trim().is_empty() {
        1.0
    } else {
        similarity(artist, &summary.artist)
    };
    title_score >= 0.55 && artist_score >= 0.55
}

fn join_source_labels(labels: &[&str]) -> String {
    match labels {
        [] => String::new(),
        [one] => one.to_string(),
        [rest @ .., last] => format!("{} and {}", rest.join(", "), last),
    }
}

pub const CATALOG_FAILURE_LIMIT: u32 = 4;

/// Tracks consecutive failures per fallback catalog so a broken catalog is
/// dropped from the rest of a scan instead of slowing every album down.
pub struct CatalogHealth {
    failures: HashMap<&'static str, u32>,
    newly_disabled: Vec<&'static str>,
}

impl CatalogHealth {
    pub fn new() -> Self {
        Self {
            failures: HashMap::new(),
            newly_disabled: Vec::new(),
        }
    }

    pub fn allows(&self, catalog: &'static str) -> bool {
        self.failures.get(catalog).copied().unwrap_or(0) < CATALOG_FAILURE_LIMIT
    }

    pub fn record(&mut self, catalog: &'static str, ok: bool) {
        if ok {
            self.failures.remove(catalog);
            return;
        }
        let count = self.failures.entry(catalog).or_insert(0);
        *count += 1;
        if *count == CATALOG_FAILURE_LIMIT {
            self.newly_disabled.push(catalog);
        }
    }

    pub fn take_newly_disabled(&mut self) -> Vec<&'static str> {
        std::mem::take(&mut self.newly_disabled)
    }
}

impl Default for CatalogHealth {
    fn default() -> Self {
        Self::new()
    }
}

pub struct Throttle {
    last: Option<Instant>,
    override_ms: Option<u64>,
}

impl Throttle {
    pub fn new(override_ms: Option<u64>) -> Self {
        Self {
            last: None,
            override_ms,
        }
    }

    pub fn wait(&mut self, requested_ms: u64) {
        let ms = self.override_ms.unwrap_or(requested_ms);
        if ms == 0 {
            return;
        }
        if let Some(last) = self.last {
            let gap = Duration::from_millis(ms);
            let elapsed = last.elapsed();
            if elapsed < gap {
                std::thread::sleep(gap - elapsed);
            }
        }
        self.last = Some(Instant::now());
    }
}

pub struct ChosenRelease {
    pub release: MusicBrainzRelease,
    pub source: &'static str,
}

fn fetch_fallback_album_release(
    summaries: &[MusicBrainzReleaseSummary],
    artist: &str,
    album: &str,
    context: &ReleaseLookupContext,
    credentials: &AlbumSourceCredentials,
    throttle: &mut Throttle,
) -> Option<ChosenRelease> {
    if summaries.is_empty() {
        return None;
    }
    let ranked: Vec<usize> =
        rank_musicbrainz_releases(summaries, artist, album, context.locals.len(), context.year)
            .into_iter()
            .filter(|index| {
                summaries
                    .get(*index)
                    .is_some_and(|summary| fallback_summary_is_relevant(summary, artist, album))
            })
            .collect();
    if ranked.is_empty() {
        return None;
    }
    let mut fallback: Option<ChosenRelease> = None;
    for index in ranked.iter().take(2) {
        throttle.wait(150);
        let Some(summary) = summaries.get(*index) else {
            continue;
        };
        let Ok(release) = fetch_album_release_with_credentials(&summary.id, credentials) else {
            continue;
        };
        let source = release_source_label(&release);
        if matched_local_count(&release, &context.locals) > 0 {
            return Some(ChosenRelease { release, source });
        }
        if fallback.is_none() {
            fallback = Some(ChosenRelease { release, source });
        }
    }
    fallback
}

#[allow(clippy::too_many_arguments)]
fn consider_fallback_source(
    search: Result<Vec<MusicBrainzReleaseSummary>, String>,
    artist: &str,
    album: &str,
    context: &ReleaseLookupContext,
    credentials: &AlbumSourceCredentials,
    throttle: &mut Throttle,
    fallback_release: &mut Option<ChosenRelease>,
) -> Option<ChosenRelease> {
    let Ok(summaries) = search else {
        return None;
    };
    let chosen =
        fetch_fallback_album_release(&summaries, artist, album, context, credentials, throttle)?;
    if matched_local_count(&chosen.release, &context.locals) > 0 {
        return Some(chosen);
    }
    if fallback_release.is_none() {
        *fallback_release = Some(chosen);
    }
    None
}

/// Fetch the release that best fits a local album, using MusicBrainz first
/// and falling back to the keyless and configured token-gated catalogs.
pub fn fetch_best_album_release(
    artist: &str,
    album: &str,
    context: &ReleaseLookupContext,
    allow_musicbrainz: bool,
    credentials: &AlbumSourceCredentials,
    health: &mut CatalogHealth,
    throttle: &mut Throttle,
) -> Result<ChosenRelease, String> {
    let mut musicbrainz_error: Option<String> = None;
    let mut musicbrainz_fallback: Option<ChosenRelease> = None;
    if allow_musicbrainz {
        if let Some(id) = context.release_id.as_deref() {
            match fetch_musicbrainz_release(id) {
                Ok(release) => {
                    return Ok(ChosenRelease {
                        release,
                        source: "MusicBrainz",
                    });
                }
                Err(error) => {
                    musicbrainz_error = Some(error);
                }
            }
        }
        match search_musicbrainz_releases(artist, album) {
            Ok(summaries) if !summaries.is_empty() => {
                let ranked = rank_musicbrainz_releases(
                    &summaries,
                    artist,
                    album,
                    context.locals.len(),
                    context.year,
                );
                let mut fallback: Option<MusicBrainzRelease> = None;
                let mut last_error: Option<String> = None;
                for index in ranked.iter().take(2) {
                    throttle.wait(1100);
                    let Some(summary) = summaries.get(*index) else {
                        continue;
                    };
                    match fetch_musicbrainz_release(&summary.id) {
                        Ok(release) => {
                            if matched_local_count(&release, &context.locals) > 0 {
                                return Ok(ChosenRelease {
                                    release,
                                    source: "MusicBrainz",
                                });
                            }
                            if fallback.is_none() {
                                fallback = Some(release);
                            }
                        }
                        Err(error) => last_error = Some(error),
                    }
                }
                if let Some(release) = fallback {
                    musicbrainz_fallback = Some(ChosenRelease {
                        release,
                        source: "MusicBrainz",
                    });
                } else if let Some(error) = last_error {
                    musicbrainz_error = Some(error);
                }
            }
            Ok(_) => {}
            Err(error) => {
                musicbrainz_error = Some(error);
            }
        }
    }

    let mut fallback_release: Option<ChosenRelease> = None;
    type AlbumSearchResult = Result<Vec<MusicBrainzReleaseSummary>, String>;
    type AlbumSearchFn = fn(&str, &str) -> AlbumSearchResult;
    let keyless: [(&'static str, AlbumSearchFn); 4] = [
        ("Deezer", search_deezer_albums),
        ("iTunes", search_itunes_albums),
        ("QQ Music", search_qq_albums),
        ("JioSaavn", search_jiosaavn_albums),
    ];
    let keyless_results: Vec<(&'static str, AlbumSearchResult)> = std::thread::scope(|scope| {
        let handles: Vec<_> = keyless
            .iter()
            .filter(|(catalog, _)| health.allows(catalog))
            .map(|(catalog, search)| {
                let (catalog, search) = (*catalog, *search);
                (catalog, scope.spawn(move || search(artist, album)))
            })
            .collect();
        handles
            .into_iter()
            .map(|(catalog, handle)| {
                let result = handle
                    .join()
                    .unwrap_or_else(|_| Err("Catalog search panicked.".to_string()));
                (catalog, result)
            })
            .collect()
    });
    for (catalog, result) in keyless_results {
        health.record(catalog, result.is_ok());
        if let Some(chosen) = consider_fallback_source(
            result,
            artist,
            album,
            context,
            credentials,
            throttle,
            &mut fallback_release,
        ) {
            return Ok(chosen);
        }
    }

    if credentials.discogs_configured() && health.allows("Discogs") {
        throttle.wait(1100);
        let result = search_discogs_albums(artist, album, &credentials.discogs_token);
        health.record("Discogs", result.is_ok());
        if let Some(chosen) = consider_fallback_source(
            result,
            artist,
            album,
            context,
            credentials,
            throttle,
            &mut fallback_release,
        ) {
            return Ok(chosen);
        }
    }
    if credentials.lastfm_configured() && health.allows("Last.fm") {
        throttle.wait(150);
        let result = search_lastfm_albums(artist, album, &credentials.lastfm_api_key);
        health.record("Last.fm", result.is_ok());
        if let Some(chosen) = consider_fallback_source(
            result,
            artist,
            album,
            context,
            credentials,
            throttle,
            &mut fallback_release,
        ) {
            return Ok(chosen);
        }
    }
    if credentials.genius_configured() && health.allows("Genius") {
        throttle.wait(150);
        let result = search_genius_albums(artist, album, &credentials.genius_token);
        health.record("Genius", result.is_ok());
        if let Some(chosen) = consider_fallback_source(
            result,
            artist,
            album,
            context,
            credentials,
            throttle,
            &mut fallback_release,
        ) {
            return Ok(chosen);
        }
    }
    if credentials.musixmatch_configured() && health.allows("Musixmatch") {
        throttle.wait(150);
        let result = search_musixmatch_albums(artist, album, &credentials.musixmatch_api_key);
        health.record("Musixmatch", result.is_ok());
        if let Some(chosen) = consider_fallback_source(
            result,
            artist,
            album,
            context,
            credentials,
            throttle,
            &mut fallback_release,
        ) {
            return Ok(chosen);
        }
    }
    if credentials.spotify_configured() && health.allows("Spotify") {
        throttle.wait(150);
        let result = search_spotify_albums(
            artist,
            album,
            &credentials.spotify_client_id,
            &credentials.spotify_client_secret,
        );
        health.record("Spotify", result.is_ok());
        if let Some(chosen) = consider_fallback_source(
            result,
            artist,
            album,
            context,
            credentials,
            throttle,
            &mut fallback_release,
        ) {
            return Ok(chosen);
        }
    }

    if let Some(chosen) = fallback_release {
        return Ok(chosen);
    }
    if let Some(chosen) = musicbrainz_fallback {
        return Ok(chosen);
    }
    let sources = join_source_labels(&active_album_source_labels(credentials));
    Err(musicbrainz_error
        .unwrap_or_else(|| format!("No release found for “{artist} — {album}” on {sources}.")))
}

/// The missing release tracks for one local album, in the same shape the
/// GUI's export chips use.
pub fn missing_entries_for_album(
    album: &str,
    release: &MusicBrainzRelease,
    locals: &[MusicBrainzReleaseLocalTrack],
) -> Vec<MissingTrackEntry> {
    let source = release_source_label(release).to_string();
    missing_release_tracks(release, locals)
        .into_iter()
        .map(|track| {
            let artist = if track.artist.trim().is_empty() {
                release.summary.artist.trim().to_string()
            } else {
                track.artist.trim().to_string()
            };
            let search_query = format!("{} {}", track.title.trim(), artist)
                .trim()
                .to_string();
            MissingTrackEntry {
                album: album.to_string(),
                album_artist: release.summary.artist.clone(),
                title: track.title.clone(),
                display_title: track.display_title(),
                detail: track.display_detail(),
                catalog: source.clone(),
                youtube_url: youtube_search_url(&search_query),
                search_query,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(album: &str, artist: &str, title: &str) -> MissingTrackEntry {
        let search_query = format!("{title} {artist}");
        MissingTrackEntry {
            album: album.to_string(),
            album_artist: artist.to_string(),
            title: title.to_string(),
            display_title: format!("01 · {title}"),
            detail: "Disc 1 · 3:45 · Artist".to_string(),
            catalog: "MusicBrainz".to_string(),
            youtube_url: youtube_search_url(&search_query),
            search_query,
        }
    }

    #[test]
    fn percent_encodes_search_queries() {
        assert_eq!(percent_encode_query("a b&c"), "a+b%26c");
        assert_eq!(
            youtube_search_url("  Cold Hart "),
            "https://www.youtube.com/results?search_query=Cold+Hart"
        );
    }

    #[test]
    fn csv_escapes_and_includes_search_url() {
        let entries = vec![entry("Album, One", "A \"B\"", "Song")];
        let csv = missing_tracks_csv(&entries);
        assert!(csv.starts_with("Album,Album Artist,Track,Title"));
        assert!(csv.contains("\"Album, One\",\"A \"\"B\"\"\""));
        assert!(csv.contains("https://www.youtube.com/results?search_query=Song+A+%22B%22"));
    }

    #[test]
    fn txt_groups_albums_and_lists_search_terms() {
        let entries = vec![
            entry("Album", "Artist", "One"),
            entry("Album", "Artist", "Two"),
            entry("Other", "Artist", "Three"),
        ];
        let text = missing_tracks_txt(&entries, "2026-01-02 03:04 UTC");
        assert!(text.contains("2 album(s) · 3 missing song(s)"));
        assert!(text.contains("Album — Artist (2 missing, MusicBrainz)"));
        assert!(text.contains("Artist - One"));
        assert!(text.contains("Exported: 2026-01-02 03:04 UTC"));
    }

    #[test]
    fn html_escapes_markup_and_links_search() {
        let entries = vec![entry("<Album>", "A&B", "Song")];
        let html = missing_tracks_html(&entries, "2026-01-02 03:04 UTC");
        assert!(html.contains("&lt;Album&gt;"));
        assert!(html.contains("A&amp;B"));
        assert!(html.contains("rel=\"noopener\""));
        assert!(html.contains("search_query=Song+A%26B"));
    }

    #[test]
    fn json_has_tracks_and_urls() {
        let entries = vec![entry("Album", "Artist", "Song")];
        let body = missing_tracks_json(&entries, "2026-01-02 03:04 UTC");
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["total_missing"], 1);
        assert_eq!(parsed["albums"], 1);
        assert_eq!(parsed["tracks"][0]["title"], "Song");
        assert!(parsed["tracks"][0]["youtube_url"]
            .as_str()
            .unwrap()
            .contains("search_query=Song+Artist"));
    }

    #[test]
    fn catalog_health_disables_after_limit_and_recovers() {
        let mut health = CatalogHealth::new();
        for _ in 0..CATALOG_FAILURE_LIMIT {
            assert!(health.allows("Deezer"));
            health.record("Deezer", false);
        }
        assert!(!health.allows("Deezer"));
        assert_eq!(health.take_newly_disabled(), vec!["Deezer"]);
        health.record("Deezer", true);
        assert!(health.allows("Deezer"));
    }

    #[test]
    fn relevance_gate_rejects_unrelated_fallback_hits() {
        let summary = MusicBrainzReleaseSummary {
            title: "Completely Different Album".to_string(),
            artist: "Somebody Else".to_string(),
            ..Default::default()
        };
        assert!(!fallback_summary_is_relevant(
            &summary,
            "Cold Hart",
            "Anxiety"
        ));
        let good = MusicBrainzReleaseSummary {
            title: "Anxiety".to_string(),
            artist: "Cold Hart".to_string(),
            ..Default::default()
        };
        assert!(fallback_summary_is_relevant(&good, "Cold Hart", "Anxiety"));
    }

    #[test]
    fn missing_entries_mark_unmatched_release_tracks() {
        let release = MusicBrainzRelease {
            summary: MusicBrainzReleaseSummary {
                id: "rel-1".to_string(),
                title: "Album".to_string(),
                artist: "Artist".to_string(),
                ..Default::default()
            },
            tracks: vec![
                lyrics_core::MusicBrainzReleaseTrack {
                    disc_number: 1,
                    position: 1,
                    number: "1".to_string(),
                    title: "One".to_string(),
                    artist: "Artist".to_string(),
                    ..Default::default()
                },
                lyrics_core::MusicBrainzReleaseTrack {
                    disc_number: 1,
                    position: 2,
                    number: "2".to_string(),
                    title: "Two".to_string(),
                    artist: "Artist".to_string(),
                    ..Default::default()
                },
            ],
        };
        let locals = vec![MusicBrainzReleaseLocalTrack {
            path: "/music/one.flac".to_string(),
            title: "One".to_string(),
            artist: "Artist".to_string(),
            album: "Album".to_string(),
            duration_secs: Some(180.0),
            track_number: Some(1),
            disc_number: Some(1),
            ..Default::default()
        }];
        let entries = missing_entries_for_album("Album", &release, &locals);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].title, "Two");
        assert_eq!(entries[0].catalog, "MusicBrainz");
        assert_eq!(entries[0].album_artist, "Artist");
        assert!(entries[0].youtube_url.contains("search_query=Two+Artist"));
    }
}
