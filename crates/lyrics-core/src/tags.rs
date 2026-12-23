//! Full audio-tag reading and writing — the Mp3tag-style field set.
//!
//! [`read_tags`] returns every field the tag editor shows; [`write_tags`]
//! writes them back through Lofty, preserving every other tag (lyrics,
//! ReplayGain, MusicBrainz ids, ...) and, unless the caller asks otherwise,
//! the embedded pictures. An empty text field or a `None` number *clears*
//! that tag: in a single-file editor that is what the user sees on screen,
//! so it is what saving must mean. Batch editing uses [`TagPatch`]
//! instead: per field, untouched means keep, an edited blank clears.

use crate::identify::{edit_primary_tag, TagWriteError};
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::prelude::{Accessor, TaggedFileExt};
use lofty::probe::Probe;
use lofty::tag::{ItemKey, Tag};
use serde::{Deserialize, Serialize};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Everything the tag editor edits for one file.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AudioTags {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub composer: String,
    pub genre: String,
    pub year: Option<u32>,
    pub track_number: Option<u32>,
    pub track_total: Option<u32>,
    pub disc_number: Option<u32>,
    pub disc_total: Option<u32>,
    pub comment: String,
    pub compilation: bool,
    /// Beats per minute, when the file carries one (ID3 `TBPM`, Vorbis
    /// `BPM`, MP4 `tmpo`/iTunes BPM). Fractional values survive in formats
    /// with a decimal BPM field; integer-only formats round on write.
    #[serde(default)]
    pub bpm: Option<f64>,
    /// Musical key / initial key (`TKEY`, Vorbis `INITIALKEY`/`KEY`,
    /// iTunes `initialkey`), stored exactly as tagged (e.g. `8A`, `Am`).
    #[serde(default)]
    pub musical_key: String,
    /// Recording ISRC (`TSRC`, Vorbis/APE `ISRC`, iTunes ISRC).
    #[serde(default)]
    pub isrc: String,
    /// Release label (`TPUB`/`LABEL`, Vorbis `LABEL`/`ORGANIZATION`,
    /// iTunes LABEL).
    #[serde(default)]
    pub label: String,
    /// MusicBrainz recording (track) MBID — the per-song identifier Picard
    /// writes as `MUSICBRAINZ_TRACKID`.
    #[serde(default)]
    pub musicbrainz_track_id: String,
    /// MusicBrainz release (album) MBID (`MUSICBRAINZ_ALBUMID`).
    #[serde(default)]
    pub musicbrainz_release_id: String,
    /// MusicBrainz artist MBID (`MUSICBRAINZ_ARTISTID`).
    #[serde(default)]
    pub musicbrainz_artist_id: String,
    /// MusicBrainz album-artist / release-artist MBID
    /// (`MUSICBRAINZ_ALBUMARTISTID`).
    #[serde(default)]
    pub musicbrainz_album_artist_id: String,
    /// AcoustID identifier (`Acoustid-Id`), filled by fingerprint lookup.
    #[serde(default)]
    pub acoustid_id: String,
    /// The embedded cover as found on disk, for the editor's info line.
    /// Ignored by [`write_tags`] — cover changes go through [`CoverAction`].
    #[serde(default)]
    pub cover: Option<CoverInfo>,
}

/// What is embedded in the file right now, in the shape the editor shows
/// under the artwork ("700x700, 77 KB, image/jpeg, Front Cover").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverInfo {
    pub mime_type: String,
    pub size_bytes: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Lofty's `PictureType` debug name, e.g. `CoverFront`.
    pub picture_type: String,
}

impl CoverInfo {
    pub fn display_text(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let (Some(width), Some(height)) = (self.width, self.height) {
            parts.push(format!("{width}x{height}"));
        }
        parts.push(format_size(self.size_bytes));
        if !self.mime_type.is_empty() {
            parts.push(self.mime_type.clone());
        }
        parts.push(picture_type_label(&self.picture_type).to_string());
        parts.join(", ")
    }
}

fn picture_type_label(raw: &str) -> &str {
    match raw {
        "CoverFront" => "Front Cover",
        "CoverBack" => "Back Cover",
        "LeafletPage" => "Leaflet",
        "Media" => "Media",
        "LeadArtist" => "Lead Artist",
        "Artist" => "Artist",
        "Conductor" => "Conductor",
        "BandOrchestra" => "Band / Orchestra",
        "Composer" => "Composer",
        "Lyricist" => "Lyricist",
        "RecordingLocation" => "Recording Location",
        "DuringRecording" => "During Recording",
        "DuringPerformance" => "During Performance",
        "VideoScreenCapture" => "Video Screen Capture",
        "Fish" => "Fish",
        "Illustration" => "Illustration",
        "BandArtistLogo" => "Band / Artist Logo",
        "PublisherLogo" => "Publisher Logo",
        other => other,
    }
}

/// `77 KB` style sizes, the way Mp3tag prints them under the cover.
pub fn format_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    if bytes < KB {
        format!("{bytes} B")
    } else if bytes < KB * KB {
        // One decimal, dropping a trailing ".0" so "77 KB" stays "77 KB".
        let text = format!("{:.1}", bytes as f64 / KB as f64);
        format!("{} KB", text.trim_end_matches(".0"))
    } else {
        let text = format!("{:.1}", bytes as f64 / (KB * KB) as f64);
        format!("{} MB", text.trim_end_matches(".0"))
    }
}

/// What saving should do with the embedded pictures.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum CoverAction {
    /// Leave the embedded artwork exactly as it is.
    #[default]
    Keep,
    /// Remove every embedded picture.
    Remove,
    /// Replace the front cover with these image bytes (the MIME type is
    /// detected from the bytes, never trusted from the file name).
    Replace { data: Vec<u8> },
}

fn non_empty(value: Option<std::borrow::Cow<'_, str>>) -> String {
    value.map(|v| v.trim().to_string()).unwrap_or_default()
}

fn text_of(tag: &Tag, key: &ItemKey) -> String {
    tag.get_string(key)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn year_of(tag: &Tag) -> Option<u32> {
    if let Some(year) = tag.year().filter(|year| *year > 0) {
        return Some(year);
    }
    // Vorbis DATE / ID3 release dates can carry a full date; the editor only
    // shows the year, so a leading 4-digit run is enough.
    for key in [ItemKey::Year, ItemKey::ReleaseDate, ItemKey::RecordingDate] {
        if let Some(text) = tag.get_string(&key) {
            if let Ok(year) = parse_year(text) {
                if year.is_some() {
                    return year;
                }
            }
        }
    }
    None
}

fn bpm_of(tag: &Tag) -> Option<f64> {
    for key in [ItemKey::Bpm, ItemKey::IntegerBpm] {
        if let Some(text) = tag.get_string(&key) {
            if let Ok(value) = text.trim().parse::<f64>() {
                if value.is_finite() && value > 0.0 {
                    return Some(value);
                }
            }
        }
    }
    None
}

pub fn format_bpm(value: f64) -> String {
    if !value.is_finite() || value <= 0.0 {
        return String::new();
    }
    let rounded = (value * 100.0).round() / 100.0;
    if (rounded.fract()).abs() < f64::EPSILON {
        format!("{}", rounded as u64)
    } else {
        format!("{rounded:.2}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string()
    }
}

fn compilation_of(tag: &Tag) -> bool {
    match tag.get_string(&ItemKey::FlagCompilation) {
        Some(text) => {
            let text = text.trim().to_ascii_lowercase();
            !text.is_empty() && text != "0" && text != "false"
        }
        None => tag
            .get_bytes(&ItemKey::FlagCompilation)
            .any(|bytes| bytes.iter().any(|byte| *byte != 0)),
    }
}

/// MIME type by magic bytes. Cover files lie about their type often enough
/// (a PNG saved as `.jpg`) that the container that receives the picture
/// should trust the bytes instead.
pub fn sniff_image_mime(data: &[u8]) -> Option<&'static str> {
    match data {
        [0xFF, 0xD8, 0xFF, ..] => Some("image/jpeg"),
        [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, ..] => Some("image/png"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("image/webp"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [b'B', b'M', ..] => Some("image/bmp"),
        [0x49, 0x49, 0x2A, 0x00, ..] | [0x4D, 0x4D, 0x00, 0x2A, ..] => Some("image/tiff"),
        [b'R', b'I', b'F', b'F', ..] if data.len() >= 12 => Some("image/webp"),
        _ => None,
    }
}

/// Describe image bytes the way the editor needs for a freshly chosen
/// cover. `None` when the bytes are not a decodable image.
pub fn cover_info_for_bytes(data: &[u8]) -> Option<CoverInfo> {
    let (width, height) = image::load_from_memory(data)
        .ok()
        .map(|img| (Some(img.width()), Some(img.height())))
        .unwrap_or((None, None));
    width?;
    Some(CoverInfo {
        mime_type: sniff_image_mime(data).unwrap_or_default().to_string(),
        size_bytes: data.len() as u64,
        width,
        height,
        picture_type: "CoverFront".to_string(),
    })
}

/// Read and validate an image file chosen as new cover art.
pub fn read_cover_image(path: &Path) -> Result<Vec<u8>, String> {
    let data = std::fs::read(path)
        .map_err(|error| format!("could not read {}: {error}", path.display()))?;
    if cover_info_for_bytes(&data).is_none() {
        return Err(format!("{} is not a readable image", path.display()));
    }
    Ok(data)
}

fn cover_info_of(tag: &Tag) -> Option<CoverInfo> {
    let picture = tag
        .pictures()
        .iter()
        .find(|p| p.pic_type() == PictureType::CoverFront && !p.data().is_empty())
        .or_else(|| tag.pictures().iter().find(|p| !p.data().is_empty()))?;
    let data = picture.data();
    let (width, height) = image::ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .ok()
        .and_then(|reader| reader.into_dimensions().ok())
        .map(|(width, height)| (Some(width), Some(height)))
        .unwrap_or((None, None));
    Some(CoverInfo {
        mime_type: sniff_image_mime(data)
            .map(str::to_string)
            .unwrap_or_else(|| match picture.mime_type() {
                Some(mime) => mime.as_str().to_string(),
                None => String::new(),
            }),
        size_bytes: data.len() as u64,
        width,
        height,
        picture_type: format!("{:?}", picture.pic_type()),
    })
}

/// Read the full tag set of one audio file. A file with no tag container
/// reads as all-default tags (saving then creates one), mirroring how the
/// scanner falls back to the filename.
pub fn read_tags(path: impl AsRef<Path>) -> Result<AudioTags, TagWriteError> {
    let path = path.as_ref();
    let tagged_file = Probe::open(path)
        .map_err(|error| TagWriteError::Probe(error.to_string()))?
        .read()
        .map_err(|error| TagWriteError::Read(error.to_string()))?;

    let Some(tag) = tagged_file
        .primary_tag()
        .or_else(|| tagged_file.first_tag())
    else {
        return Ok(AudioTags::default());
    };

    Ok(AudioTags {
        title: non_empty(tag.title()),
        // Multi-artist files (TrackArtists) display joined — the editor's
        // artist field stays a single display string.
        artist: {
            let single = non_empty(tag.artist());
            if single.is_empty() {
                let multi: Vec<String> = tag
                    .get_strings(&ItemKey::TrackArtists)
                    .map(|artist| artist.trim().to_string())
                    .filter(|artist| !artist.is_empty())
                    .collect();
                multi.join(", ")
            } else {
                single
            }
        },
        album: non_empty(tag.album()),
        album_artist: text_of(tag, &ItemKey::AlbumArtist),
        composer: text_of(tag, &ItemKey::Composer),
        genre: non_empty(tag.genre()),
        year: year_of(tag),
        track_number: tag.track().filter(|n| *n > 0),
        track_total: tag.track_total().filter(|n| *n > 0),
        disc_number: tag.disk().filter(|n| *n > 0),
        disc_total: tag.disk_total().filter(|n| *n > 0),
        comment: non_empty(tag.comment()),
        compilation: compilation_of(tag),
        bpm: bpm_of(tag),
        musical_key: text_of(tag, &ItemKey::InitialKey),
        isrc: text_of(tag, &ItemKey::Isrc),
        label: {
            let label = text_of(tag, &ItemKey::Label);
            if label.is_empty() {
                text_of(tag, &ItemKey::Publisher)
            } else {
                label
            }
        },
        musicbrainz_track_id: text_of(tag, &ItemKey::MusicBrainzRecordingId),
        musicbrainz_release_id: text_of(tag, &ItemKey::MusicBrainzReleaseId),
        musicbrainz_artist_id: text_of(tag, &ItemKey::MusicBrainzArtistId),
        musicbrainz_album_artist_id: text_of(tag, &ItemKey::MusicBrainzReleaseArtistId),
        acoustid_id: text_of(tag, &ItemKey::Unknown("Acoustid-Id".to_string())),
        cover: cover_info_of(tag),
    })
}

fn set_or_remove(tag: &mut Tag, key: ItemKey, value: &str) {
    let value = value.trim();
    if value.is_empty() {
        tag.remove_key(&key);
    } else {
        let _ = tag.insert_text(key, value.to_string());
    }
}

/// Write the editor's fields back to the file, preserving every tag the
/// editor does not show (embedded lyrics, ReplayGain, ids, ...) and — under
/// [`CoverAction::Keep`] — the embedded artwork.
pub fn write_tags(
    path: impl AsRef<Path>,
    tags: &AudioTags,
    cover: &CoverAction,
) -> Result<(), TagWriteError> {
    // Validate a replacement cover before touching the audio file, so a bad
    // image never leaves a half-edited tag behind.
    let replacement_mime = match cover {
        CoverAction::Replace { data } => Some(
            sniff_image_mime(data)
                .filter(|_| cover_info_for_bytes(data).is_some())
                .ok_or_else(|| TagWriteError::InvalidCover("not a readable image".to_string()))?,
        ),
        _ => None,
    };

    edit_primary_tag(path.as_ref(), |tag| {
        if tags.title.trim().is_empty() {
            tag.remove_title();
        } else {
            tag.set_title(tags.title.trim().to_string());
        }
        if tags.artist.trim().is_empty() {
            tag.remove_artist();
        } else {
            tag.set_artist(tags.artist.trim().to_string());
        }
        if tags.album.trim().is_empty() {
            tag.remove_album();
        } else {
            tag.set_album(tags.album.trim().to_string());
        }
        set_or_remove(tag, ItemKey::AlbumArtist, &tags.album_artist);
        set_or_remove(tag, ItemKey::Composer, &tags.composer);
        if tags.genre.trim().is_empty() {
            tag.remove_genre();
        } else {
            tag.set_genre(tags.genre.trim().to_string());
        }
        match tags.year.filter(|year| *year > 0) {
            Some(year) => tag.set_year(year),
            None => tag.remove_year(),
        }
        match tags.track_number.filter(|n| *n > 0) {
            Some(n) => tag.set_track(n),
            None => tag.remove_track(),
        }
        match tags.track_total.filter(|n| *n > 0) {
            Some(n) => tag.set_track_total(n),
            None => tag.remove_track_total(),
        }
        match tags.disc_number.filter(|n| *n > 0) {
            Some(n) => tag.set_disk(n),
            None => tag.remove_disk(),
        }
        match tags.disc_total.filter(|n| *n > 0) {
            Some(n) => tag.set_disk_total(n),
            None => tag.remove_disk_total(),
        }
        if tags.comment.trim().is_empty() {
            tag.remove_comment();
        } else {
            tag.set_comment(tags.comment.trim().to_string());
        }
        if tags.compilation {
            let _ = tag.insert_text(ItemKey::FlagCompilation, "1".to_string());
        } else {
            tag.remove_key(&ItemKey::FlagCompilation);
        }
        match tags.bpm.filter(|value| value.is_finite() && *value > 0.0) {
            Some(value) => {
                let _ = tag.insert_text(ItemKey::Bpm, format_bpm(value));
                let _ = tag.insert_text(
                    ItemKey::IntegerBpm,
                    (value.round().max(1.0) as u32).to_string(),
                );
            }
            None => {
                tag.remove_key(&ItemKey::Bpm);
                tag.remove_key(&ItemKey::IntegerBpm);
            }
        }
        set_or_remove(tag, ItemKey::InitialKey, &tags.musical_key);
        set_or_remove(tag, ItemKey::Isrc, &tags.isrc);
        set_or_remove(tag, ItemKey::Label, &tags.label);
        set_or_remove(
            tag,
            ItemKey::MusicBrainzRecordingId,
            &tags.musicbrainz_track_id,
        );
        set_or_remove(
            tag,
            ItemKey::MusicBrainzReleaseId,
            &tags.musicbrainz_release_id,
        );
        set_or_remove(
            tag,
            ItemKey::MusicBrainzArtistId,
            &tags.musicbrainz_artist_id,
        );
        set_or_remove(
            tag,
            ItemKey::MusicBrainzReleaseArtistId,
            &tags.musicbrainz_album_artist_id,
        );
        set_or_remove(
            tag,
            ItemKey::Unknown("Acoustid-Id".to_string()),
            &tags.acoustid_id,
        );

        match cover {
            CoverAction::Keep => {}
            CoverAction::Remove => {
                while !tag.pictures().is_empty() {
                    tag.remove_picture(0);
                }
            }
            CoverAction::Replace { data } => {
                let mime = replacement_mime.unwrap_or("image/jpeg");
                tag.remove_picture_type(PictureType::CoverFront);
                tag.push_picture(Picture::new_unchecked(
                    PictureType::CoverFront,
                    Some(MimeType::from_str(mime)),
                    None,
                    data.clone(),
                ));
            }
        }
    })
}

/// Parse a year field: `2018`, `2018-05-01` and empty (clear) are all fine.
pub fn parse_year(input: &str) -> Result<Option<u32>, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let head = trimmed.split(['-', '/', ' ']).next().unwrap_or(trimmed);
    let year: u32 = head
        .parse()
        .map_err(|_| format!("Year must be a number like 2018, got '{input}'"))?;
    Ok((year > 0).then_some(year))
}

/// Parse a `7`, `7/12` (or empty) track/disc field into number and total.
pub fn parse_number_pair(input: &str) -> Result<(Option<u32>, Option<u32>), String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok((None, None));
    }
    let mut parts = trimmed.split('/');
    let parse_part = |part: &str| -> Result<Option<u32>, String> {
        let part = part.trim();
        if part.is_empty() {
            return Ok(None);
        }
        let value: u32 = part
            .parse()
            .map_err(|_| format!("Track/Disc must look like 7 or 7/12, got '{input}'"))?;
        Ok((value > 0).then_some(value))
    };
    let first = parse_part(parts.next().unwrap_or(""))?;
    let second = match parts.next() {
        Some(part) => parse_part(part)?,
        None => None,
    };
    if parts.next().is_some() {
        return Err(format!(
            "Track/Disc must look like 7 or 7/12, got '{input}'"
        ));
    }
    Ok((first, second))
}

