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
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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
        artist: non_empty(tag.artist()),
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
                "unknown tag '{other}' (title, artist, album, album-artist, composer, genre, year, track, disc, comment, compilation)"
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
#[derive(Debug, Clone, Default, PartialEq, Eq)]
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
            other => {
                return Err(format!(
                    "unknown placeholder {{{other}}} (available: title, artist, album, album-artist, composer, genre, year, track, track-total, disc, disc-total)"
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
}
