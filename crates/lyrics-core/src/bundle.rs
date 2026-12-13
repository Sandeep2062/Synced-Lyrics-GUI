//! Minimal ustar TAR writer/reader for lyrics bundles.
//!
//! A bundle is a plain `.tar` of lyric sidecar files with their library-
//! relative paths preserved. The format is deliberately tiny (no
//! compression): lyric files are a few KB each, and a hand-rolled ustar
//! writer/reader avoids a new dependency in core. Reading is hardened:
//! absolute paths and `..` components are rejected on import. Paths ustar
//! cannot split (final component > 100 bytes) use a GNU longname entry.

use std::io::{self, Read, Write};
use std::path::Path;

fn octal_field(value: u64, width: usize) -> Vec<u8> {
    let text = format!("{value:0width$o}", width = width.saturating_sub(1));
    let mut bytes = text.into_bytes();
    bytes.truncate(width.saturating_sub(1));
    bytes.push(0);
    bytes
}

fn split_long_name(name: &str) -> Option<(String, String)> {
    // ustar: prefix <= 155 bytes, name <= 100 bytes, split at a '/'.
    let bytes = name.as_bytes();
    for split in (0..bytes.len()).rev() {
        if bytes[split] != b'/' {
            continue;
        }
        let (prefix, rest) = name.split_at(split);
        let rest = &rest[1..];
        if !prefix.is_empty() && prefix.len() <= 155 && !rest.is_empty() && rest.len() <= 100 {
            return Some((prefix.to_string(), rest.to_string()));
        }
    }
    None
}

fn make_header(name_field: &[u8], prefix: &str, size: u64, mtime: u64, typeflag: u8) -> Vec<u8> {
    fn put(header: &mut [u8], offset: usize, data: &[u8]) {
        header[offset..offset + data.len()].copy_from_slice(data);
    }
    let mut header = vec![0u8; 512];
    put(&mut header, 0, name_field);
    put(&mut header, 100, &octal_field(0o644, 8));
    put(&mut header, 108, &octal_field(0, 8)); // uid
    put(&mut header, 116, &octal_field(0, 8)); // gid
    put(&mut header, 124, &octal_field(size, 12));
    put(&mut header, 136, &octal_field(mtime, 12));
    // checksum placeholder (spaces), filled below
    for byte in &mut header[148..156] {
        *byte = b' ';
    }
    header[156] = typeflag;
    if typeflag == b'L' {
        // GNU-format magic, as GNU tar emits for longname entries.
        put(&mut header, 257, b"ustar ");
        put(&mut header, 263, b" \0");
    } else {
        put(&mut header, 257, b"ustar\0");
        put(&mut header, 263, b"00");
    }
    if !prefix.is_empty() {
        put(&mut header, 345, prefix.as_bytes());
    }
    let checksum: u64 = header.iter().map(|b| *b as u64).sum();
    let checksum_text = format!("{checksum:06o}\0 ");
    put(&mut header, 148, checksum_text.as_bytes());
    header
}

/// Header blocks for one file entry. Names that ustar cannot split into
/// prefix+name (final component > 100 bytes) get a GNU longname (`L`)
/// entry ahead of a truncated-name header, which GNU tar and `read_tar`
/// both resolve back to the full path.
fn entry_headers(name: &str, size: u64, mtime: u64) -> Vec<Vec<u8>> {
    if name.len() <= 100 {
        return vec![make_header(name.as_bytes(), "", size, mtime, b'0')];
    }
    if let Some((prefix, rest)) = split_long_name(name) {
        return vec![make_header(rest.as_bytes(), &prefix, size, mtime, b'0')];
    }
    let mut data = name.as_bytes().to_vec();
    data.push(0);
    let data_len = data.len() as u64;
    data.resize(data.len().div_ceil(512) * 512, 0);
    vec![
        make_header(b"././@LongLink", "", data_len, mtime, b'L'),
        data,
        make_header(&name.as_bytes()[..100], "", size, mtime, b'0'),
    ]
}

/// Write `(arcname, source_path)` entries to `dest` as a ustar tar.
/// Missing sources are skipped. Returns the number of files written.
pub fn write_tar(entries: &[(String, std::path::PathBuf)], dest: &Path) -> io::Result<usize> {
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut file = std::fs::File::create(dest)?;
    let mut written = 0usize;
    for (arcname, source) in entries {
        let Ok(contents) = std::fs::read(source) else {
            continue;
        };
        let mtime = std::fs::metadata(source)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        for block in entry_headers(arcname, contents.len() as u64, mtime) {
            file.write_all(&block)?;
        }
        file.write_all(&contents)?;
        let padding = (512 - (contents.len() % 512)) % 512;
        if padding > 0 {
            file.write_all(&vec![0u8; padding])?;
        }
        written += 1;
    }
    file.write_all(&[0u8; 1024])?;
    file.flush()?;
    Ok(written)
}