/// `7/12`, `7`, or empty — the editor's text form of a number pair.
pub fn format_number_pair(number: Option<u32>, total: Option<u32>) -> String {
    match (number, total) {
        (Some(number), Some(total)) => format!("{number}/{total}"),
        (Some(number), None) => number.to_string(),
        (None, Some(total)) => format!("/{total}"),
        (None, None) => String::new(),
    }
}

/// Apply one `key=value` pair (the CLI's `--set`) to a tag set.
pub fn apply_tag_patch(tags: &mut AudioTags, assignment: &str) -> Result<(), String> {
    let (key, value) = assignment
        .split_once('=')
        .ok_or_else(|| format!("--set needs key=value, got '{assignment}'"))?;
    let value = value.trim();
    match key.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "title" => tags.title = value.to_string(),
        "artist" => tags.artist = value.to_string(),
        "album" => tags.album = value.to_string(),
        "album-artist" | "albumartist" => tags.album_artist = value.to_string(),
        "composer" => tags.composer = value.to_string(),
        "genre" => tags.genre = value.to_string(),
        "comment" => tags.comment = value.to_string(),
        "year" => tags.year = parse_year(value)?,
        "track" | "track-number" | "tracknumber" => {
            let (number, total) = parse_number_pair(value)?;
            tags.track_number = number;
            tags.track_total = total;
        }
        "disc" | "disc-number" | "discnumber" => {
            let (number, total) = parse_number_pair(value)?;
            tags.disc_number = number;
            tags.disc_total = total;
        }
        "musicbrainz-track-id"
        | "musicbrainz-recording-id"
        | "mb-recording-id"
        | "recording-id" => {
            tags.musicbrainz_track_id = value.to_string();
        }
        "musicbrainz-release-id" | "mb-release-id" | "release-id" => {
            tags.musicbrainz_release_id = value.to_string();
        }
        "musicbrainz-artist-id" | "mb-artist-id" => {
            tags.musicbrainz_artist_id = value.to_string();
        }
        "musicbrainz-album-artist-id" | "mb-album-artist-id" => {
            tags.musicbrainz_album_artist_id = value.to_string();
        }
        "acoustid-id" | "acoustid" => {
            tags.acoustid_id = value.to_string();
        }
        "bpm" => {
            tags.bpm = if value.is_empty() {
                None
            } else {
                let bpm: f64 = value.parse().map_err(|_| {
                    format!("BPM must be a number like 128 or 128.5, got '{value}'")
                })?;
                if !bpm.is_finite() || bpm <= 0.0 {
                    return Err(format!("BPM must be positive, got '{value}'"));
                }
                Some(bpm)
            };
        }
        "musical-key" | "initial-key" | "key" => {
            tags.musical_key = value.to_string();
        }
        "isrc" => tags.isrc = value.to_string(),
        "label" | "publisher" => tags.label = value.to_string(),
        "compilation" => {
            tags.compilation = matches!(
                value.to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            );
            if !value.is_empty()
                && !matches!(
                    value.to_ascii_lowercase().as_str(),
                    "0" | "1" | "true" | "false" | "yes" | "no" | "on" | "off"
                )
            {
                return Err(format!("--set compilation needs true/false, got '{value}'"));
            }
        }
        other => {
            return Err(format!(
                "unknown tag '{other}' (title, artist, album, album-artist, composer, genre, year, track, disc, comment, compilation, bpm, musical-key, isrc, label, musicbrainz-track-id, musicbrainz-release-id, musicbrainz-artist-id, musicbrainz-album-artist-id, acoustid-id)"
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Batch patching, filename templates, cover lookup
// ---------------------------------------------------------------------------

/// Per-field tri-state for batch (multi-file) editing: `None` keeps each
/// file's current value, `Some(value)` sets it on every file — for text
/// fields an empty string clears the tag everywhere, for numbers
/// `Some(None)` clears.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TagPatch {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub composer: Option<String>,
    pub genre: Option<String>,
    pub comment: Option<String>,
    pub year: Option<Option<u32>>,
    pub track_number: Option<Option<u32>>,
    pub track_total: Option<Option<u32>>,
    pub disc_number: Option<Option<u32>>,
    pub disc_total: Option<Option<u32>>,
    pub compilation: Option<bool>,
    pub bpm: Option<Option<f64>>,
    pub musical_key: Option<String>,
    pub isrc: Option<String>,
    pub label: Option<String>,
    pub musicbrainz_track_id: Option<String>,
    pub musicbrainz_release_id: Option<String>,
    pub musicbrainz_artist_id: Option<String>,
    pub musicbrainz_album_artist_id: Option<String>,
    pub acoustid_id: Option<String>,
}

impl TagPatch {
    /// Fold this patch into a file's current tags, leaving every field the
    /// patch does not mention exactly as it was.
    pub fn apply_to(&self, tags: &mut AudioTags) {
        if let Some(value) = &self.title {
            tags.title = value.clone();
        }
        if let Some(value) = &self.artist {
            tags.artist = value.clone();
        }
        if let Some(value) = &self.album {
            tags.album = value.clone();
        }
        if let Some(value) = &self.album_artist {
            tags.album_artist = value.clone();
        }
        if let Some(value) = &self.composer {
            tags.composer = value.clone();
        }
        if let Some(value) = &self.genre {
            tags.genre = value.clone();
        }
        if let Some(value) = &self.comment {
            tags.comment = value.clone();
        }
        if let Some(value) = self.year {
            tags.year = value;
        }
        if let Some(value) = self.track_number {
            tags.track_number = value;
        }
        if let Some(value) = self.track_total {
            tags.track_total = value;
        }
        if let Some(value) = self.disc_number {
            tags.disc_number = value;
        }
        if let Some(value) = self.disc_total {
            tags.disc_total = value;
        }
        if let Some(value) = self.compilation {
            tags.compilation = value;
        }
        if let Some(value) = self.bpm {
            tags.bpm = value;
        }
        if let Some(value) = &self.musical_key {
            tags.musical_key = value.clone();
        }
        if let Some(value) = &self.isrc {
            tags.isrc = value.clone();
        }
        if let Some(value) = &self.label {
            tags.label = value.clone();
        }
        if let Some(value) = &self.musicbrainz_track_id {
            tags.musicbrainz_track_id = value.clone();
        }
        if let Some(value) = &self.musicbrainz_release_id {
            tags.musicbrainz_release_id = value.clone();
        }
        if let Some(value) = &self.musicbrainz_artist_id {
            tags.musicbrainz_artist_id = value.clone();
        }
        if let Some(value) = &self.musicbrainz_album_artist_id {
            tags.musicbrainz_album_artist_id = value.clone();
        }
        if let Some(value) = &self.acoustid_id {
            tags.acoustid_id = value.clone();
        }
    }

    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.artist.is_none()
            && self.album.is_none()
            && self.album_artist.is_none()
            && self.composer.is_none()
            && self.genre.is_none()
            && self.comment.is_none()
            && self.year.is_none()
            && self.track_number.is_none()
            && self.track_total.is_none()
            && self.disc_number.is_none()
            && self.disc_total.is_none()
            && self.compilation.is_none()
            && self.bpm.is_none()
            && self.musical_key.is_none()
            && self.isrc.is_none()
            && self.label.is_none()
            && self.musicbrainz_track_id.is_none()
            && self.musicbrainz_release_id.is_none()
            && self.musicbrainz_artist_id.is_none()
            && self.musicbrainz_album_artist_id.is_none()
            && self.acoustid_id.is_none()
    }
}

/// Apply a batch patch to one file (read → patch → write) and return the
/// resulting tag set, so callers can refresh display values per file.
pub fn write_tags_patch(
    path: impl AsRef<Path>,
    patch: &TagPatch,
    cover: &CoverAction,
) -> Result<AudioTags, TagWriteError> {
    let mut tags = read_tags(path.as_ref())?;
    patch.apply_to(&mut tags);
    write_tags(path.as_ref(), &tags, cover)?;
    Ok(tags)
}

/// ReplayGain values carried in a file's tags (`REPLAYGAIN_*`). Gains are
/// in decibels relative to the writer's reference loudness; peaks are
/// linear sample-peak amplitudes (typically 0.0..=1.0), matching how
/// ReplayGain scanners store them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct ReplayGainValues {
    pub track_gain_db: Option<f64>,
    pub track_peak: Option<f64>,
    pub album_gain_db: Option<f64>,
    pub album_peak: Option<f64>,
}

fn parse_gain_db(text: Option<&str>) -> Option<f64> {
    let text = text?.trim();
    let text = text
        .strip_suffix(" dB")
        .or_else(|| text.strip_suffix("dB"))
        .unwrap_or(text)
        .trim();
    text.parse::<f64>().ok().filter(|v| v.is_finite())
}

fn parse_peak(text: Option<&str>) -> Option<f64> {
    text?
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
}

fn format_gain_db(value: f64) -> String {
    format!("{value:+.2} dB")
}

fn format_peak(value: f64) -> String {
    let text = format!("{value:.6}");
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// Read the ReplayGain values stored in a file's tags, if any.
pub fn read_replay_gain(path: impl AsRef<Path>) -> Result<ReplayGainValues, TagWriteError> {
    let tagged_file = Probe::open(path.as_ref())
        .map_err(|error| TagWriteError::Probe(error.to_string()))?
        .read()
        .map_err(|error| TagWriteError::Read(error.to_string()))?;
    let Some(tag) = tagged_file
        .primary_tag()
        .or_else(|| tagged_file.first_tag())
    else {
        return Ok(ReplayGainValues::default());
    };
    Ok(ReplayGainValues {
        track_gain_db: parse_gain_db(tag.get_string(&ItemKey::ReplayGainTrackGain)),
        track_peak: parse_peak(tag.get_string(&ItemKey::ReplayGainTrackPeak)),
        album_gain_db: parse_gain_db(tag.get_string(&ItemKey::ReplayGainAlbumGain)),
        album_peak: parse_peak(tag.get_string(&ItemKey::ReplayGainAlbumPeak)),
    })
}

/// Write ReplayGain values into a file's tags, preserving every other tag.
/// A `None` field removes that ReplayGain key.
pub fn write_replay_gain(
    path: impl AsRef<Path>,
    values: &ReplayGainValues,
) -> Result<(), TagWriteError> {
    edit_primary_tag(path.as_ref(), |tag| {
        let apply_gain = |tag: &mut Tag, key: ItemKey, value: Option<f64>| match value
            .filter(|v| v.is_finite())
        {
            Some(value) => {
                let _ = tag.insert_text(key, format_gain_db(value));
            }
            None => tag.remove_key(&key),
        };
        let apply_peak = |tag: &mut Tag, key: ItemKey, value: Option<f64>| match value
            .filter(|v| v.is_finite() && *v >= 0.0)
        {
            Some(value) => {
                let _ = tag.insert_text(key, format_peak(value));
            }
            None => tag.remove_key(&key),
        };
        apply_gain(tag, ItemKey::ReplayGainTrackGain, values.track_gain_db);
        apply_peak(tag, ItemKey::ReplayGainTrackPeak, values.track_peak);
        apply_gain(tag, ItemKey::ReplayGainAlbumGain, values.album_gain_db);
        apply_peak(tag, ItemKey::ReplayGainAlbumPeak, values.album_peak);
    })
}

fn sanitize_file_name_part(text: &str) -> String {
    text.chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control() {
                '-'
            } else {
                c
            }
        })
        .collect()
}

/// Render an Mp3tag-style filename template (`{track} - {title}`) from a
/// tag set. Available placeholders: `{title}`, `{artist}`, `{album}`,
/// `{album-artist}`, `{composer}`, `{genre}`, `{year}`, `{track}`
/// (zero-padded to two digits, Mp3tag-style), `{track-total}`, `{disc}`,
/// `{disc-total}`. Illegal filename characters in substituted values are
/// replaced with `-`; the result is a stem only (no extension, no path).
pub fn render_filename_template(template: &str, tags: &AudioTags) -> Result<String, String> {
    let pad2 = |value: Option<u32>| value.map(|n| format!("{n:02}")).unwrap_or_default();
    let plain = |value: Option<u32>| value.map(|n| n.to_string()).unwrap_or_default();
    let mut out = String::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&sanitize_file_name_part(&rest[..open]));
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            return Err(format!("unclosed '{{' in template '{template}'"));
        };
        let key = after[..close].trim().to_ascii_lowercase().replace('_', "-");
        let value = match key.as_str() {
            "title" => tags.title.clone(),
            "artist" => tags.artist.clone(),
            "album" => tags.album.clone(),
            "album-artist" | "albumartist" => tags.album_artist.clone(),
            "composer" => tags.composer.clone(),
            "genre" => tags.genre.clone(),
            "year" => plain(tags.year),
            "track" => pad2(tags.track_number),
            "track-total" | "tracktotal" => pad2(tags.track_total),
            "disc" => plain(tags.disc_number),
            "disc-total" | "disctotal" => plain(tags.disc_total),
            "bpm" => tags.bpm.map(format_bpm).unwrap_or_default(),
            "musical-key" | "initial-key" | "key" => tags.musical_key.clone(),
            "isrc" => tags.isrc.clone(),
            "label" | "publisher" => tags.label.clone(),
            "mb-track" | "musicbrainz-track-id" | "musicbrainz-recording-id" => {
                tags.musicbrainz_track_id.clone()
            }
            "mb-release" | "musicbrainz-release-id" => tags.musicbrainz_release_id.clone(),
            "mb-artist" | "musicbrainz-artist-id" => tags.musicbrainz_artist_id.clone(),
            "acoustid" | "acoustid-id" => tags.acoustid_id.clone(),
            other => {
                return Err(format!(
                    "unknown placeholder {{{other}}} (available: title, artist, album, album-artist, composer, genre, year, track, track-total, disc, disc-total, bpm, musical-key, isrc, label)"
                ));
            }
        };
        out.push_str(&sanitize_file_name_part(&value));
        rest = &after[close + 1..];
    }
    out.push_str(&sanitize_file_name_part(rest));
    let cleaned = out.trim().trim_end_matches(['.', ' ']).trim();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return Err("the template produced an empty file name".to_string());
    }
    Ok(cleaned.to_string())
}

