//! M3U/M3U8 playlist parsing and writing (shared by GUI import/export and
//! the CLI `playlist` command).

use std::path::{Component, Path, PathBuf};

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && (bytes[i + 1] as char).is_ascii_hexdigit()
            && (bytes[i + 2] as char).is_ascii_hexdigit()
        {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(value) = u8::from_str_radix(hex, 16) {
                out.push(value);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse an M3U/M3U8 playlist. `#EXTINF` metadata lines and comments are
/// skipped; relative entries resolve against the playlist's own directory;
/// `file://` URLs are decoded. Windows-style paths (`C:\Music\…`, `C:/…`)
/// are kept verbatim so they round-trip when the playlist is used on Windows.
pub fn parse_m3u(text: &str, base_dir: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let entry = line
            .strip_prefix("file://")
            .map(|rest| {
                let decoded = percent_decode(rest);
                // file:///C:/Music/x.mp3 -> C:/Music/x.mp3 (keep drive form);
                // file:///home/u/x.mp3 -> /home/u/x.mp3.
                if decoded.len() >= 3 && decoded.as_bytes()[1] == b':' && decoded.starts_with('/') {
                    decoded[1..].to_string()
                } else {
                    decoded
                }
            })
            .unwrap_or_else(|| line.to_string());
        let path = PathBuf::from(&entry);
        if path.is_absolute() {
            paths.push(path);
        } else {
            paths.push(base_dir.join(path));
        }
    }
    paths
}

/// Path of `target` relative to `base_dir` when they share a root prefix
/// (component-wise), otherwise the absolute target. Used so exported
/// playlists stay portable inside a music folder.
pub fn m3u_relative_path(base_dir: &Path, target: &Path) -> PathBuf {
    let base: Vec<Component<'_>> = base_dir.components().collect();
    let target_comps: Vec<Component<'_>> = target.components().collect();
    let mut common = 0;
    while common < base.len() && common < target_comps.len() && base[common] == target_comps[common]
    {
        common += 1;
    }
    // No shared prefix (or only the root): keep absolute.
    if common == 0 {
        return target.to_path_buf();
    }
    let mut rel = PathBuf::new();
    for _ in common..base.len() {
        rel.push("..");
    }
    for comp in &target_comps[common..] {
        rel.push(comp.as_os_str());
    }
    if rel.as_os_str().is_empty() {
        target.to_path_buf()
    } else {
        rel
    }
}

/// Serialize tracks as M3U text with `#EXTINF` artist/title lines. Paths are
/// written relative to the playlist file's directory when possible.
pub fn write_m3u(tracks: &[(String, String, PathBuf)], playlist_path: &Path) -> String {
    let base_dir = playlist_path.parent().unwrap_or_else(|| Path::new("."));
    let mut out = String::from("#EXTM3U\n");
    for (artist, title, path) in tracks {
        out.push_str(&format!("#EXTINF:-1,{artist} - {title}\n"));
        // M3U is a text format: always forward slashes, even on Windows.
        out.push_str(
            &m3u_relative_path(base_dir, path)
                .to_string_lossy()
                .replace('\\', "/"),
        );
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_relative_absolute_and_file_urls() {
        let base = Path::new("/music");
        let text = "#EXTM3U\n#EXTINF:-1,A - B\nArtist/Album/01. Song.flac\n#EXTINF:-1,C - D\nfile:///music/C%20D/song%20one.mp3\n/abs/path.flac\n";
        let paths = parse_m3u(text, base);
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/music/Artist/Album/01. Song.flac"),
                PathBuf::from("/music/C D/song one.mp3"),
                PathBuf::from("/abs/path.flac"),
            ]
        );
    }

    #[test]
    fn writes_relative_paths_when_possible() {
        let tracks = vec![(
            "Artist".to_string(),
            "Title".to_string(),
            PathBuf::from("/music/Artist/Album/song.flac"),
        )];
        let text = write_m3u(&tracks, Path::new("/music/playlists/favs.m3u"));
        assert!(text.contains("#EXTINF:-1,Artist - Title\n"));
        assert!(text.contains("../Artist/Album/song.flac"));
    }
}