fn parse_octal(field: &[u8]) -> u64 {
    let text = String::from_utf8_lossy(field);
    let text = text.trim_matches(|c: char| c == '\0' || c == ' ');
    u64::from_str_radix(text, 8).unwrap_or(0)
}

/// A bundle entry name that is safe to extract under a destination dir:
/// relative, no `..`, no drive/absolute prefix. Backslashes count as
/// separators (bundles created on Windows).
pub fn safe_arcname(name: &str) -> Option<String> {
    let normalized = name.replace('\\', "/");
    if normalized.starts_with('/') || normalized.is_empty() {
        return None;
    }
    let bytes = normalized.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' {
        return None; // Windows drive absolute path
    }
    for component in normalized.split('/') {
        if component == ".." {
            return None;
        }
    }
    Some(normalized)
}

/// Read a ustar tar from `reader`, returning `(name, contents)` for regular
/// files only. Directory entries are skipped.
pub fn read_tar(mut reader: impl Read) -> io::Result<Vec<(String, Vec<u8>)>> {
    let mut entries = Vec::new();
    let mut pending_long_name: Option<String> = None;
    loop {
        let mut header = [0u8; 512];
        match reader.read_exact(&mut header) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(error) => return Err(error),
        }
        if header.iter().all(|b| *b == 0) {
            break; // end-of-archive marker
        }
        let name = String::from_utf8_lossy(&header[0..100])
            .trim_end_matches('\0')
            .to_string();
        let prefix = String::from_utf8_lossy(&header[345..500])
            .trim_end_matches('\0')
            .to_string();
        let full_name = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let size = parse_octal(&header[124..136]) as usize;
        let typeflag = header[156];
        let mut contents = vec![0u8; size];
        reader.read_exact(&mut contents)?;
        let padding = (512 - (size % 512)) % 512;
        if padding > 0 {
            let mut sink = vec![0u8; padding];
            reader.read_exact(&mut sink)?;
        }
        if typeflag == b'L' {
            // GNU longname: applies to the next regular-file entry.
            let end = contents
                .iter()
                .position(|b| *b == 0)
                .unwrap_or(contents.len());
            pending_long_name = Some(String::from_utf8_lossy(&contents[..end]).into_owned());
        } else if typeflag == b'0' || typeflag == 0 {
            let full_name = pending_long_name.take().unwrap_or(full_name);
            entries.push((full_name, contents));
        } else {
            pending_long_name = None;
        }
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tar_roundtrip_and_long_names() {
        let dir = std::env::temp_dir().join(format!("slg-bundle-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("song.lrc");
        std::fs::write(&src, "[00:01]hello").unwrap();
        let long_name = "A".repeat(60) + "/" + &"B".repeat(60) + "/song.lrc";
        // Final component alone exceeds ustar's 100-byte name field: this
        // needs the GNU longname path, not a prefix split.
        let overlong_name = "C".repeat(30) + "/" + &"D".repeat(120) + ".lrc";
        let dest = dir.join("out.tar");
        let written = write_tar(
            &[
                ("Artist/Album/song.lrc".to_string(), src.clone()),
                (long_name.clone(), src.clone()),
                (overlong_name.clone(), src.clone()),
            ],
            &dest,
        )
        .unwrap();
        assert_eq!(written, 3);
        let file = std::fs::File::open(&dest).unwrap();
        let entries = read_tar(file).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].0, "Artist/Album/song.lrc");
        assert_eq!(entries[0].1, b"[00:01]hello");
        assert_eq!(entries[1].0, long_name);
        assert_eq!(entries[2].0, overlong_name);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unsafe_arcnames_are_rejected() {
        assert_eq!(safe_arcname("../evil.lrc"), None);
        assert_eq!(safe_arcname("/abs/evil.lrc"), None);
        assert_eq!(safe_arcname("C:\\evil.lrc"), None);
        assert_eq!(
            safe_arcname("Artist\\Album\\song.lrc").as_deref(),
            Some("Artist/Album/song.lrc")
        );
    }
}