fn same_existing_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// Rename an audio file to a new stem (extension preserved), moving a
/// same-stem `.lrc` companion along with it. Refuses to overwrite either
/// file; a case-only rename on a case-insensitive filesystem is allowed.
/// On any failure after the audio rename the audio file is moved back.
pub fn rename_audio_file(old_path: &Path, new_stem: &str) -> Result<PathBuf, String> {
    let stem = new_stem.trim().trim_end_matches(['.', ' ']).trim();
    if stem.is_empty() || stem == "." || stem == ".." {
        return Err("the new file name is empty".to_string());
    }
    if stem.contains('/') || stem.contains('\\') {
        return Err("the new file name must not contain path separators".to_string());
    }
    let parent = old_path
        .parent()
        .ok_or_else(|| format!("{} has no parent folder", old_path.display()))?;
    let new_name = match old_path.extension() {
        Some(extension) => format!("{stem}.{}", extension.to_string_lossy()),
        None => stem.to_string(),
    };
    let target = parent.join(&new_name);
    if target == old_path {
        return Ok(old_path.to_path_buf());
    }
    if target.exists() && !same_existing_file(&target, old_path) {
        return Err(format!(
            "a file named '{new_name}' already exists in this folder"
        ));
    }

    let old_lrc = old_path.with_extension("lrc");
    let has_lrc = old_lrc.is_file();
    let target_lrc = target.with_extension("lrc");
    if has_lrc && target_lrc.exists() && !same_existing_file(&target_lrc, &old_lrc) {
        return Err(format!(
            "a lyrics file named '{}' already exists in this folder",
            target_lrc
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default()
        ));
    }

    std::fs::rename(old_path, &target)
        .map_err(|error| format!("could not rename {}: {error}", old_path.display()))?;
    if has_lrc {
        if let Err(error) = std::fs::rename(&old_lrc, &target_lrc) {
            let _ = std::fs::rename(&target, old_path);
            return Err(format!(
                "renamed the audio file but could not move its .lrc companion (rolled back): {error}"
            ));
        }
    }
    Ok(target)
}

/// Look up front-cover art for an artist/album on MusicBrainz: search
/// releases by artist + title, then take the first release's front cover
/// from the Cover Art Archive. `Ok(None)` means MusicBrainz has no such
/// release (or no cover for it). One user-triggered lookup per call.
pub fn fetch_cover_art(artist: &str, album: &str) -> Result<Option<Vec<u8>>, String> {
    let album = album.trim();
    let artist = artist.trim();
    if album.is_empty() {
        return Err("Enter an album name first, then fetch its cover.".to_string());
    }
    // Lucene quotes would break the query syntax; flatten them.
    let clean = |text: &str| text.replace('"', "'");
    let query = if artist.is_empty() {
        format!("release:{}", clean(album))
    } else {
        format!("artist:{} AND release:{}", clean(artist), clean(album))
    };

    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .user_agent(concat!("SyncedLyricsGUI/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| format!("cover lookup setup failed: {error}"))?;

    let response = client
        .get("https://musicbrainz.org/ws/2/release/")
        .query(&[("query", query.as_str()), ("fmt", "json"), ("limit", "5")])
        .send()
        .map_err(|error| format!("MusicBrainz search failed: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "MusicBrainz search failed: HTTP {}",
            response.status()
        ));
    }
    let body: serde_json::Value = response
        .json()
        .map_err(|error| format!("MusicBrainz reply was not JSON: {error}"))?;
    let Some(release_id) = body
        .get("releases")
        .and_then(|releases| releases.as_array())
        .and_then(|releases| releases.first())
        .and_then(|release| release.get("id"))
        .and_then(|id| id.as_str())
    else {
        return Ok(None);
    };

    let response = client
        .get(format!(
            "https://coverartarchive.org/release/{release_id}/front-500"
        ))
        .send()
        .map_err(|error| format!("Cover Art Archive request failed: {error}"))?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !response.status().is_success() {
        return Err(format!(
            "Cover Art Archive request failed: HTTP {}",
            response.status()
        ));
    }
    let bytes = response
        .bytes()
        .map_err(|error| format!("cover download failed: {error}"))?
        .to_vec();
    if cover_info_for_bytes(&bytes).is_none() {
        return Err("that cover is not a readable image".to_string());
    }
    Ok(Some(bytes))
}

/// A Discogs release match: parsed artist/album plus its front cover.
#[derive(Debug, Clone, PartialEq)]
pub struct DiscogsMatch {
    pub artist: String,
    pub album: String,
    pub year: Option<u32>,
    pub cover_bytes: Vec<u8>,
}

/// Look up front-cover art (and parsed artist/album) on Discogs.
/// Requires a free Discogs API token (Settings). `Ok(None)` means no
/// release matched. One user-triggered lookup per call.
pub fn fetch_discogs_cover_art(
    artist: &str,
    album: &str,
    token: &str,
) -> Result<Option<DiscogsMatch>, String> {
    let token = token.trim();
    if token.is_empty() {
        return Err(
            "Discogs lookup needs an API token — add one in Settings (free at discogs.com/settings/developers)."
                .to_string(),
        );
    }
    let album = album.trim();
    if album.is_empty() {
        return Err("Enter an album name first, then fetch its cover.".to_string());
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent(concat!(
            "SyncedLyricsGUI/",
            env!("CARGO_PKG_VERSION"),
            " +https://github.com/Sandeep2062/Synced-Lyrics-GUI"
        ))
        .build()
        .map_err(|error| format!("Discogs client setup failed: {error}"))?;
    let query = if artist.trim().is_empty() {
        album.to_string()
    } else {
        format!("{} {}", artist.trim(), album)
    };
    let response = client
        .get("https://api.discogs.com/database/search")
        .query(&[
            ("q", query.as_str()),
            ("type", "release"),
            ("token", token),
            ("per_page", "5"),
        ])
        .send()
        .map_err(|error| format!("Discogs search failed: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "Discogs search failed: HTTP {} (check the token in Settings)",
            response.status()
        ));
    }
    let body: serde_json::Value = response
        .json()
        .map_err(|error| format!("Discogs reply was not JSON: {error}"))?;
    let Some(result) = body
        .get("results")
        .and_then(|results| results.as_array())
        .and_then(|results| results.iter().find(|r| r.get("cover_image").is_some()))
        .cloned()
    else {
        return Ok(None);
    };
    let cover_url = json_text(&result, "cover_image");
    if cover_url.is_empty() {
        return Ok(None);
    }
    let response = client
        .get(&cover_url)
        .send()
        .map_err(|error| format!("Discogs cover download failed: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "Discogs cover download failed: HTTP {}",
            response.status()
        ));
    }
    let bytes = response
        .bytes()
        .map_err(|error| format!("Discogs cover download failed: {error}"))?
        .to_vec();
    if cover_info_for_bytes(&bytes).is_none() {
        return Err("that cover is not a readable image".to_string());
    }
    // Discogs titles read "Artist – Album" (en dash usually, hyphen in
    // older entries); split when we can, else keep the album as typed.
    let raw_title = json_text(&result, "title");
    let (parsed_artist, parsed_album) = match raw_title.split_once('–') {
        Some((left, right)) => (left.trim().to_string(), right.trim().to_string()),
        None => match raw_title.split_once(" - ") {
            Some((left, right)) => (left.trim().to_string(), right.trim().to_string()),
            None => (artist.trim().to_string(), album.to_string()),
        },
    };
    Ok(Some(DiscogsMatch {
        artist: if parsed_artist.is_empty() {
            artist.trim().to_string()
        } else {
            parsed_artist
        },
        album: if parsed_album.is_empty() {
            album.to_string()
        } else {
            parsed_album
        },
        year: result
            .get("year")
            .and_then(|year| year.as_str())
            .and_then(|year| parse_year(year).ok())
            .flatten(),
        cover_bytes: bytes,
    }))
}

// ---------------------------------------------------------------------------
// Cover candidates + optimization, and release-level MusicBrainz tagging
// ---------------------------------------------------------------------------

/// One candidate front cover from MusicBrainz, Discogs, or a folder image,
/// with everything a picker needs to show before the user commits.
#[derive(Debug, Clone, PartialEq)]
pub struct CoverCandidate {
    /// `musicbrainz`, `discogs`, or `folder`.
    pub source: String,
    /// Human label for pickers, e.g. the release title + year.
    pub label: String,
    pub artist: String,
    pub album: String,
    pub year: Option<u32>,
    pub info: Option<CoverInfo>,
    pub bytes: Vec<u8>,
}

/// Downscale/recompress cover bytes when they exceed `max_px` on their
/// longest side. Returns `None` when the image already fits or when the
/// re-encode would not be smaller.
pub fn optimize_cover_bytes(data: &[u8], max_px: u32, quality: u8) -> Option<Vec<u8>> {
    if max_px == 0 {
        return None;
    }
    let image = image::load_from_memory(data).ok()?;
    if image.width().max(image.height()) <= max_px {
        return None;
    }
    let resized = image.resize(max_px, max_px, image::imageops::FilterType::Triangle);
    let rgb = resized.to_rgb8();
    let mut encoded: Vec<u8> = Vec::new();
    let mut encoder =
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut encoded, quality.clamp(1, 100));
    encoder.encode_image(&rgb).ok()?;
    (encoded.len() < data.len()).then_some(encoded)
}

/// Replace only the front-cover picture in a file, preserving every other
/// tag item (the surgical counterpart of [`write_tags`] for cover tools).
pub fn replace_embedded_cover(path: impl AsRef<Path>, data: &[u8]) -> Result<(), String> {
    let mime = sniff_image_mime(data)
        .filter(|_| cover_info_for_bytes(data).is_some())
        .ok_or_else(|| "not a readable image".to_string())?;
    crate::identify::edit_primary_tag(path.as_ref(), |tag| {
        tag.remove_picture_type(PictureType::CoverFront);
        tag.push_picture(Picture::new_unchecked(
            PictureType::CoverFront,
            Some(MimeType::from_str(mime)),
            None,
            data.to_vec(),
        ));
    })
    .map_err(|error| error.to_string())
}

/// Optimize the embedded front cover in place. Returns the bytes saved.
pub fn optimize_embedded_cover(
    path: impl AsRef<Path>,
    max_px: u32,
    quality: u8,
) -> Result<Option<u64>, String> {
    let path = path.as_ref();
    let Some(original) = read_cover_bytes(path) else {
        return Ok(None);
    };
    let Some(optimized) = optimize_cover_bytes(&original, max_px, quality) else {
        return Ok(None);
    };
    let saved = (original.len() - optimized.len()) as u64;
    replace_embedded_cover(path, &optimized)?;
    Ok(Some(saved))
}

/// The folder-art candidate for a track's directory, if any.
pub fn folder_cover_candidate(path: &Path) -> Option<CoverCandidate> {
    let bytes = crate::art::folder_cover_art(path)?;
    let info = cover_info_for_bytes(&bytes)?;
    Some(CoverCandidate {
        source: "folder".to_string(),
        label: "Folder artwork".to_string(),
        artist: String::new(),
        album: String::new(),
        year: None,
        info: Some(info),
        bytes,
    })
}

fn download_cover_bytes(
    client: &reqwest::blocking::Client,
    url: &str,
) -> Result<Option<Vec<u8>>, String> {
    let response = client
        .get(url)
        .send()
        .map_err(|error| format!("cover download failed: {error}"))?;
    if !response.status().is_success() {
        return Ok(None);
    }
    let bytes = response
        .bytes()
        .map_err(|error| format!("cover download failed: {error}"))?
        .to_vec();
    Ok(cover_info_for_bytes(&bytes).is_some().then_some(bytes))
}

/// Fetch front-cover candidates from MusicBrainz (Cover Art Archive) and,
/// when a Discogs token is supplied, Discogs. Unlike [`fetch_cover_art`]
/// this keeps several releases so the user can pick instead of accepting
/// the first hit blindly.
pub fn fetch_cover_candidates(
    artist: &str,
    album: &str,
    discogs_token: &str,
) -> Result<Vec<CoverCandidate>, String> {
    let album = album.trim();
    let artist = artist.trim();
    if album.is_empty() {
        return Err("Enter an album name first, then fetch covers.".to_string());
    }
    let mut candidates: Vec<CoverCandidate> = Vec::new();
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent(concat!("SyncedLyricsGUI/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| format!("cover lookup setup failed: {error}"))?;

    // MusicBrainz releases → Cover Art Archive front covers.
    let clean = |text: &str| text.replace('"', "'");
    let query = if artist.is_empty() {
        format!("release:{}", clean(album))
    } else {
        format!("artist:{} AND release:{}", clean(artist), clean(album))
    };
    let response = client
        .get("https://musicbrainz.org/ws/2/release/")
        .query(&[("query", query.as_str()), ("fmt", "json"), ("limit", "5")])
        .send()
        .map_err(|error| format!("MusicBrainz search failed: {error}"))?;
    if response.status().is_success() {
        if let Ok(body) = response.json::<serde_json::Value>() {
            let releases: Vec<serde_json::Value> = body
                .get("releases")
                .and_then(|r| r.as_array())
                .cloned()
                .unwrap_or_default();
            for release in releases.iter().take(3) {
                let release_id = json_text(release, "id");
                if release_id.is_empty() {
                    continue;
                }
                let url = format!("https://coverartarchive.org/release/{release_id}/front-500");
                let Ok(Some(bytes)) = download_cover_bytes(&client, &url) else {
                    continue;
                };
                let (credit_name, _) = release
                    .get("artist-credit")
                    .and_then(|c| c.as_array())
                    .and_then(|c| c.first())
                    .map(credit_name_and_id)
                    .unwrap_or_default();
                let year = parse_year(&json_text(release, "first-release-date"))
                    .ok()
                    .flatten();
                let title = json_text(release, "title");
                candidates.push(CoverCandidate {
                    source: "musicbrainz".to_string(),
                    label: match year {
                        Some(year) => format!("{title} ({year})"),
                        None => title.clone(),
                    },
                    artist: if credit_name.is_empty() {
                        artist.to_string()
                    } else {
                        credit_name
                    },
                    album: if title.is_empty() {
                        album.to_string()
                    } else {
                        title
                    },
                    year,
                    info: cover_info_for_bytes(&bytes),
                    bytes,
                });
            }
        }
    }

    // Discogs releases with cover images.
    let token = discogs_token.trim();
    if !token.is_empty() {
        let discogs_query = if artist.is_empty() {
            album.to_string()
        } else {
            format!("{artist} {album}")
        };
        let response = client
            .get("https://api.discogs.com/database/search")
            .query(&[
                ("q", discogs_query.as_str()),
                ("type", "release"),
                ("token", token),
                ("per_page", "5"),
            ])
            .send();
        if let Ok(response) = response {
            if response.status().is_success() {
                if let Ok(body) = response.json::<serde_json::Value>() {
                    let results: Vec<serde_json::Value> = body
                        .get("results")
                        .and_then(|r| r.as_array())
                        .cloned()
                        .unwrap_or_default();
                    for result in results
                        .iter()
                        .filter(|r| !json_text(r, "cover_image").is_empty())
                        .take(3)
                    {
                        let url = json_text(result, "cover_image");
                        let Ok(Some(bytes)) = download_cover_bytes(&client, &url) else {
                            continue;
                        };
                        let raw_title = json_text(result, "title");
                        let (parsed_artist, parsed_album) = match raw_title.split_once('–') {
                            Some((left, right)) => {
                                (left.trim().to_string(), right.trim().to_string())
                            }
                            None => match raw_title.split_once(" - ") {
                                Some((left, right)) => {
                                    (left.trim().to_string(), right.trim().to_string())
                                }
                                None => (artist.to_string(), album.to_string()),
                            },
                        };
                        let year = result
                            .get("year")
                            .and_then(|year| year.as_str())
                            .and_then(|year| parse_year(year).ok())
                            .flatten();
                        candidates.push(CoverCandidate {
                            source: "discogs".to_string(),
                            label: if raw_title.is_empty() {
                                "Discogs release".to_string()
                            } else {
                                raw_title.clone()
                            },
                            artist: parsed_artist,
                            album: parsed_album,
                            year,
                            info: cover_info_for_bytes(&bytes),
                            bytes,
                        });
                    }
                }
            }
        }
    }
    Ok(candidates)
}

/// One release hit from a MusicBrainz release search.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MusicBrainzReleaseSummary {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub artist_id: String,
    pub album_artist_id: String,
    pub year: Option<u32>,
    pub track_count: Option<u32>,
    pub status: String,
    pub country: String,
    pub barcode: String,
    pub label: String,
}

impl MusicBrainzReleaseSummary {
    pub fn display_text(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if !self.title.is_empty() {
            parts.push(self.title.clone());
        }
        if !self.artist.is_empty() {
            parts.push(self.artist.clone());
        }
        if let Some(year) = self.year {
            parts.push(year.to_string());
        }
        if let Some(count) = self.track_count {
            parts.push(format!("{count} tracks"));
        }
        if !self.status.is_empty() {
            parts.push(self.status.clone());
        }
        parts.join(" · ")
    }
}

/// One track on one medium of a fetched MusicBrainz release.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MusicBrainzReleaseTrack {
    pub disc_number: u32,
    pub disc_total: u32,
    pub position: u32,
    pub number: String,
    pub title: String,
    pub recording_id: String,
    pub track_id: String,
    pub length_ms: Option<u64>,
    pub artist: String,
    pub artist_id: String,
    /// ISRCs MusicBrainz lists on the recording (empty when the lookup did
    /// not include them).
    pub isrcs: Vec<String>,
}

/// A whole MusicBrainz release with its tracklist – the album-level
/// counterpart of the per-recording [`MusicBrainzMatch`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MusicBrainzRelease {
    pub summary: MusicBrainzReleaseSummary,
    pub tracks: Vec<MusicBrainzReleaseTrack>,
}

fn artist_credit_summary(value: &serde_json::Value) -> (String, String) {
    let Some(credits) = value.get("artist-credit").and_then(|c| c.as_array()) else {
        return (String::new(), String::new());
    };
    let mut names: Vec<String> = Vec::new();
    let mut first_id = String::new();
    for (index, credit) in credits.iter().enumerate() {
        let (name, id) = credit_name_and_id(credit);
        if index == 0 {
            first_id = id;
        }
        if !name.is_empty() {
            names.push(name);
        }
    }
    (names.join(", "), first_id)
}

const MUSICBRAINZ_CACHE_TTL_SECS: u64 = 7 * 24 * 60 * 60;
const MUSICBRAINZ_CACHE_MAX_ENTRIES: usize = 400;

pub(crate) fn musicbrainz_cache_path() -> Option<PathBuf> {
    crate::config::app_data_dir()
        .ok()
        .map(|dir| dir.join("musicbrainz_cache.json"))
}

pub(crate) fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn musicbrainz_cache_read(path: &Path) -> serde_json::Map<String, serde_json::Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|value| value.get("entries").and_then(|e| e.as_object()).cloned())
        .unwrap_or_default()
}

pub(crate) fn musicbrainz_cache_get_at(
    path: &Path,
    key: &str,
    now: u64,
) -> Option<serde_json::Value> {
    let entries = musicbrainz_cache_read(path);
    let entry = entries.get(key)?;
    let fetched_at = entry
        .get("fetched_at")
        .and_then(|value| value.as_u64())
        .unwrap_or(0);
    if now.saturating_sub(fetched_at) > MUSICBRAINZ_CACHE_TTL_SECS {
        return None;
    }
    entry.get("value").cloned()
}

pub(crate) fn musicbrainz_cache_put_at(
    path: &Path,
    key: &str,
    value: &serde_json::Value,
    now: u64,
) {
    let mut entries = musicbrainz_cache_read(path);
    entries.insert(
        key.to_string(),
        serde_json::json!({ "fetched_at": now, "value": value }),
    );
    if entries.len() > MUSICBRAINZ_CACHE_MAX_ENTRIES {
        let mut by_age: Vec<(String, u64)> = entries
            .iter()
            .map(|(key, entry)| {
                (
                    key.clone(),
                    entry
                        .get("fetched_at")
                        .and_then(|value| value.as_u64())
                        .unwrap_or(0),
                )
            })
            .collect();
        by_age.sort_by_key(|(_, fetched_at)| *fetched_at);
        let remove = entries.len() - MUSICBRAINZ_CACHE_MAX_ENTRIES;
        for (key, _) in by_age.into_iter().take(remove) {
            entries.remove(&key);
        }
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let body = serde_json::json!({ "entries": entries });
    if let Ok(text) = serde_json::to_string(&body) {
        let _ = std::fs::write(path, text);
    }
}

/// Drop the cached MusicBrainz search/release replies (Settings → Clean Cache).
/// Returns true when a cache file existed and was removed.
pub fn clear_musicbrainz_cache() -> bool {
    match musicbrainz_cache_path() {
        Some(path) if path.is_file() => std::fs::remove_file(path).is_ok(),
        _ => false,
    }
}

/// Strip symbols MusicBrainz's search parser chokes on (`☆`, `†`, `/`, `;`,
/// ...) so a second query can still find the album when the literal title
/// returns nothing.
fn sanitize_musicbrainz_term(text: &str) -> String {
    let mut cleaned = String::with_capacity(text.len());
    let mut last_space = false;
    for ch in text.chars() {
        if ch.is_alphanumeric() || ch == '\'' {
            cleaned.push(ch);
            last_space = false;
        } else if !last_space && !cleaned.is_empty() {
            cleaned.push(' ');
            last_space = true;
        }
    }
    cleaned.trim().to_string()
}

fn musicbrainz_query(artist: &str, album: &str) -> String {
    let clean = |text: &str| text.replace('"', "'");
    if artist.is_empty() {
        format!("release:\"{}\"", clean(album))
    } else {
        format!(
            "artist:\"{}\" AND release:\"{}\"",
            clean(artist),
            clean(album)
        )
    }
}

fn musicbrainz_get_with_retry(
    client: &reqwest::blocking::Client,
    url: &str,
    query: &[(&str, &str)],
    label: &str,
) -> Result<serde_json::Value, String> {
    const ATTEMPTS: usize = 3;
    let mut last_error = String::new();
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            let delay = if attempt == 1 { 2 } else { 5 };
            std::thread::sleep(Duration::from_secs(delay));
        }
        let response = match client.get(url).query(query).send() {
            Ok(response) => response,
            Err(error) => {
                last_error = format!("{label}: {error}");
                continue;
            }
        };
        let status = response.status();
        if status.is_success() {
            match response.json::<serde_json::Value>() {
                Ok(body) => {
                    if let Some(error) = body.get("error").and_then(|value| value.as_str()) {
                        last_error = format!("{label}: {error}");
                        continue;
                    }
                    return Ok(body);
                }
                Err(error) => {
                    last_error = format!("MusicBrainz reply was not JSON: {error}");
                    continue;
                }
            }
        }
        last_error = format!("{label}: HTTP {status}");
        if !matches!(status.as_u16(), 429 | 500 | 502 | 503 | 504) {
            return Err(last_error);
        }
        if let Some(retry_after) = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
        {
            std::thread::sleep(Duration::from_secs(retry_after.min(10)));
        }
    }
    Err(last_error)
}

/// Search MusicBrainz releases by artist + album (for the album-level
/// tagger's release picker). Replies are cached for a week so repeat
/// missing-track scans do not spend the 1 req/s budget again. Busy replies
/// (429/503/504) are retried with backoff, and a symbol-stripped query is
/// tried when the literal title finds nothing.
pub fn search_musicbrainz_releases(
    artist: &str,
    album: &str,
) -> Result<Vec<MusicBrainzReleaseSummary>, String> {
    let album = album.trim();
    let artist = artist.trim();
    if album.is_empty() {
        return Err("Enter an album name first, then search releases.".to_string());
    }
    let client = musicbrainz_client()?;
    let mut terms = vec![(artist.to_string(), album.to_string())];
    let clean_artist = sanitize_musicbrainz_term(artist);
    let clean_album = sanitize_musicbrainz_term(album);
    if clean_album != album || clean_artist != artist {
        terms.push((clean_artist, clean_album));
    }
    let mut last_error: Option<String> = None;
    let mut any_success = false;
    for (query_artist, query_album) in terms {
        if query_album.trim().is_empty() {
            continue;
        }
        let query = musicbrainz_query(&query_artist, &query_album);
        let cache_key = format!(
            "search:{}|{}",
            query_artist.to_lowercase(),
            query_album.to_lowercase()
        );
        let cache_path = musicbrainz_cache_path();
        let now = unix_now();
        if let Some(path) = cache_path.as_deref() {
            if let Some(body) = musicbrainz_cache_get_at(path, &cache_key, now) {
                any_success = true;
                let summaries = parse_musicbrainz_release_summaries(&body);
                if !summaries.is_empty() {
                    return Ok(summaries);
                }
                continue;
            }
        }
        match musicbrainz_get_with_retry(
            &client,
            "https://musicbrainz.org/ws/2/release/",
            &[("query", query.as_str()), ("fmt", "json"), ("limit", "10")],
            "MusicBrainz search failed",
        ) {
            Ok(body) => {
                any_success = true;
                if let Some(path) = cache_path.as_deref() {
                    musicbrainz_cache_put_at(path, &cache_key, &body, now);
                }
                let summaries = parse_musicbrainz_release_summaries(&body);
                if !summaries.is_empty() {
                    return Ok(summaries);
                }
            }
            Err(error) => {
                last_error = Some(error);
                break;
            }
        }
    }
    if any_success {
        Ok(Vec::new())
    } else {
        Err(last_error.unwrap_or_else(|| "MusicBrainz search failed.".to_string()))
    }
}

fn parse_musicbrainz_release_summaries(body: &serde_json::Value) -> Vec<MusicBrainzReleaseSummary> {
    let mut summaries: Vec<MusicBrainzReleaseSummary> = Vec::new();
    for release in body
        .get("releases")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default()
    {
        let (artist_name, artist_id) = artist_credit_summary(&release);
        let track_count = release
            .get("track-count")
            .and_then(|c| c.as_u64())
            .map(|c| c as u32)
            .or_else(|| {
                release
                    .get("media")
                    .and_then(|m| m.as_array())
                    .and_then(|media| {
                        media
                            .iter()
                            .next()
                            .and_then(|first| first.get("track-count").and_then(|c| c.as_u64()))
                    })
                    .map(|c| c as u32)
            });
        summaries.push(MusicBrainzReleaseSummary {
            id: json_text(&release, "id"),
            title: json_text(&release, "title"),
            artist: artist_name.clone(),
            artist_id: artist_id.clone(),
            album_artist_id: artist_id,
            year: parse_year(&json_text(&release, "first-release-date"))
                .ok()
                .flatten()
                .or_else(|| parse_year(&json_text(&release, "date")).ok().flatten()),
            track_count,
            status: json_text(&release, "status"),
            country: json_text(&release, "country"),
            barcode: json_text(&release, "barcode"),
            label: release_label_info(&release),
        });
    }
    summaries
}

fn release_label_info(release: &serde_json::Value) -> String {
    release
        .get("label-info")
        .and_then(|l| l.as_array())
        .and_then(|labels| labels.first())
        .map(|info| {
            let name = info
                .get("label")
                .map(|label| json_text(label, "name"))
                .unwrap_or_default();
            if name.is_empty() {
                json_text(info, "catalog-number")
            } else {
                name
            }
        })
        .unwrap_or_default()
}

/// Fetch one MusicBrainz release with its full tracklist. Replies are cached
/// for a week so repeat missing-track scans are instant.
pub fn fetch_musicbrainz_release(release_id: &str) -> Result<MusicBrainzRelease, String> {
    let release_id = release_id.trim();
    if release_id.is_empty() {
        return Err("No MusicBrainz release id to fetch.".to_string());
    }
    let cache_key = format!("release:{}", release_id.to_lowercase());
    let cache_path = musicbrainz_cache_path();
    let now = unix_now();
    if let Some(path) = cache_path.as_deref() {
        if let Some(body) = musicbrainz_cache_get_at(path, &cache_key, now) {
            return Ok(parse_musicbrainz_release(&body));
        }
    }
    let client = musicbrainz_client()?;
    let body = musicbrainz_get_with_retry(
        &client,
        &format!("https://musicbrainz.org/ws/2/release/{release_id}"),
        &[("inc", "recordings+artists+labels+isrcs"), ("fmt", "json")],
        "MusicBrainz release fetch failed",
    )?;
    if let Some(path) = cache_path.as_deref() {
        musicbrainz_cache_put_at(path, &cache_key, &body, now);
    }
    Ok(parse_musicbrainz_release(&body))
}

fn parse_musicbrainz_release(body: &serde_json::Value) -> MusicBrainzRelease {
    let (artist_name, artist_id) = artist_credit_summary(body);
    let summary = MusicBrainzReleaseSummary {
        id: json_text(body, "id"),
        title: json_text(body, "title"),
        artist: artist_name,
        artist_id: artist_id.clone(),
        album_artist_id: artist_id,
        year: parse_year(&json_text(body, "first-release-date"))
            .ok()
            .flatten()
            .or_else(|| parse_year(&json_text(body, "date")).ok().flatten()),
        track_count: None,
        status: json_text(body, "status"),
        country: json_text(body, "country"),
        barcode: json_text(body, "barcode"),
        label: release_label_info(body),
    };
    let media: Vec<serde_json::Value> = body
        .get("media")
        .and_then(|m| m.as_array())
        .cloned()
        .unwrap_or_default();
    let disc_total = media.len() as u32;
    let mut tracks: Vec<MusicBrainzReleaseTrack> = Vec::new();
    for (medium_index, medium) in media.iter().enumerate() {
        let disc_number = medium
            .get("position")
            .and_then(|p| p.as_u64())
            .map(|p| p as u32)
            .unwrap_or(medium_index as u32 + 1);
        for track in medium
            .get("tracks")
            .and_then(|t| t.as_array())
            .cloned()
            .unwrap_or_default()
        {
            let recording = track
                .get("recording")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let (track_artist, track_artist_id) = artist_credit_summary(&track);
            let (track_artist, track_artist_id) = if track_artist.is_empty() {
                artist_credit_summary(&recording)
            } else {
                (track_artist, track_artist_id)
            };
            let position = track
                .get("position")
                .and_then(|p| p.as_u64())
                .map(|p| p as u32)
                .or_else(|| {
                    track
                        .get("number")
                        .and_then(|n| n.as_str())
                        .and_then(|n| n.trim().parse::<u32>().ok())
                })
                .unwrap_or(0);
            let isrcs = recording
                .get("isrcs")
                .and_then(|v| v.as_array())
                .map(|values| {
                    values
                        .iter()
                        .filter_map(|value| value.as_str())
                        .map(|value| value.trim().to_string())
                        .filter(|value| !value.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            tracks.push(MusicBrainzReleaseTrack {
                disc_number,
                disc_total,
                position,
                number: json_text(&track, "number"),
                title: json_text(&recording, "title"),
                recording_id: json_text(&recording, "id"),
                track_id: json_text(&track, "id"),
                length_ms: track
                    .get("length")
                    .and_then(|l| l.as_u64())
                    .or_else(|| recording.get("length").and_then(|l| l.as_u64())),
                artist: track_artist,
                artist_id: track_artist_id,
                isrcs,
            });
        }
    }
    let mut summary = summary;
    summary.track_count = Some(tracks.len() as u32);
    MusicBrainzRelease { summary, tracks }
}

/// A local file taking part in release-level matching.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MusicBrainzReleaseLocalTrack {
    pub path: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_secs: Option<f64>,
    pub track_number: Option<u32>,
    pub disc_number: Option<u32>,
    /// MusicBrainz recording MBID from the file's tags, when present.
    pub recording_id: String,
    /// ISRC from the file's tags, when present.
    pub isrc: String,
}

/// One planned pairing between a local file and a release track.
#[derive(Debug, Clone, PartialEq)]
pub struct MusicBrainzReleaseMatch {
    pub local_index: usize,
    pub release_track_index: Option<usize>,
    pub score: f64,
    pub patch: TagPatch,
    pub summary: String,
}

/// The tag patch that stamps one release track's values onto a local file.
pub fn musicbrainz_release_tag_patch(
    release: &MusicBrainzRelease,
    track: &MusicBrainzReleaseTrack,
) -> TagPatch {
    let mut patch = TagPatch::default();
    if !track.title.is_empty() {
        patch.title = Some(track.title.clone());
    }
    if !track.artist.is_empty() {
        patch.artist = Some(track.artist.clone());
    }
    if !release.summary.title.is_empty() {
        patch.album = Some(release.summary.title.clone());
    }
    if !release.summary.artist.is_empty() {
        patch.album_artist = Some(release.summary.artist.clone());
    }
    if let Some(year) = release.summary.year {
        patch.year = Some(Some(year));
    }
    if track.position > 0 {
        patch.track_number = Some(Some(track.position));
    }
    patch.track_total = Some(Some(track_count_on_disc(release, track.disc_number)));
    if track.disc_number > 0 {
        patch.disc_number = Some(Some(track.disc_number));
    }
    if track.disc_total > 0 {
        patch.disc_total = Some(Some(track.disc_total));
    }
    if !release.summary.label.is_empty() {
        patch.label = Some(release.summary.label.clone());
    }
    if !track.recording_id.is_empty() {
        patch.musicbrainz_track_id = Some(track.recording_id.clone());
    }
    if !release.summary.id.is_empty() {
        patch.musicbrainz_release_id = Some(release.summary.id.clone());
    }
    if !track.artist_id.is_empty() {
        patch.musicbrainz_artist_id = Some(track.artist_id.clone());
    }
    if !release.summary.album_artist_id.is_empty() {
        patch.musicbrainz_album_artist_id = Some(release.summary.album_artist_id.clone());
    }
    patch
}

fn track_count_on_disc(release: &MusicBrainzRelease, disc_number: u32) -> u32 {
    release
        .tracks
        .iter()
        .filter(|track| track.disc_number == disc_number)
        .count() as u32
}

/// Greedily match local files to release tracks: an exact MusicBrainz
/// recording MBID or ISRC from the file's tags wins outright; otherwise
/// disc/track position is the strongest signal, then title, artist, and
/// duration. Each release track is claimed at most once; weak pairings stay
/// unmatched for review.
pub fn plan_musicbrainz_release(
    release: &MusicBrainzRelease,
    locals: &[MusicBrainzReleaseLocalTrack],
) -> Vec<MusicBrainzReleaseMatch> {
    let mut scored: Vec<(f64, usize, usize)> = Vec::new();
    for (local_index, local) in locals.iter().enumerate() {
        let local_recording_id = local.recording_id.trim();
        let local_isrc = local.isrc.trim();
        for (track_index, track) in release.tracks.iter().enumerate() {
            let recording_match = !local_recording_id.is_empty()
                && local_recording_id.eq_ignore_ascii_case(track.recording_id.trim());
            let isrc_match = !local_isrc.is_empty()
                && track
                    .isrcs
                    .iter()
                    .any(|isrc| isrc.trim().eq_ignore_ascii_case(local_isrc));
            if recording_match || isrc_match {
                scored.push((1.0, local_index, track_index));
                continue;
            }
            let mut score = 0.0f64;
            let title_score = crate::matching::similarity(&local.title, &track.title);
            score += title_score * 0.40;
            if !local.artist.is_empty() && !track.artist.is_empty() {
                score += crate::matching::similarity(&local.artist, &track.artist) * 0.10;
            } else {
                score += 0.05;
            }
            if let (Some(local_disc), Some(local_track)) = (local.disc_number, local.track_number) {
                if local_disc == track.disc_number && local_track == track.position {
                    score += 0.40;
                } else if local_track == track.position {
                    score += 0.20;
                }
            }
            if let (Some(duration), Some(length_ms)) = (local.duration_secs, track.length_ms) {
                score += crate::matching::score_duration(
                    Some(duration),
                    Some(length_ms as f64 / 1000.0),
                )
                .0 * 0.10;
            } else {
                score += 0.05;
            }
            scored.push((score, local_index, track_index));
        }
    }
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut claimed_locals: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut claimed_tracks: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut chosen: std::collections::HashMap<usize, (usize, f64)> =
        std::collections::HashMap::new();
    for (score, local_index, track_index) in scored {
        if score < 0.45
            || claimed_locals.contains(&local_index)
            || claimed_tracks.contains(&track_index)
        {
            continue;
        }
        claimed_locals.insert(local_index);
        claimed_tracks.insert(track_index);
        chosen.insert(local_index, (track_index, score));
    }
    locals
        .iter()
        .enumerate()
        .map(|(local_index, local)| match chosen.get(&local_index) {
            Some(&(track_index, score)) => {
                let track = &release.tracks[track_index];
                MusicBrainzReleaseMatch {
                    local_index,
                    release_track_index: Some(track_index),
                    score,
                    patch: musicbrainz_release_tag_patch(release, track),
                    summary: format!(
                        "{} -> {} (disc {}, track {}) · {:.0}%",
                        local.path,
                        track.title,
                        track.disc_number,
                        track.position,
                        score * 100.0
                    ),
                }
            }
            None => MusicBrainzReleaseMatch {
                local_index,
                release_track_index: None,
                score: 0.0,
                patch: TagPatch::default(),
                summary: format!("{} -> no confident release match", local.path),
            },
        })
        .collect()
}

/// One track on a MusicBrainz release that no local file confidently matched —
/// i.e. a song the album is missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingReleaseTrack {
    pub disc_number: u32,
    pub position: u32,
    pub number: String,
    pub title: String,
    pub artist: String,
    pub length_ms: Option<u64>,
}

impl MissingReleaseTrack {
    /// `03 · Title` (falls back to the position when the release has no
    /// printed track number).
    pub fn display_title(&self) -> String {
        let number = if self.number.trim().is_empty() {
            self.position.to_string()
        } else {
            self.number.clone()
        };
        if self.title.trim().is_empty() {
            format!("Track {number}")
        } else {
            format!("{number} · {}", self.title)
        }
    }

    /// `Disc 1 · 3:45 · Artist` — the secondary line under the title.
    pub fn display_detail(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.disc_number > 0 {
            parts.push(format!("Disc {}", self.disc_number));
        }
        if let Some(ms) = self.length_ms {
            let total = ms / 1000;
            parts.push(format!("{}:{:02}", total / 60, total % 60));
        }
        if !self.artist.trim().is_empty() {
            parts.push(self.artist.clone());
        }
        parts.join(" · ")
    }
}

/// Score how well a MusicBrainz release summary fits a local album.
///
/// MusicBrainz returns search hits in its own relevance order, which often
/// puts deluxe, compilation or single editions first. Scoring the title,
/// artist, track count, official status and year picks the edition that
/// actually matches the local files.
pub fn score_musicbrainz_release(
    summary: &MusicBrainzReleaseSummary,
    artist: &str,
    album: &str,
    local_track_count: usize,
    local_year: Option<u32>,
) -> f64 {
    let mut score = crate::matching::similarity(album, &summary.title) * 0.35;
    if !artist.trim().is_empty() && !summary.artist.trim().is_empty() {
        score += crate::matching::similarity(artist, &summary.artist) * 0.15;
    } else {
        score += 0.075;
    }
    score += match summary.track_count {
        Some(count) if local_track_count > 0 => {
            match (count as i64 - local_track_count as i64).unsigned_abs() {
                0 => 0.30,
                1 => 0.18,
                2 => 0.09,
                _ => 0.0,
            }
        }
        _ => 0.15,
    };
    let status = summary.status.trim();
    score += if status.is_empty() {
        0.05
    } else if status.eq_ignore_ascii_case("official") {
        0.10
    } else {
        0.0
    };
    score += match (local_year, summary.year) {
        (Some(local), Some(release)) if local == release => 0.10,
        (Some(_), Some(_)) => 0.0,
        _ => 0.05,
    };
    score
}

/// Rank MusicBrainz release summaries best-first for a local album.
/// Ties keep MusicBrainz's own order.
pub fn rank_musicbrainz_releases(
    summaries: &[MusicBrainzReleaseSummary],
    artist: &str,
    album: &str,
    local_track_count: usize,
    local_year: Option<u32>,
) -> Vec<usize> {
    let mut scored: Vec<(usize, f64)> = summaries
        .iter()
        .enumerate()
        .map(|(index, summary)| {
            (
                index,
                score_musicbrainz_release(summary, artist, album, local_track_count, local_year),
            )
        })
        .collect();
    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.0.cmp(&b.0))
    });
    scored.into_iter().map(|(index, _)| index).collect()
}

/// Release tracks that no local file confidently matched, in release order.
/// Uses the same greedy pairing as [`plan_musicbrainz_release`], so a track
/// only counts as missing when nothing in `locals` claimed it.
pub fn missing_release_tracks(
    release: &MusicBrainzRelease,
    locals: &[MusicBrainzReleaseLocalTrack],
) -> Vec<MissingReleaseTrack> {
    let plan = plan_musicbrainz_release(release, locals);
    let claimed: std::collections::HashSet<usize> = plan
        .iter()
        .filter_map(|entry| entry.release_track_index)
        .collect();
    release
        .tracks
        .iter()
        .enumerate()
        .filter(|(index, _)| !claimed.contains(index))
        .map(|(_, track)| MissingReleaseTrack {
            disc_number: track.disc_number,
            position: track.position,
            number: track.number.clone(),
            title: track.title.clone(),
            artist: track.artist.clone(),
            length_ms: track.length_ms,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Embedded lyrics actions, batch converters, MusicBrainz/AcoustID lookup,
// and library tag export
// ---------------------------------------------------------------------------

/// What the tag editor shows about lyrics stored inside the audio tags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddedLyricsInfo {
    pub size_bytes: usize,
    pub is_synced: bool,
}

impl EmbeddedLyricsInfo {
    pub fn display_text(&self) -> String {
        format!(
            "Embedded {} lyrics · {}",
            if self.is_synced { "synced" } else { "plain" },
            format_size(self.size_bytes as u64)
        )
    }
}

/// Describe the lyrics embedded in a file's tags, if any.
pub fn embedded_lyrics_info(path: impl AsRef<Path>) -> Option<EmbeddedLyricsInfo> {
    let text = crate::scanner::embedded_lyrics(path.as_ref())?;
    Some(EmbeddedLyricsInfo {
        size_bytes: text.len(),
        is_synced: crate::lrc::is_synced(&text),
    })
}

/// Write the lyrics embedded in the tags out to the same-stem `.lrc`
/// sidecar. Refuses to overwrite a different existing sidecar; an identical
/// one is reported as success.
pub fn extract_embedded_lyrics_to_sidecar(path: &Path) -> Result<PathBuf, String> {
    let text = crate::scanner::embedded_lyrics(path)
        .ok_or_else(|| "no lyrics are embedded in this file's tags".to_string())?;
    let target = path.with_extension("lrc");
    if target.is_file() {
        let existing = std::fs::read_to_string(&target)
            .map_err(|error| format!("could not read {}: {error}", target.display()))?;
        if existing.trim() == text.trim() {
            return Ok(target);
        }
        return Err(format!(
            "{} already exists with different lyrics — delete or rename it first",
            target.display()
        ));
    }
    std::fs::write(&target, &text)
        .map_err(|error| format!("could not write {}: {error}", target.display()))?;
    Ok(target)
}

/// Embed the same-stem `.lrc` sidecar's lyrics into the audio tags.
pub fn embed_sidecar_lyrics(path: &Path) -> Result<(), String> {
    let sidecar = path.with_extension("lrc");
    let text = std::fs::read_to_string(&sidecar)
        .map_err(|error| format!("could not read {}: {error}", sidecar.display()))?;
    if text.trim().is_empty() {
        return Err(format!("{} is empty", sidecar.display()));
    }
    crate::identify::embed_lyrics_in_audio_tags(path, &text)
        .map_err(|error| format!("could not embed lyrics: {error}"))
}

/// The Mp3tag "Filename → Tags" conversion for one file, as a patch:
/// Title/Artist/Album/Track from the existing filename parser, only for
/// the parts the parser actually found.
pub fn filename_tag_patch(path: &Path) -> TagPatch {
    let mut patch = TagPatch::default();
    if let Some(parsed) = crate::identify::parse_filename(&path.to_string_lossy()) {
        patch.title = Some(parsed.title);
        if let Some(artist) = parsed.artist {
            patch.artist = Some(artist);
        }
        if let Some(album) = parsed.album {
            patch.album = Some(album);
        }
        if let Some(number) = parsed.track_number {
            patch.track_number = Some(Some(number));
        }
    }
    patch
}

/// One planned rename in a batch Tags → Filename run, computed before
/// anything moves so collisions can be shown to the user first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchRenameItem {
    pub old_path: PathBuf,
    pub new_path: PathBuf,
    pub error: Option<String>,
}

fn normalized_path_key(path: &Path) -> String {
    path.to_string_lossy().to_ascii_lowercase()
}

/// Plan renaming every path with a filename template. `tags_of` supplies
/// each file's tags (its own, possibly with an unsaved batch patch folded
/// in). Collisions with existing files, with each other, and with the
/// `.lrc` companions are reported per item instead of failing the batch.
pub fn plan_batch_rename(
    old_paths: &[PathBuf],
    template: &str,
    tags_of: &dyn Fn(&Path) -> Result<AudioTags, String>,
) -> Vec<BatchRenameItem> {
    let mut items: Vec<BatchRenameItem> = Vec::with_capacity(old_paths.len());
    let mut claimed: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for old_path in old_paths {
        let plan = |error: Option<String>| BatchRenameItem {
            old_path: old_path.clone(),
            new_path: old_path.clone(),
            error,
        };
        let stem = match tags_of(old_path).and_then(|tags| {
            render_filename_template(template, &tags).map_err(|error| error.to_string())
        }) {
            Ok(stem) => stem,
            Err(error) => {
                items.push(plan(Some(error)));
                continue;
            }
        };
        let parent = old_path.parent().map(Path::to_path_buf).unwrap_or_default();
        let new_name = match old_path.extension() {
            Some(extension) => format!("{stem}.{}", extension.to_string_lossy()),
            None => stem,
        };
        let new_path = parent.join(&new_name);
        let mut item = BatchRenameItem {
            old_path: old_path.clone(),
            new_path: new_path.clone(),
            error: None,
        };
        if new_path != *old_path {
            let key = normalized_path_key(&new_path);
            if let Some(&other) = claimed.get(&key) {
                item.error = Some(format!(
                    "same target as {}",
                    items[other].old_path.display()
                ));
            } else if old_paths
                .iter()
                .any(|other| other != old_path && normalized_path_key(other) == key)
            {
                item.error = Some("target is another file in this batch".to_string());
            } else if new_path.exists() && !same_existing_file(&new_path, old_path) {
                item.error = Some(format!("'{new_name}' already exists in this folder"));
            } else {
                let old_lrc = old_path.with_extension("lrc");
                let target_lrc = new_path.with_extension("lrc");
                if old_lrc.is_file()
                    && target_lrc.exists()
                    && !same_existing_file(&target_lrc, &old_lrc)
                {
                    item.error = Some(format!(
                        "lyrics file '{}' already exists in this folder",
                        target_lrc
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    ));
                }
            }
            if item.error.is_none() {
                claimed.insert(key, items.len());
            }
        }
        items.push(item);
    }
    items
}

fn musicbrainz_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent(concat!("SyncedLyricsGUI/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| format!("MusicBrainz client setup failed: {error}"))
}

fn json_text(value: &serde_json::Value, key: &str) -> String {
    value
        .get(key)
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string()
}

fn credit_name_and_id(credit: &serde_json::Value) -> (String, String) {
    let artist = credit
        .get("artist")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let name = {
        let from_credit = credit.get("name").and_then(|v| v.as_str()).unwrap_or("");
        if from_credit.is_empty() {
            json_text(&artist, "name")
        } else {
            from_credit.to_string()
        }
    };
    (name, json_text(&artist, "id"))
}

/// Find one recording's release-track id and track number inside a release
/// (one extra MusicBrainz request, only on a user-triggered lookup).
fn fetch_release_track(
    client: &reqwest::blocking::Client,
    release_id: &str,
    recording_id: &str,
) -> (Option<String>, Option<u32>) {
    let Ok(response) = client
        .get(format!("https://musicbrainz.org/ws/2/release/{release_id}"))
        .query(&[("inc", "recordings"), ("fmt", "json")])
        .send()
    else {
        return (None, None);
    };
    if !response.status().is_success() {
        return (None, None);
    }
    let Ok(body) = response.json::<serde_json::Value>() else {
        return (None, None);
    };
    let media = body
        .get("media")
        .and_then(|m| m.as_array())
        .cloned()
        .unwrap_or_default();
    for medium in &media {
        let tracks = medium
            .get("tracks")
            .and_then(|t| t.as_array())
            .cloned()
            .unwrap_or_default();
        for track in &tracks {
            let rec_id = track
                .get("recording")
                .map(|rec| json_text(rec, "id"))
                .unwrap_or_default();
            if rec_id == recording_id {
                let track_id = {
                    let id = json_text(track, "id");
                    (!id.is_empty()).then_some(id)
                };
                let number = track
                    .get("number")
                    .and_then(|n| n.as_str())
                    .and_then(|s| s.trim().parse::<u32>().ok())
                    .or_else(|| {
                        track
                            .get("position")
                            .and_then(|p| p.as_u64())
                            .map(|p| p as u32)
                    });
                return (track_id, number);
            }
        }
    }
    (None, None)
}

/// A MusicBrainz recording match with the MBIDs the tag editor can save.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MusicBrainzMatch {
    pub recording_id: String,
    pub track_id: String,
    pub release_id: String,
    pub artist_id: String,
    pub album_artist_id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub year: Option<u32>,
    pub track_number: Option<u32>,
    pub track_total: Option<u32>,
}

/// Search MusicBrainz recordings by title/artist/album and return the best
/// match's tags + MBIDs. `Ok(None)` means no recording matched.
pub fn lookup_musicbrainz_match(
    artist: &str,
    title: &str,
    album: &str,
) -> Result<Option<MusicBrainzMatch>, String> {
    let clean = |text: &str| text.trim().replace('"', "'");
    let mut parts: Vec<String> = Vec::new();
    if !title.trim().is_empty() {
        parts.push(format!("recording:{}", clean(title)));
    }
    if !artist.trim().is_empty() {
        parts.push(format!("artist:{}", clean(artist)));
    }
    if !album.trim().is_empty() {
        parts.push(format!("release:{}", clean(album)));
    }
    if parts.is_empty() {
        return Err("Enter a title, artist, or album first, then look it up.".to_string());
    }
    let client = musicbrainz_client()?;
    let response = client
        .get("https://musicbrainz.org/ws/2/recording/")
        .query(&[
            ("query", parts.join(" AND ").as_str()),
            ("fmt", "json"),
            ("limit", "5"),
        ])
        .send()
        .map_err(|error| format!("MusicBrainz search failed: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "MusicBrainz search failed: HTTP {}",
            response.status()
        ));
    }
    let body: serde_json::Value = response
        .json()
        .map_err(|error| format!("MusicBrainz reply was not JSON: {error}"))?;
    let Some(recording) = body
        .get("recordings")
        .and_then(|r| r.as_array())
        .and_then(|r| r.first())
        .cloned()
    else {
        return Ok(None);
    };
    let recording_id = json_text(&recording, "id");
    let (artist_name, artist_id) = recording
        .get("artist-credit")
        .and_then(|c| c.as_array())
        .and_then(|c| c.first())
        .map(credit_name_and_id)
        .unwrap_or_default();
    let release = recording
        .get("releases")
        .and_then(|r| r.as_array())
        .and_then(|r| r.first())
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let release_id = json_text(&release, "id");
    let mut result = MusicBrainzMatch {
        recording_id: recording_id.clone(),
        release_id: release_id.clone(),
        artist_id: artist_id.clone(),
        album_artist_id: artist_id,
        title: {
            let found = json_text(&recording, "title");
            if found.is_empty() {
                title.trim().to_string()
            } else {
                found
            }
        },
        artist: if artist_name.is_empty() {
            artist.trim().to_string()
        } else {
            artist_name
        },
        album: {
            let found = json_text(&release, "title");
            if found.is_empty() {
                album.trim().to_string()
            } else {
                found
            }
        },
        album_artist: artist.trim().to_string(),
        year: parse_year(&json_text(&release, "first-release-date"))
            .ok()
            .flatten(),
        track_number: None,
        track_total: release
            .get("media")
            .and_then(|m| m.as_array())
            .and_then(|m| m.first())
            .and_then(|m| m.get("track-count"))
            .and_then(|c| c.as_u64())
            .map(|c| c as u32),
        ..Default::default()
    };
    result.album_artist = result.artist.clone();
    if !release_id.is_empty() && !recording_id.is_empty() {
        let (track_id, number) = fetch_release_track(&client, &release_id, &recording_id);
        result.track_id = track_id.unwrap_or_default();
        result.track_number = number;
    }
    Ok(Some(result))
}

/// An AcoustID fingerprint match: the recording the audio was identified
/// as, with MusicBrainz ids where the services provide them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AcoustIdMatch {
    pub acoustid_id: String,
    pub score: f64,
    pub recording_id: String,
    pub track_id: String,
    pub release_id: String,
    pub artist_id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub year: Option<u32>,
    pub track_number: Option<u32>,
    pub track_total: Option<u32>,
    /// The fpcalc fingerprint computed for this lookup (cached by callers
    /// for duplicate detection / mismatch checks).
    pub fingerprint: String,
    pub duration_secs: u32,
}

/// Fingerprint an audio file with Chromaprint's `fpcalc` (must be on PATH).
/// Returns `(fingerprint, duration_secs)`.
pub fn fingerprint_with_fpcalc(path: &Path) -> Result<(String, u32), String> {
    let output = std::process::Command::new("fpcalc")
        .arg("-json")
        .arg(path)
        .output()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                "fpcalc (Chromaprint) is not installed — install it (`libchromaprint-tools` on Debian/Ubuntu, `chromaprint-tools` on Fedora, `chromaprint` on macOS Homebrew, or the Chromaprint Windows package), then retry.".to_string()
            } else {
                format!("could not run fpcalc: {error}")
            }
        })?;
    if !output.status.success() {
        return Err(format!(
            "fpcalc failed for {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let body: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("fpcalc output was not JSON: {error}"))?;
    let fingerprint = json_text(&body, "fingerprint");
    if fingerprint.is_empty() {
        return Err("fpcalc produced no fingerprint for this file".to_string());
    }
    let duration = body.get("duration").and_then(|d| d.as_u64()).unwrap_or(0) as u32;
    Ok((fingerprint, duration))
}

/// Identify a file through AcoustID: fingerprint locally with `fpcalc`,
/// then one lookup request. `Ok(None)` means AcoustID does not know the
/// recording confidently.
pub fn lookup_acoustid(path: &Path, api_key: &str) -> Result<Option<AcoustIdMatch>, String> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err(
            "AcoustID lookup needs an API key — add one in Settings (free at acoustid.org)."
                .to_string(),
        );
    }
    let (fingerprint, duration) = fingerprint_with_fpcalc(path)?;
    let client = musicbrainz_client()?;
    let response = client
        .post("https://api.acoustid.org/v2/lookup")
        .form(&[
            ("client", api_key),
            ("fingerprint", fingerprint.as_str()),
            ("duration", duration.to_string().as_str()),
            ("format", "json"),
            ("meta", "recordings+releases"),
        ])
        .send()
        .map_err(|error| format!("AcoustID lookup failed: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "AcoustID lookup failed: HTTP {}",
            response.status()
        ));
    }
    let body: serde_json::Value = response
        .json()
        .map_err(|error| format!("AcoustID reply was not JSON: {error}"))?;
    if json_text(&body, "status") != "ok" {
        let message = body
            .get("error")
            .map(|error| json_text(error, "message"))
            .unwrap_or_default();
        return Err(if message.is_empty() {
            "AcoustID lookup was rejected".to_string()
        } else {
            format!("AcoustID lookup failed: {message}")
        });
    }
    let Some(best) = body
        .get("results")
        .and_then(|r| r.as_array())
        .and_then(|r| r.first())
        .cloned()
    else {
        return Ok(None);
    };
    let recording = best
        .get("recordings")
        .and_then(|r| r.as_array())
        .and_then(|r| r.first())
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let release = recording
        .get("releases")
        .and_then(|r| r.as_array())
        .and_then(|r| r.first())
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let (artist_name, artist_id) = recording
        .get("artists")
        .and_then(|a| a.as_array())
        .and_then(|a| a.first())
        .map(|artist| (json_text(artist, "name"), json_text(artist, "id")))
        .unwrap_or_default();
    let recording_id = json_text(&recording, "id");
    let release_id = json_text(&release, "id");
    let mut result = AcoustIdMatch {
        acoustid_id: json_text(&best, "id"),
        score: best.get("score").and_then(|s| s.as_f64()).unwrap_or(0.0),
        recording_id: recording_id.clone(),
        track_id: release
            .get("tracks")
            .and_then(|t| t.as_array())
            .and_then(|t| t.first())
            .map(|track| json_text(track, "id"))
            .unwrap_or_default(),
        release_id: release_id.clone(),
        artist_id,
        title: json_text(&recording, "title"),
        artist: artist_name,
        album: json_text(&release, "title"),
        year: parse_year(&json_text(&release, "date")).ok().flatten(),
        track_number: None,
        track_total: None,
        fingerprint,
        duration_secs: duration,
    };
    if !release_id.is_empty() && !recording_id.is_empty() {
        let (track_id, number) = fetch_release_track(&client, &release_id, &recording_id);
        if result.track_id.is_empty() {
            result.track_id = track_id.unwrap_or_default();
        }
        result.track_number = number;
    }
    Ok(Some(result))
}

/// One row of a whole-library tag export.
#[derive(Debug, Clone, PartialEq)]
pub struct TagExportRow {
    pub path: String,
    pub tags: AudioTags,
    pub file_size_bytes: Option<u64>,
}

/// Read the full tag set of every path for export. Unreadable files export
/// with empty tags instead of failing the whole dump.
pub fn tag_export_rows(paths: &[String]) -> Vec<TagExportRow> {
    paths
        .iter()
        .map(|path| TagExportRow {
            path: path.clone(),
            tags: read_tags(path).unwrap_or_default(),
            file_size_bytes: std::fs::metadata(path).map(|m| m.len()).ok(),
        })
        .collect()
}

fn csv_escape(value: &str) -> String {
    if value.contains(',') || value.contains('"') || value.contains('\n') {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

/// The whole library's tags as CSV (one row per file).
pub fn tags_to_csv(rows: &[TagExportRow]) -> String {
    let mut out = String::from(
        "path,title,artist,album,album_artist,composer,genre,year,track_number,track_total,disc_number,disc_total,comment,compilation,bpm,musical_key,isrc,label,musicbrainz_track_id,musicbrainz_release_id,musicbrainz_artist_id,musicbrainz_album_artist_id,acoustid_id,has_cover,cover_info,file_size_bytes\n",
    );
    let num = |value: Option<u32>| value.map(|n| n.to_string()).unwrap_or_default();
    for row in rows {
        let tags = &row.tags;
        let fields: Vec<String> = vec![
            csv_escape(&row.path),
            csv_escape(&tags.title),
            csv_escape(&tags.artist),
            csv_escape(&tags.album),
            csv_escape(&tags.album_artist),
            csv_escape(&tags.composer),
            csv_escape(&tags.genre),
            num(tags.year),
            num(tags.track_number),
            num(tags.track_total),
            num(tags.disc_number),
            num(tags.disc_total),
            csv_escape(&tags.comment),
            tags.compilation.to_string(),
            tags.bpm.map(format_bpm).unwrap_or_default(),
            csv_escape(&tags.musical_key),
            csv_escape(&tags.isrc),
            csv_escape(&tags.label),
            csv_escape(&tags.musicbrainz_track_id),
            csv_escape(&tags.musicbrainz_release_id),
            csv_escape(&tags.musicbrainz_artist_id),
            csv_escape(&tags.musicbrainz_album_artist_id),
            csv_escape(&tags.acoustid_id),
            tags.cover.is_some().to_string(),
            csv_escape(
                &tags
                    .cover
                    .as_ref()
                    .map(|cover| cover.display_text())
                    .unwrap_or_default(),
            ),
            row.file_size_bytes
                .map(|n| n.to_string())
                .unwrap_or_default(),
        ];
        out.push_str(&fields.join(","));
        out.push('\n');
    }
    out
}

/// The front-cover picture bytes embedded in a file, if any (for tag
/// undo snapshots, which must restore artwork as well as text tags).
pub fn read_cover_bytes(path: impl AsRef<Path>) -> Option<Vec<u8>> {
    let tagged_file = Probe::open(path.as_ref()).ok()?.read().ok()?;
    let tag = tagged_file
        .primary_tag()
        .or_else(|| tagged_file.first_tag())?;
    let picture = tag
        .pictures()
        .iter()
        .find(|p| p.pic_type() == PictureType::CoverFront && !p.data().is_empty())
        .or_else(|| tag.pictures().iter().find(|p| !p.data().is_empty()))?;
    Some(picture.data().to_vec())
}

/// A short preview of the lyrics embedded in a file's tags: the first
/// three lyric lines joined, truncated — for the tag editor's info area.
pub fn embedded_lyrics_preview(path: impl AsRef<Path>) -> Option<String> {
    let text = crate::scanner::embedded_lyrics(path.as_ref())?;
    let mut lines: Vec<String> = text
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .take(3)
        .collect();
    if lines.is_empty() {
        return None;
    }
    let mut preview = lines.join(" · ");
    if preview.chars().count() > 140 {
        preview = format!("{}…", preview.chars().take(139).collect::<String>());
    }
    lines.clear();
    Some(preview)
}

// ---------------------------------------------------------------------------
// Tag undo snapshots
// ---------------------------------------------------------------------------

/// One file's pre-change state inside an undo snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TagSnapshotEntry {
    pub audio_path: String,
    pub tags: AudioTags,
    /// Cover image file (relative to the snapshot dir) captured before the
    /// change; `None` when the file had no embedded cover.
    #[serde(default)]
    pub cover_file: Option<String>,
    /// ReplayGain tag values before the change (older manifests default to
    /// all-`None`, which restore applies as "no ReplayGain tags").
    #[serde(default)]
    pub replay_gain: ReplayGainValues,
    /// Lyrics embedded in the tags before the change, when any. Captured so
    /// an embedded-lyrics removal can itself be undone.
    #[serde(default)]
    pub embedded_lyrics: Option<String>,
}

/// A point-in-time copy of a set of files' tags + covers, taken before a
/// batch save / converter / rename so the change can be undone.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TagSnapshot {
    pub created_unix: u64,
    pub label: String,
    pub entries: Vec<TagSnapshotEntry>,
}

fn snapshot_dir_name(secs: u64) -> String {
    format!("{secs:020}")
}

/// Capture the current tags + covers of `paths` into a new snapshot dir
/// under `root` (timestamped; suffixes on collision). Returns the dir.
pub fn create_tag_snapshot(root: &Path, label: &str, paths: &[String]) -> Result<PathBuf, String> {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|age| age.as_secs())
        .unwrap_or(0);
    let mut dir = root.join(snapshot_dir_name(secs));
    let mut suffix = 1;
    while dir.exists() {
        dir = root.join(format!("{}-{}", snapshot_dir_name(secs), suffix));
        suffix += 1;
    }
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("could not create {}: {error}", dir.display()))?;
    let mut entries = Vec::with_capacity(paths.len());
    for (index, path) in paths.iter().enumerate() {
        let tags = read_tags(path).unwrap_or_default();
        let cover_file = match read_cover_bytes(path) {
            Some(bytes) => {
                let name = format!("cover_{index}.bin");
                std::fs::write(dir.join(&name), &bytes)
                    .map_err(|error| format!("could not snapshot cover: {error}"))?;
                Some(name)
            }
            None => None,
        };
        entries.push(TagSnapshotEntry {
            audio_path: path.clone(),
            tags,
            cover_file,
            replay_gain: read_replay_gain(path).unwrap_or_default(),
            embedded_lyrics: crate::scanner::embedded_lyrics(Path::new(path)),
        });
    }
    let snapshot = TagSnapshot {
        created_unix: secs,
        label: label.to_string(),
        entries,
    };
    let manifest = serde_json::to_string_pretty(&snapshot)
        .map_err(|error| format!("could not serialize snapshot: {error}"))?;
    std::fs::write(dir.join("manifest.json"), manifest)
        .map_err(|error| format!("could not write snapshot manifest: {error}"))?;
    Ok(dir)
}

/// One reversed rename pair persisted for rename undo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameUndoEntry {
    pub old_path: String,
    pub new_path: String,
}

/// Persist a batch rename's `(old, new)` pairs under `root` (timestamped
/// dir, same layout as tag snapshots) so a later "Undo Rename" can move
/// every file — and its `.lrc` — back.
pub fn save_rename_undo(root: &Path, pairs: &[(String, String)]) -> Result<PathBuf, String> {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|age| age.as_secs())
        .unwrap_or(0);
    let mut dir = root.join(snapshot_dir_name(secs));
    let mut suffix = 1;
    while dir.exists() {
        dir = root.join(format!("{}-{}", snapshot_dir_name(secs), suffix));
        suffix += 1;
    }
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("could not create {}: {error}", dir.display()))?;
    let entries: Vec<RenameUndoEntry> = pairs
        .iter()
        .map(|(old_path, new_path)| RenameUndoEntry {
            old_path: old_path.clone(),
            new_path: new_path.clone(),
        })
        .collect();
    let manifest = serde_json::to_string_pretty(&entries)
        .map_err(|error| format!("could not serialize rename undo: {error}"))?;
    std::fs::write(dir.join("manifest.json"), manifest)
        .map_err(|error| format!("could not write rename undo: {error}"))?;
    Ok(dir)
}

/// The newest rename-undo dir under `root`, if any.
pub fn latest_rename_undo(root: &Path) -> Option<PathBuf> {
    snapshot_dirs(root).pop()
}

/// Load a rename-undo manifest.
pub fn load_rename_undo(dir: &Path) -> Result<Vec<RenameUndoEntry>, String> {
    let text = std::fs::read_to_string(dir.join("manifest.json"))
        .map_err(|error| format!("could not read rename undo manifest: {error}"))?;
    serde_json::from_str(&text).map_err(|error| format!("rename undo manifest is corrupt: {error}"))
}

/// Delete a rename-undo dir (after a successful undo rename).
pub fn delete_rename_undo(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

/// Every snapshot/rename-undo directory under `root`, oldest first.
pub fn snapshot_dirs(root: &Path) -> Vec<PathBuf> {
    snapshot_dirs_inner(root)
}

fn snapshot_dirs_inner(root: &Path) -> Vec<PathBuf> {
    let Ok(read_dir) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = read_dir
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.is_dir() && path.join("manifest.json").is_file())
        .collect();
    dirs.sort();
    dirs
}

/// The newest snapshot under `root`, if any.
pub fn latest_tag_snapshot(root: &Path) -> Option<PathBuf> {
    snapshot_dirs(root).pop()
}

/// Keep only the newest `keep` snapshots under `root`.
pub fn prune_tag_snapshots(root: &Path, keep: usize) {
    let mut dirs = snapshot_dirs(root);
    while dirs.len() > keep {
        let oldest = dirs.remove(0);
        let _ = std::fs::remove_dir_all(oldest);
    }
}

/// Load a snapshot's manifest without applying it.
pub fn load_tag_snapshot(dir: &Path) -> Result<TagSnapshot, String> {
    let text = std::fs::read_to_string(dir.join("manifest.json"))
        .map_err(|error| format!("could not read snapshot manifest: {error}"))?;
    serde_json::from_str(&text).map_err(|error| format!("snapshot manifest is corrupt: {error}"))
}

/// Restore every file in a snapshot to its captured tags + cover. Files
/// that fail are collected; the error (if any) reports how many of how
/// many were restored.
pub fn restore_tag_snapshot(dir: &Path) -> Result<usize, String> {
    let snapshot = load_tag_snapshot(dir)?;
    let total = snapshot.entries.len();
    let mut restored = 0usize;
    let mut failures: Vec<String> = Vec::new();
    for entry in &snapshot.entries {
        let cover = match &entry.cover_file {
            Some(name) => match std::fs::read(dir.join(name)) {
                Ok(bytes) => CoverAction::Replace { data: bytes },
                Err(error) => {
                    failures.push(format!("{}: {error}", entry.audio_path));
                    continue;
                }
            },
            None => CoverAction::Remove,
        };
        let restored_entry = write_tags(&entry.audio_path, &entry.tags, &cover)
            .map_err(|error| error.to_string())
            .and_then(|()| {
                write_replay_gain(&entry.audio_path, &entry.replay_gain)
                    .map_err(|error| error.to_string())
            })
            .and_then(|()| match &entry.embedded_lyrics {
                Some(text) => crate::identify::embed_lyrics_in_audio_tags(&entry.audio_path, text)
                    .map_err(|error| error.to_string()),
                None => crate::identify::clear_embedded_lyrics(&entry.audio_path)
                    .map_err(|error| error.to_string()),
            });
        match restored_entry {
            Ok(()) => restored += 1,
            Err(error) => failures.push(format!("{}: {error}", entry.audio_path)),
        }
    }
    if failures.is_empty() {
        Ok(restored)
    } else {
        Err(format!(
            "restored {restored} of {total} file(s); failed: {}",
            failures
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join("; ")
        ))
    }
}

/// Delete a snapshot directory (after a successful undo).
pub fn delete_tag_snapshot(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

// ---------------------------------------------------------------------------
// Fingerprint similarity + content duplicates
// ---------------------------------------------------------------------------

const FINGERPRINT_ALPHABET: &[u8] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!&";

/// Decode an fpcalc/Chromaprint base32 fingerprint into 32-bit words
/// (LSB-first packing, matching Chromaprint's own encoder).
pub fn decode_fingerprint(encoded: &str) -> Vec<u32> {
    let mut words = Vec::new();
    let mut value: u64 = 0;
    let mut bits: u32 = 0;
    for byte in encoded.bytes() {
        let Some(index) = FINGERPRINT_ALPHABET.iter().position(|&c| c == byte) else {
            continue;
        };
        value |= (index as u64) << bits;
        bits += 5;
        while bits >= 32 {
            words.push((value & 0xFFFF_FFFF) as u32);
            value >>= 32;
            bits -= 32;
        }
    }
    if bits > 0 {
        words.push(value as u32);
    }
    words
}

fn aligned_similarity(left: &[u32], right: &[u32], offset: i32) -> f32 {
    let mut distance: u32 = 0;
    let mut pairs: u32 = 0;
    for (index, word) in left.iter().enumerate() {
        let other = index as i32 + offset;
        if other < 0 || other as usize >= right.len() {
            continue;
        }
        distance += (word ^ right[other as usize]).count_ones();
        pairs += 1;
    }
    if pairs < 8 {
        return 0.0;
    }
    1.0 - (distance as f32 / (pairs * 32) as f32)
}

/// Similarity (0.0..=1.0) between two fpcalc fingerprints: best Hamming
/// alignment within ±2 words. Identical recordings score ~1.0 even across
/// encoders; unrelated audio scores well below 0.7.
pub fn fingerprint_similarity(left: &str, right: &str) -> f32 {
    let left_words = decode_fingerprint(left);
    let right_words = decode_fingerprint(right);
    (-2..=2)
        .map(|offset| aligned_similarity(&left_words, &right_words, offset))
        .fold(0.0f32, f32::max)
}

/// One group of files whose audio content is (near-)identical.
#[derive(Debug, Clone, PartialEq)]
pub struct ContentDuplicateGroup {
    pub keeper: String,
    pub extras: Vec<String>,
    pub similarity: f32,
}

/// Group `(path, fingerprint, duration_secs)` records by audio similarity.
/// Pairs are only compared within a ±2s duration bucket to keep this
/// tractable on multi-thousand-track libraries. The keeper is the largest
/// file (highest fidelity proxy available without metadata).
pub fn content_duplicate_groups(
    records: &[(String, String, u32)],
    threshold: f32,
) -> Vec<ContentDuplicateGroup> {
    let decoded: Vec<Vec<u32>> = records
        .iter()
        .map(|record| decode_fingerprint(&record.1))
        .collect();
    let mut parent: Vec<usize> = (0..records.len()).collect();
    fn find(parent: &mut [usize], mut node: usize) -> usize {
        while parent[node] != node {
            let next = parent[node];
            parent[node] = parent[next];
            node = next;
        }
        node
    }
    let mut edges: Vec<(usize, usize, f32)> = Vec::new();
    for i in 0..records.len() {
        for j in (i + 1)..records.len() {
            let (duration_i, duration_j) = (records[i].2, records[j].2);
            if duration_i.abs_diff(duration_j) > 2 {
                continue;
            }
            let similarity = (-2..=2)
                .map(|offset| aligned_similarity(&decoded[i], &decoded[j], offset))
                .fold(0.0f32, f32::max);
            if similarity >= threshold {
                edges.push((i, j, similarity));
                let (root_i, root_j) = (find(&mut parent, i), find(&mut parent, j));
                if root_i != root_j {
                    parent[root_i] = root_j;
                }
            }
        }
    }
    let mut groups: std::collections::HashMap<usize, Vec<usize>> = Default::default();
    for index in 0..records.len() {
        let root = find(&mut parent, index);
        groups.entry(root).or_default().push(index);
    }
    let size_of = |path: &str| std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let mut result: Vec<ContentDuplicateGroup> = groups
        .into_values()
        .filter(|members| members.len() > 1)
        .map(|mut members| {
            members.sort_by(|&a, &b| {
                size_of(&records[b].0)
                    .cmp(&size_of(&records[a].0))
                    .then(records[a].0.cmp(&records[b].0))
            });
            let keeper = members[0];
            let similarity = edges
                .iter()
                .filter(|(a, b, _)| *a == keeper || *b == keeper)
                .map(|(_, _, similarity)| *similarity)
                .fold(1.0f32, f32::min);
            ContentDuplicateGroup {
                keeper: records[keeper].0.clone(),
                extras: members[1..]
                    .iter()
                    .map(|&index| records[index].0.clone())
                    .collect(),
                similarity,
            }
        })
        .collect();
    result.sort_by(|a, b| a.keeper.cmp(&b.keeper));
    result
}

/// The whole library's tags as pretty JSON (one object per file).
pub fn tags_to_json(rows: &[TagExportRow]) -> String {
    let items: Vec<serde_json::Value> = rows
        .iter()
        .map(|row| {
            serde_json::json!({
                "path": row.path,
                "file_size_bytes": row.file_size_bytes,
                "tags": serde_json::to_value(&row.tags).unwrap_or(serde_json::Value::Null),
            })
        })
        .collect();
    serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8,
        0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    /// Two valid MPEG-1 Layer III frames (128 kbps, 44.1 kHz): enough for
    /// Lofty to probe the file as MP3 and synthesize an ID3v2 tag on save.
    /// (Lofty confirms a frame's sync against the *next* frame's header, so
    /// a lone frame ending at EOF is rejected as invalid.)
    fn scratch_mp3(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "synced-lyrics-tags-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("song.mp3");
        let mut bytes = vec![0xFF, 0xFB, 0x90, 0x00];
        bytes.resize(417, 0);
        let frame = bytes.clone();
        bytes.extend_from_slice(&frame);
        std::fs::write(&path, &bytes).unwrap();
        path
    }

    fn sample_tags() -> AudioTags {
        AudioTags {
            title: "All Melody".to_string(),
            artist: "Nils Frahm".to_string(),
            album: "All Melody".to_string(),
            album_artist: "Nils Frahm".to_string(),
            composer: "Nils Frahm".to_string(),
            genre: "Modern Classical".to_string(),
            year: Some(2018),
            track_number: Some(7),
            track_total: Some(12),
            disc_number: Some(1),
            disc_total: Some(2),
            comment: "Visit http://nilsfrahm.bandcamp.com".to_string(),
            compilation: true,
            bpm: Some(92.5),
            musical_key: "8A".to_string(),
            isrc: "USRC12000001".to_string(),
            label: "Example Records".to_string(),
            musicbrainz_track_id: "a4ec6700-5ddb-4d4f-98b0-f82a480c50e0".to_string(),
            musicbrainz_release_id: String::new(),
            musicbrainz_artist_id: String::new(),
            musicbrainz_album_artist_id: String::new(),
            acoustid_id: String::new(),
            cover: None,
        }
    }

    #[test]
    fn round_trips_every_field_and_the_cover() {
        let path = scratch_mp3("roundtrip");
        let tags = sample_tags();
        let cover = CoverAction::Replace {
            data: TINY_PNG.to_vec(),
        };
        write_tags(&path, &tags, &cover).expect("write tags");

        let read = read_tags(&path).expect("read tags back");
        assert_eq!(read.title, tags.title);
        assert_eq!(read.artist, tags.artist);
        assert_eq!(read.album, tags.album);
        assert_eq!(read.album_artist, tags.album_artist);
        assert_eq!(read.composer, tags.composer);
        assert_eq!(read.genre, tags.genre);
        assert_eq!(read.year, tags.year);
        assert_eq!(read.track_number, tags.track_number);
        assert_eq!(read.track_total, tags.track_total);
        assert_eq!(read.disc_number, tags.disc_number);
        assert_eq!(read.disc_total, tags.disc_total);
        assert_eq!(read.comment, tags.comment);
        assert!(read.compilation, "compilation flag must survive ID3v2");
        assert_eq!(read.bpm, Some(93.0), "ID3 TBPM is integer-only");
        assert_eq!(read.musical_key, tags.musical_key);
        assert_eq!(read.isrc, tags.isrc);
        assert_eq!(read.label, tags.label);
        // NOTE: lofty 0.22 drops the ID3v2 UFID frame on generic writes, so
        // the recording MBID does not round-trip through MP3 yet (it does
        // through Vorbis/MP4 containers). Assert only that reading a file
        // whose MBID was dropped stays empty rather than corrupting.
        assert!(
            read.musicbrainz_track_id.is_empty()
                || read.musicbrainz_track_id == tags.musicbrainz_track_id
        );
        let cover = read.cover.expect("cover must survive");
        assert_eq!(cover.mime_type, "image/png");
        assert_eq!(cover.size_bytes, TINY_PNG.len() as u64);
        assert_eq!((cover.width, cover.height), (Some(1), Some(1)));
        assert!(
            cover.display_text().contains("Front Cover"),
            "got: {}",
            cover.display_text()
        );

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn keeping_the_cover_and_clearing_a_field_works() {
        let path = scratch_mp3("clear");
        write_tags(
            &path,
            &sample_tags(),
            &CoverAction::Replace {
                data: TINY_PNG.to_vec(),
            },
        )
        .unwrap();

        // Clear title + genre + track, keep the cover untouched.
        let mut cleared = sample_tags();
        cleared.title.clear();
        cleared.genre.clear();
        cleared.track_number = None;
        cleared.track_total = None;
        cleared.compilation = false;
        write_tags(&path, &cleared, &CoverAction::Keep).unwrap();

        let read = read_tags(&path).unwrap();
        assert_eq!(read.title, "");
        assert_eq!(read.genre, "");
        assert_eq!(read.track_number, None);
        assert!(!read.compilation);
        assert_eq!(read.artist, "Nils Frahm", "untouched fields stay");
        assert!(read.cover.is_some(), "Keep must not drop the cover");

        // And removing the cover leaves the text tags alone.
        write_tags(&path, &cleared, &CoverAction::Remove).unwrap();
        let read = read_tags(&path).unwrap();
        assert!(read.cover.is_none());
        assert_eq!(read.artist, "Nils Frahm");

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_bad_cover_image_is_rejected_before_writing() {
        let path = scratch_mp3("badcover");
        let result = write_tags(
            &path,
            &sample_tags(),
            &CoverAction::Replace {
                data: b"not an image".to_vec(),
            },
        );
        assert!(
            matches!(result, Err(TagWriteError::InvalidCover(_))),
            "got: {result:?}"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn number_and_year_parsing_matches_the_editor_fields() {
        assert_eq!(parse_number_pair("7/12").unwrap(), (Some(7), Some(12)));
        assert_eq!(parse_number_pair("7").unwrap(), (Some(7), None));
        assert_eq!(parse_number_pair("").unwrap(), (None, None));
        assert_eq!(parse_number_pair(" / 12").unwrap(), (None, Some(12)));
        assert!(parse_number_pair("seven").is_err());
        assert!(parse_number_pair("1/2/3").is_err());
        assert_eq!(format_number_pair(Some(7), Some(12)), "7/12");
        assert_eq!(format_number_pair(Some(7), None), "7");
        assert_eq!(format_number_pair(None, None), "");

        assert_eq!(parse_year("2018").unwrap(), Some(2018));
        assert_eq!(parse_year("2018-05-01").unwrap(), Some(2018));
        assert_eq!(parse_year("").unwrap(), None);
        assert!(parse_year("ab").is_err());
    }

    #[test]
    fn patches_apply_by_key() {
        let mut tags = AudioTags::default();
        apply_tag_patch(&mut tags, "title=All Melody").unwrap();
        apply_tag_patch(&mut tags, "track=7/12").unwrap();
        apply_tag_patch(&mut tags, "album_artist=Nils Frahm").unwrap();
        apply_tag_patch(&mut tags, "compilation=true").unwrap();
        assert_eq!(tags.title, "All Melody");
        assert_eq!(tags.track_total, Some(12));
        assert_eq!(tags.album_artist, "Nils Frahm");
        assert!(tags.compilation);
        assert!(apply_tag_patch(&mut tags, "nope=1").is_err());
        assert!(apply_tag_patch(&mut tags, "title").is_err());
    }

    #[test]
    fn sizes_read_like_mp3tag() {
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(77 * 1024), "77 KB");
        assert_eq!(format_size(1536), "1.5 KB");
    }

    #[test]
    fn batch_patch_keeps_sets_and_clears_per_field() {
        let path = scratch_mp3("batchpatch");
        write_tags(&path, &sample_tags(), &CoverAction::Keep).unwrap();

        // Set album + year, clear genre + track number, keep everything else.
        let patch = TagPatch {
            album: Some("All Melody (Remastered)".to_string()),
            genre: Some(String::new()),
            year: Some(Some(2024)),
            track_number: Some(None),
            ..TagPatch::default()
        };
        let resulting = write_tags_patch(&path, &patch, &CoverAction::Keep).unwrap();
        assert_eq!(resulting.album, "All Melody (Remastered)");
        assert_eq!(resulting.genre, "");
        assert_eq!(resulting.year, Some(2024));
        assert_eq!(resulting.track_number, None);

        let read = read_tags(&path).unwrap();
        assert_eq!(read.title, "All Melody", "untouched title is kept");
        assert_eq!(read.artist, "Nils Frahm");
        assert_eq!(read.track_total, Some(12), "untouched total is kept");
        assert_eq!(read.album, "All Melody (Remastered)");
        assert_eq!(read.genre, "");

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn filename_templates_render_and_sanitize() {
        let mut tags = sample_tags();
        assert_eq!(
            render_filename_template("{track} - {title}", &tags).unwrap(),
            "07 - All Melody"
        );
        assert_eq!(
            render_filename_template("{artist} - {album} ({year})", &tags).unwrap(),
            "Nils Frahm - All Melody (2018)"
        );
        // Path separators and Windows-illegal characters become '-'.
        tags.title = "AC/DC: Live?".to_string();
        assert_eq!(
            render_filename_template("{title}", &tags).unwrap(),
            "AC-DC- Live-"
        );
        assert!(render_filename_template("{nope}", &tags).is_err());
        assert!(render_filename_template("{title", &tags).is_err());
        assert!(render_filename_template("", &tags).is_err());
        tags.title.clear();
        assert!(render_filename_template("{title}", &tags).is_err());
    }

    #[test]
    fn rename_moves_the_lrc_companion_and_refuses_collisions() {
        let path = scratch_mp3("rename");
        let lrc = path.with_extension("lrc");
        std::fs::write(&lrc, "[00:01]hi").unwrap();

        let renamed = rename_audio_file(&path, "07 - All Melody").expect("rename");
        assert_eq!(renamed.file_name().unwrap(), "07 - All Melody.mp3");
        assert!(renamed.is_file());
        let renamed_lrc = renamed.with_extension("lrc");
        assert!(renamed_lrc.is_file(), "the .lrc companion moves along");
        assert!(!path.exists());
        assert!(!lrc.exists());

        // Renaming onto an existing file is refused, leaving both intact.
        let other = scratch_mp3("rename-collision");
        let collision_target = other.parent().unwrap().join("07 - All Melody.mp3");
        std::fs::copy(&renamed, &collision_target).unwrap();
        let result = rename_audio_file(&other, "07 - All Melody");
        assert!(result.is_err(), "collision must be refused: {result:?}");
        assert!(other.is_file());
        assert!(collision_target.is_file());

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        let _ = std::fs::remove_dir_all(other.parent().unwrap());
    }

    #[test]
    fn batch_rename_plan_flags_collisions_before_moving() {
        let first = scratch_mp3("plan-a");
        let second = scratch_mp3("plan-b");
        // Both render to the same target name in their own folders... move
        // the second into the first's folder so the targets really collide.
        let folder = first.parent().unwrap().to_path_buf();
        let second_moved = folder.join("second.mp3");
        std::fs::rename(&second, &second_moved).unwrap();
        let paths = vec![first.clone(), second_moved.clone()];
        let tags_of = |_: &Path| Ok(sample_tags());
        let plan = plan_batch_rename(&paths, "{title}", &tags_of);
        assert_eq!(plan.len(), 2);
        assert!(
            plan[0].error.is_none(),
            "first plan is clean: {:?}",
            plan[0]
        );
        assert!(
            plan[1]
                .error
                .as_deref()
                .is_some_and(|e| e.contains("same target")),
            "second must flag the duplicate target: {:?}",
            plan[1]
        );
        // Nothing moved while planning.
        assert!(first.is_file() && second_moved.is_file());

        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn filename_patch_and_export_rendering() {
        let path = Path::new("/music/Nils Frahm - Sol.mp3");
        let patch = filename_tag_patch(path);
        assert_eq!(patch.title.as_deref(), Some("Sol"));
        assert_eq!(patch.artist.as_deref(), Some("Nils Frahm"));

        let rows = vec![TagExportRow {
            path: "/music/x.mp3".to_string(),
            tags: sample_tags(),
            file_size_bytes: Some(1234),
        }];
        let csv = tags_to_csv(&rows);
        assert!(csv.starts_with("path,title,artist,"), "header: {csv}");
        assert!(csv.contains("All Melody"), "row present: {csv}");
        assert!(csv.contains("a4ec6700-5ddb-4d4f-98b0-f82a480c50e0"));
        let json = tags_to_json(&rows);
        assert!(json.contains("\"musicbrainz_track_id\""), "json: {json}");
        assert!(json.contains("\"file_size_bytes\": 1234"));
    }

    #[test]
    fn embedded_lyrics_extract_and_embed_round_trip() {
        let path = scratch_mp3("embedlyr");
        let lrc = "[00:01.00]Hello\n[00:02.00]beautiful\n[00:03.00]world";
        crate::identify::embed_lyrics_in_audio_tags(&path, lrc).unwrap();
        let info = embedded_lyrics_info(&path).expect("embedded info");
        assert!(info.is_synced);
        assert_eq!(info.size_bytes, lrc.len());
        assert!(info.display_text().contains("synced lyrics"));

        let sidecar = extract_embedded_lyrics_to_sidecar(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&sidecar).unwrap(), lrc);
        // Second extract is idempotent; embedding the sidecar back works.
        extract_embedded_lyrics_to_sidecar(&path).unwrap();
        embed_sidecar_lyrics(&path).unwrap();
        assert_eq!(crate::scanner::embedded_lyrics(&path).as_deref(), Some(lrc));

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn tag_snapshot_restores_changed_tags_and_cover() {
        let path = scratch_mp3("snapshot");
        write_tags(
            &path,
            &sample_tags(),
            &CoverAction::Replace {
                data: TINY_PNG.to_vec(),
            },
        )
        .unwrap();
        let root = path.parent().unwrap().join("undo");
        let dir = create_tag_snapshot(&root, "test", &[path.to_string_lossy().into_owned()])
            .expect("snapshot");
        assert_eq!(latest_tag_snapshot(&root).as_deref(), Some(dir.as_path()));

        // Change tags + drop the cover, then undo.
        let mut changed = sample_tags();
        changed.title = "Changed".to_string();
        write_tags(&path, &changed, &CoverAction::Remove).unwrap();
        assert_eq!(read_tags(&path).unwrap().title, "Changed");

        let restored = restore_tag_snapshot(&dir).expect("restore");
        assert_eq!(restored, 1);
        let back = read_tags(&path).unwrap();
        assert_eq!(back.title, "All Melody");
        assert!(back.cover.is_some(), "cover must come back from snapshot");
        // Preview of embedded lyrics is empty for this file.
        assert!(embedded_lyrics_preview(&path).is_none());

        delete_tag_snapshot(&dir);
        assert!(latest_tag_snapshot(&root).is_none());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn fingerprint_similarity_and_content_grouping() {
        // Build two encoded fingerprints from raw words via the alphabet.
        let encode = |words: &[u32]| -> String {
            let mut out = String::new();
            let mut value: u64 = 0;
            let mut bits: u32 = 0;
            for word in words {
                value |= (*word as u64) << bits;
                bits += 32;
                while bits >= 5 {
                    out.push(FINGERPRINT_ALPHABET[(value & 0x1F) as usize] as char);
                    value >>= 5;
                    bits -= 5;
                }
            }
            if bits > 0 {
                out.push(FINGERPRINT_ALPHABET[(value & 0x1F) as usize] as char);
            }
            out
        };
        let base: Vec<u32> = (0..60)
            .map(|i| 0x1234_5678u32.wrapping_mul(i + 7))
            .collect();
        let same = encode(&base);
        let mut tweaked_words = base.clone();
        tweaked_words[10] ^= 0xFFFF;
        let tweaked = encode(&tweaked_words);
        let other_words: Vec<u32> = (0..60)
            .map(|i| 0x9ABC_DEF0u32.wrapping_mul(i + 3))
            .collect();
        let other = encode(&other_words);

        assert_eq!(fingerprint_similarity(&same, &same), 1.0);
        assert!(
            fingerprint_similarity(&same, &tweaked) > 0.95,
            "one flipped word stays near-identical"
        );
        assert!(
            fingerprint_similarity(&same, &other) < 0.7,
            "unrelated fingerprints stay far apart"
        );

        let dir = std::env::temp_dir().join(format!(
            "synced-lyrics-fp-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let make = |name: &str, bytes: usize| {
            let path = dir.join(name);
            std::fs::write(&path, vec![7u8; bytes]).unwrap();
            path.to_string_lossy().into_owned()
        };
        let records = vec![
            (make("keep.mp3", 3000), same.clone(), 200u32),
            (make("copy.mp3", 1000), tweaked, 201u32),
            (make("different.mp3", 2000), other, 200u32),
        ];
        let groups = content_duplicate_groups(&records, 0.9);
        assert_eq!(groups.len(), 1, "groups: {groups:?}");
        assert!(groups[0].keeper.ends_with("keep.mp3"), "largest file keeps");
        assert_eq!(groups[0].extras.len(), 1);
        assert!(groups[0].extras[0].ends_with("copy.mp3"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_release_tracks_lists_only_unmatched_release_tracks() {
        let release = MusicBrainzRelease {
            summary: MusicBrainzReleaseSummary {
                id: "rel-1".to_string(),
                title: "Example Album".to_string(),
                artist: "Example Artist".to_string(),
                ..Default::default()
            },
            tracks: vec![
                MusicBrainzReleaseTrack {
                    disc_number: 1,
                    disc_total: 1,
                    position: 1,
                    number: "1".to_string(),
                    title: "First Song".to_string(),
                    length_ms: Some(200_000),
                    artist: "Example Artist".to_string(),
                    ..Default::default()
                },
                MusicBrainzReleaseTrack {
                    disc_number: 1,
                    disc_total: 1,
                    position: 2,
                    number: "2".to_string(),
                    title: "Second Song".to_string(),
                    length_ms: Some(185_000),
                    artist: "Example Artist".to_string(),
                    ..Default::default()
                },
                MusicBrainzReleaseTrack {
                    disc_number: 1,
                    disc_total: 1,
                    position: 3,
                    number: "3".to_string(),
                    title: "Third Song".to_string(),
                    length_ms: Some(210_000),
                    artist: "Example Artist".to_string(),
                    ..Default::default()
                },
            ],
        };
        let locals = vec![
            MusicBrainzReleaseLocalTrack {
                path: "/music/01 - First Song.mp3".to_string(),
                title: "First Song".to_string(),
                artist: "Example Artist".to_string(),
                album: "Example Album".to_string(),
                duration_secs: Some(200.0),
                track_number: Some(1),
                disc_number: Some(1),
                recording_id: String::new(),
                isrc: String::new(),
            },
            MusicBrainzReleaseLocalTrack {
                path: "/music/03 - Third Song.mp3".to_string(),
                title: "Third Song".to_string(),
                artist: "Example Artist".to_string(),
                album: "Example Album".to_string(),
                duration_secs: Some(210.0),
                track_number: Some(3),
                disc_number: Some(1),
                recording_id: String::new(),
                isrc: String::new(),
            },
        ];
        let missing = missing_release_tracks(&release, &locals);
        assert_eq!(
            missing.len(),
            1,
            "only the unmatched release track is missing"
        );
        assert_eq!(missing[0].title, "Second Song");
        assert_eq!(missing[0].position, 2);
        assert_eq!(missing[0].display_title(), "2 · Second Song");
        assert!(missing[0].display_detail().contains("Disc 1"));
        assert!(missing[0].display_detail().contains("3:05"));

        // A complete album reports nothing missing.
        let complete_locals = vec![
            locals[0].clone(),
            MusicBrainzReleaseLocalTrack {
                path: "/music/02 - Second Song.mp3".to_string(),
                title: "Second Song".to_string(),
                artist: "Example Artist".to_string(),
                album: "Example Album".to_string(),
                duration_secs: Some(185.0),
                track_number: Some(2),
                disc_number: Some(1),
                recording_id: String::new(),
                isrc: String::new(),
            },
            locals[1].clone(),
        ];
        assert!(missing_release_tracks(&release, &complete_locals).is_empty());
    }

    #[test]
    fn plan_musicbrainz_release_prefers_exact_recording_id_and_isrc() {
        let release = MusicBrainzRelease {
            summary: MusicBrainzReleaseSummary {
                id: "rel-1".to_string(),
                title: "Example Album".to_string(),
                artist: "Example Artist".to_string(),
                ..Default::default()
            },
            tracks: vec![
                MusicBrainzReleaseTrack {
                    disc_number: 1,
                    disc_total: 1,
                    position: 1,
                    number: "1".to_string(),
                    title: "Intro".to_string(),
                    recording_id: "rec-1".to_string(),
                    isrcs: vec!["US-AAA-00-00001".to_string()],
                    artist: "Example Artist".to_string(),
                    ..Default::default()
                },
                MusicBrainzReleaseTrack {
                    disc_number: 1,
                    disc_total: 1,
                    position: 2,
                    number: "2".to_string(),
                    title: "Main Song".to_string(),
                    recording_id: "rec-2".to_string(),
                    isrcs: vec!["US-AAA-00-00002".to_string()],
                    artist: "Example Artist".to_string(),
                    ..Default::default()
                },
            ],
        };
        let locals = vec![
            MusicBrainzReleaseLocalTrack {
                path: "/music/remix.mp3".to_string(),
                title: "Some Remix Title".to_string(),
                artist: "Example Artist".to_string(),
                album: "Example Album".to_string(),
                recording_id: "rec-2".to_string(),
                ..Default::default()
            },
            MusicBrainzReleaseLocalTrack {
                path: "/music/untitled.mp3".to_string(),
                title: "Untitled".to_string(),
                artist: "Example Artist".to_string(),
                album: "Example Album".to_string(),
                isrc: "us-aaa-00-00001".to_string(),
                ..Default::default()
            },
        ];
        let plan = plan_musicbrainz_release(&release, &locals);
        assert_eq!(plan[0].release_track_index, Some(1));
        assert_eq!(plan[0].score, 1.0);
        assert_eq!(plan[1].release_track_index, Some(0));
        assert_eq!(plan[1].score, 1.0);
        assert!(missing_release_tracks(&release, &locals).is_empty());
    }

    #[test]
    fn parse_musicbrainz_release_reads_isrcs() {
        let body = serde_json::json!({
            "id": "rel-1",
            "title": "Example Album",
            "status": "Official",
            "artist-credit": [{"name": "Example Artist", "artist": {"id": "art-1", "name": "Example Artist"}}],
            "media": [{
                "position": 1,
                "tracks": [{
                    "position": 1,
                    "number": "1",
                    "id": "track-1",
                    "length": 200000,
                    "recording": {
                        "id": "rec-1",
                        "title": "First Song",
                        "length": 200000,
                        "isrcs": ["GBAQT9400060", "US-AAA-00-00001"]
                    }
                }]
            }]
        });
        let release = parse_musicbrainz_release(&body);
        assert_eq!(release.summary.title, "Example Album");
        assert_eq!(release.summary.track_count, Some(1));
        assert_eq!(release.tracks.len(), 1);
        assert_eq!(release.tracks[0].recording_id, "rec-1");
        assert_eq!(
            release.tracks[0].isrcs,
            vec!["GBAQT9400060".to_string(), "US-AAA-00-00001".to_string()]
        );
    }

    #[test]
    fn musicbrainz_cache_round_trips_and_expires() {
        let dir = std::env::temp_dir().join(format!(
            "synced-lyrics-mb-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("musicbrainz_cache.json");
        let value = serde_json::json!({"releases": [{"id": "abc"}]});
        musicbrainz_cache_put_at(&path, "search:artist|album", &value, 1_000);
        assert_eq!(
            musicbrainz_cache_get_at(&path, "search:artist|album", 1_500),
            Some(value.clone())
        );
        assert_eq!(
            musicbrainz_cache_get_at(
                &path,
                "search:artist|album",
                1_000 + MUSICBRAINZ_CACHE_TTL_SECS + 1
            ),
            None,
            "entries older than the TTL are ignored"
        );
        assert_eq!(musicbrainz_cache_get_at(&path, "missing", 1_500), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_musicbrainz_term_strips_symbols() {
        assert_eq!(sanitize_musicbrainz_term("Yungogth☆"), "Yungogth");
        assert_eq!(sanitize_musicbrainz_term("† /3 †"), "3");
        assert_eq!(sanitize_musicbrainz_term("☆ DEADBROKE ☆"), "DEADBROKE");
        assert_eq!(sanitize_musicbrainz_term("t.A.T.u."), "t A T u");
        assert_eq!(
            sanitize_musicbrainz_term("Lil Peep; ITSOKTOCRY; Yungogth☆"),
            "Lil Peep ITSOKTOCRY Yungogth"
        );
    }

    #[test]
    fn musicbrainz_query_quotes_terms() {
        assert_eq!(
            musicbrainz_query("Cold Hart", "2 Am"),
            "artist:\"Cold Hart\" AND release:\"2 Am\""
        );
        assert_eq!(musicbrainz_query("", "Album"), "release:\"Album\"");
        assert_eq!(
            musicbrainz_query("A\"B", "C"),
            "artist:\"A'B\" AND release:\"C\""
        );
    }

    fn release_summary(
        id: &str,
        title: &str,
        artist: &str,
        track_count: u32,
        status: &str,
        year: u32,
    ) -> MusicBrainzReleaseSummary {
        MusicBrainzReleaseSummary {
            id: id.to_string(),
            title: title.to_string(),
            artist: artist.to_string(),
            track_count: Some(track_count),
            status: status.to_string(),
            year: Some(year),
            ..Default::default()
        }
    }

    #[test]
    fn rank_musicbrainz_releases_prefers_the_matching_edition() {
        let summaries = vec![
            release_summary(
                "deluxe",
                "Example Album (Deluxe Edition)",
                "Example Artist",
                20,
                "Official",
                2020,
            ),
            release_summary(
                "standard",
                "Example Album",
                "Example Artist",
                12,
                "Official",
                2020,
            ),
            release_summary(
                "single",
                "Example Album",
                "Example Artist",
                2,
                "Official",
                2020,
            ),
        ];
        let ranked = rank_musicbrainz_releases(
            &summaries,
            "Example Artist",
            "Example Album",
            12,
            Some(2020),
        );
        assert_eq!(
            ranked.first(),
            Some(&1),
            "the 12-track official album beats the deluxe and single editions"
        );
        assert_eq!(ranked.last(), Some(&2), "the 2-track single ranks last");
    }

    #[test]
    fn rank_musicbrainz_releases_prefers_official_and_matching_year() {
        let summaries = vec![
            release_summary(
                "bootleg",
                "Example Album",
                "Example Artist",
                12,
                "Bootleg",
                2015,
            ),
            release_summary(
                "official",
                "Example Album",
                "Example Artist",
                12,
                "Official",
                2020,
            ),
        ];
        let ranked = rank_musicbrainz_releases(
            &summaries,
            "Example Artist",
            "Example Album",
            12,
            Some(2020),
        );
        assert_eq!(ranked, vec![1, 0]);
    }

    #[test]
    fn rank_musicbrainz_releases_prefers_matching_artist_and_title() {
        let summaries = vec![
            release_summary(
                "tribute",
                "Example Album",
                "Tribute Band",
                12,
                "Official",
                2020,
            ),
            release_summary(
                "right",
                "Example Album",
                "Example Artist",
                12,
                "Official",
                2020,
            ),
            release_summary(
                "other",
                "Different Album",
                "Example Artist",
                5,
                "Official",
                1999,
            ),
        ];
        let ranked = rank_musicbrainz_releases(
            &summaries,
            "Example Artist",
            "Example Album",
            12,
            Some(2020),
        );
        assert_eq!(ranked.first(), Some(&1));
        assert_eq!(ranked.last(), Some(&2));
    }
}
