//! Headless command-line front end for the lyrics-core engine.
//!
//! The desktop app and this binary share the same SQLite library, settings
//! (including OS-keyring credentials), providers and download pipeline, so a
//! folder scanned or filled here shows up in the GUI unchanged — and the
//! other way round. Nothing GUI-specific lives in lyrics-core, which is what
//! makes this binary possible.
//!
//! Command surface mirrors the GUI: scan/status/download (batch modes),
//! fetch/apply (single-track writes), doctor/providers (Settings
//! diagnostics), search (provider chooser), find (library filters incl.
//! Favorites/Recent/Duplicates), identify (track identification, optional
//! tag writes), health (Health dashboard audit + safe-fix application),
//! show/write/offset (lyrics display and editing), favorite/delete-lyrics,
//! directories/settings administration, logs, update check, and
//! backup/restore (library database safety). Playback and the interactive
//! editor remain GUI-only by design.

use lyrics_core::{
    app_data_dir, app_log_path, apply_offset_tag, apply_offset_to_lrc, apply_tag_suggestion,
    clear_embedded_lyrics, collect_all_candidates_with_preference, compute_health_summary,
    download_track_dry_run, download_track_with_options, embed_lyrics_in_audio_tags,
    embedded_lyrics, identify_track, library_db_path, load_settings, panic_log_path,
    provider_quota_snapshots, save_settings, scan_audio_paths_incremental,
    scan_directory_incremental, write_atomic_with_backup, AmllProvider, AppSettings,
    BetterLyricsProvider, DownloadEvent, DownloadMode, DownloadOptions, DownloadOutcome,
    GeniusProvider, HealthCategory, LibraryDb, LrclibProvider, LrcmuxProvider, LyricsProvider,
    LyricsStatus, MegalobizProvider, MusixmatchProvider, NeteaseProvider, ProviderLyrics,
    ProviderName, QqMusicProvider, ScoredCandidate, Track, UnisonProvider,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

const HELP: &str = "\
synced-lyrics-cli — scriptable synced-lyrics downloads (headless)

USAGE:
  synced-lyrics-cli <command> [options] [args...]

COMMANDS:
  scan <dir...>              Scan folders and update the shared library database
  status <dir...>            Scan, then print lyrics-status counts per folder set
  download <dir...>          Scan, then download lyrics for tracks selected by --mode
  fetch <audio-file>         Download+write lyrics for one file (--dry-run = preview)
  apply <audio-file>         Write one chosen candidate (--provider/--rank)
  doctor                     Database/settings/provider/log diagnostics (no scan)
  providers                  Enabled providers with live quota/cooldown state
  search                     Query providers for one artist/title (chooser parity)
  find [query...]            Search the library database (no scan)
  identify <file...>         Suggest corrected tags (--apply writes them)
  health [dir...]            Lyrics-health audit (--apply/--offset-only fix safe issues)
  show <audio-file>          Print a track's current lyrics (sidecar or embedded)
  write <audio-file>         Write lyrics from --lyrics-text/--lyrics-file/stdin
  offset <audio-file> <ms>   Shift lyric timing by ms (writes [offset:] tag)
  favorite <file...>         Mark favorites (--unset removes)
  delete-lyrics <file...>    Delete sidecar lyrics + embedded tag lyrics
  directories [list|add|remove] <dir...>
                             List/add/remove library folders in the database
  settings [show|get|set]    View/change shared settings (secrets never printed)
  logs                       Tail app.log (--export <path> writes history+log export)
  update                     Check GitHub for a newer release (install via GUI)
  backup [destination]       Consistent backup of library.sqlite3 (VACUUM INTO)
  restore <backup> --yes     Restore library.sqlite3 from a backup

OPTIONS:
  --mode <mode>      download selection (default: missing)
                       missing        tracks with no .lrc file
                       smart          missing + plain + suspicious
                       upgrade-plain  plain lyrics only, upgrade to synced
                       fix-suspicious suspicious lyrics only
                       replace-all    every track
  --provider <name>  limit download/search to one provider (lrclib, musixmatch,
                     netease, megalobiz, genius, lrcmux, betterlyrics, amll,
                     unison, qqmusic) or 'all' (default)
  --workers <n>      provider parallelism per track (default 4, max 16)
  --limit <n>        max tracks to process (find/download; 0 = unlimited)
  --offset <n>       skip this many selected tracks first (download)
  --dry-run          report what download would pick, write nothing
  --json             machine-readable output (per-track chatter suppressed)
  --artist <name>    search: artist name (required)
  --title <name>     search: track title (required)
  --duration <secs>  search: expected duration in seconds
  --text <kind>      search/show: none (default) | best | synced | plain
  --status <s>       find filter: missing|plain|synced|suspicious|favorite|
                     recent|duplicate|all (default all)
  --query <text>     find/health text filter (or positional words for find)
  --offline          identify: filename/tags only, no LRCLib lookup
  --yes              restore: confirm replacing the current database
  --apply            identify/health/apply: perform the write (identify,
                     health safe fixes); fetch/apply write by default
  --unset            favorite/delete-less lists: unset instead of set
  --offset-only      health: only apply suggested timing-offset fixes
  --rank <n>         apply: 1-based candidate rank within --provider (default 1)
  --lines <n>        logs: tail length (default 200)
  --export <path>    logs: write export file instead of printing
  --lyrics-text <s>  write: lyrics text directly
  --lyrics-file <p>  write: read lyrics from a text file (else stdin)
  --offset-ms <ms>   offset: shift amount (alternative to positional <ms>)
  --help             show this text

EXAMPLES:
  synced-lyrics-cli download --mode missing ~/Music
  synced-lyrics-cli download --provider lrclib --workers 8 --json ~/Music
  synced-lyrics-cli fetch '~/Music/Artist/Album/01. Song.flac' --dry-run
  synced-lyrics-cli apply '~/Music/Artist/Album/01. Song.flac' --provider lrcmux
  synced-lyrics-cli favorite '~/Music/Artist/Album/01. Song.flac'
  synced-lyrics-cli settings set lrclib.enabled false
  synced-lyrics-cli settings get prefer_word_sync
  synced-lyrics-cli offset '~/Music/Artist/Album/01. Song.flac' -250
  synced-lyrics-cli doctor --json
  synced-lyrics-cli search --artist \"Cold Hart\" --title Anxiety --text best
  synced-lyrics-cli find cold hart --status missing
  synced-lyrics-cli identify \"~/Music/song (1).mp3\"
  synced-lyrics-cli health --json ~/Music
  synced-lyrics-cli backup ~/backups/library-copy.sqlite3

Exit codes: 0 = ok, 1 = a download failed, a file failed, or a fatal error
occurred, 2 = bad command line.
";

fn parse_mode(value: &str) -> Option<DownloadMode> {
    match value {
        "missing" | "missing-only" => Some(DownloadMode::MissingOnly),
        "smart" | "smart-update" => Some(DownloadMode::SmartUpdate),
        "upgrade-plain" => Some(DownloadMode::UpgradePlain),
        "fix-suspicious" => Some(DownloadMode::FixSuspicious),
        "replace-all" => Some(DownloadMode::ReplaceAll),
        _ => None,
    }
}

fn parse_provider(value: &str) -> Option<ProviderName> {
    match value.trim().to_ascii_lowercase().as_str() {
        "lrclib" => Some(ProviderName::Lrclib),
        "musixmatch" => Some(ProviderName::Musixmatch),
        "netease" => Some(ProviderName::Netease),
        "megalobiz" => Some(ProviderName::Megalobiz),
        "genius" => Some(ProviderName::Genius),
        "lrcmux" => Some(ProviderName::Lrcmux),
        "betterlyrics" => Some(ProviderName::BetterLyrics),
        "amll" => Some(ProviderName::Amll),
        "unison" => Some(ProviderName::Unison),
        "qqmusic" | "qq" => Some(ProviderName::QqMusic),
        _ => None,
    }
}

fn provider_enabled(settings: &AppSettings, name: ProviderName) -> bool {
    match name {
        ProviderName::Lrclib => settings.lrclib_enabled,
        ProviderName::Musixmatch => {
            settings.musixmatch_enabled && !settings.musixmatch_api_key.trim().is_empty()
        }
        ProviderName::Netease => settings.netease_enabled,
        ProviderName::Megalobiz => settings.megalobiz_enabled,
        ProviderName::Genius => settings.genius_enabled,
        ProviderName::Lrcmux => settings.lrcmux_enabled,
        ProviderName::BetterLyrics => settings.betterlyrics_enabled,
        ProviderName::Amll => settings.amll_enabled,
        ProviderName::Unison => settings.unison_enabled,
        ProviderName::QqMusic => settings.qqmusic_enabled,
    }
}

fn status_name(status: LyricsStatus) -> &'static str {
    match status {
        LyricsStatus::Missing => "missing",
        LyricsStatus::Plain => "plain",
        LyricsStatus::Synced => "synced",
        LyricsStatus::Suspicious => "suspicious",
    }
}

struct Cli {
    command: String,
    mode: DownloadMode,
    dry_run: bool,
    json: bool,
    offline: bool,
    yes: bool,
    workers: usize,
    limit: usize,
    offset: usize,
    provider: Option<ProviderName>,
    artist: Option<String>,
    title: Option<String>,
    duration: Option<f64>,
    text_kind: String,
    status_filter: String,
    query: Option<String>,
    positionals: Vec<String>,
    mode_set: bool,
    apply: bool,
    unset: bool,
    offset_only: bool,
    rank: usize,
    lines: usize,
    export_path: Option<String>,
    lyrics_text: Option<String>,
    lyrics_file: Option<String>,
    offset_ms: Option<i64>,
}

impl Default for Cli {
    fn default() -> Self {
        Self {
            command: String::new(),
            mode: DownloadMode::MissingOnly,
            dry_run: false,
            json: false,
            offline: false,
            yes: false,
            workers: 4,
            limit: 0,
            offset: 0,
            provider: None,
            artist: None,
            title: None,
            duration: None,
            text_kind: "none".to_string(),
            status_filter: "all".to_string(),
            query: None,
            positionals: Vec::new(),
            mode_set: false,
            apply: false,
            unset: false,
            offset_only: false,
            rank: 1,
            lines: 200,
            export_path: None,
            lyrics_text: None,
            lyrics_file: None,
            offset_ms: None,
        }
    }
}

fn parse_args(args: &[String]) -> Result<Cli, String> {
    let mut cli = Cli::default();
    let mut iter = args.iter().peekable();
    let mut command: Option<String> = None;
    while let Some(arg) = iter.next() {
        let mut take_value = |name: &str| -> Result<String, String> {
            iter.next()
                .cloned()
                .ok_or_else(|| format!("{name} needs a value (see --help)"))
        };
        match arg.as_str() {
            "--help" | "-h" | "help" => return Err("help".to_string()),
            "--dry-run" => cli.dry_run = true,
            "--json" => cli.json = true,
            "--offline" => cli.offline = true,
            "--yes" => cli.yes = true,
            "--apply" => cli.apply = true,
            "--unset" => cli.unset = true,
            "--offset-only" => cli.offset_only = true,
            "--rank" => {
                let value = take_value("--rank")?;
                cli.rank = value
                    .trim()
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n >= 1)
                    .ok_or("--rank needs a positive number")?;
            }
            "--lines" => {
                let value = take_value("--lines")?;
                cli.lines = value
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| "--lines needs a number")?;
            }
            "--export" => cli.export_path = Some(take_value("--export")?),
            "--lyrics-text" => cli.lyrics_text = Some(take_value("--lyrics-text")?),
            "--lyrics-file" => cli.lyrics_file = Some(take_value("--lyrics-file")?),
            "--offset-ms" => {
                let value = take_value("--offset-ms")?;
                cli.offset_ms = Some(
                    value
                        .trim()
                        .parse::<i64>()
                        .map_err(|_| "--offset-ms needs an integer number of milliseconds")?,
                );
            }
            "--mode" => {
                let value = take_value("--mode")?;
                cli.mode_set = true;
                cli.mode = parse_mode(&value)
                    .ok_or_else(|| format!("unknown --mode '{value}' (see --help)"))?;
            }
            "--provider" => {
                let value = take_value("--provider")?;
                if value != "all" {
                    cli.provider = Some(
                        parse_provider(&value)
                            .ok_or_else(|| format!("unknown --provider '{value}' (see --help)"))?,
                    );
                }
            }
            "--workers" => {
                let value = take_value("--workers")?;
                cli.workers = value
                    .trim()
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n >= 1)
                    .ok_or("--workers needs a positive number")?
                    .min(16);
            }
            "--limit" => {
                let value = take_value("--limit")?;
                cli.limit = value
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| "--limit needs a number")?;
            }
            "--offset" => {
                let value = take_value("--offset")?;
                cli.offset = value
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| "--offset needs a number")?;
            }
            "--artist" => cli.artist = Some(take_value("--artist")?),
            "--title" => cli.title = Some(take_value("--title")?),
            "--duration" => {
                let value = take_value("--duration")?;
                cli.duration = Some(
                    value
                        .trim()
                        .parse::<f64>()
                        .map_err(|_| "--duration needs a number of seconds")?,
                );
            }
            "--text" => cli.text_kind = take_value("--text")?,
            "--status" => cli.status_filter = take_value("--status")?,
            "--query" => cli.query = Some(take_value("--query")?),
            other if other.starts_with("--mode=") => {
                let value = &other["--mode=".len()..];
                cli.mode_set = true;
                cli.mode = parse_mode(value)
                    .ok_or_else(|| format!("unknown --mode '{value}' (see --help)"))?;
            }
            other if other.starts_with("--provider=") => {
                let value = &other["--provider=".len()..];
                if value != "all" {
                    cli.provider = Some(
                        parse_provider(value)
                            .ok_or_else(|| format!("unknown --provider '{value}' (see --help)"))?,
                    );
                }
            }
            // Negative numbers (e.g. `offset file -250`) are positionals.
            other
                if other.len() > 1
                    && other.starts_with('-')
                    && other[1..].chars().all(|c| c.is_ascii_digit()) =>
            {
                cli.positionals.push(other.to_string());
            }
            other if other.starts_with('-') && other != "-" => {
                return Err(format!("unknown option '{other}' (see --help)"));
            }
            other if command.is_none() => command = Some(other.to_string()),
            other => cli.positionals.push(other.to_string()),
        }
    }

    let command = command.ok_or_else(|| "no command given (see --help)".to_string())?;
    match command.as_str() {
        "scan" | "status" | "download" | "fetch" | "apply" | "doctor" | "providers" | "search"
        | "find" | "identify" | "health" | "show" | "write" | "offset" | "favorite"
        | "favourite" | "delete-lyrics" | "directories" | "settings" | "logs" | "update"
        | "backup" | "restore" => {}
        other => return Err(format!("unknown command '{other}' (see --help)")),
    }
    cli.command = command;
    Ok(cli)
}

fn open_database() -> Result<LibraryDb, String> {
    let data_dir = app_data_dir().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&data_dir).map_err(|e| e.to_string())?;
    LibraryDb::open(data_dir.join("library.sqlite3")).map_err(|e| e.to_string())
}

/// Scan every requested folder into the shared library and return all tracks
/// found under them. Folders are registered as library directories, exactly
/// like adding them in the GUI.
fn scan_folders(db: &LibraryDb, dirs: &[PathBuf], quiet: bool) -> Result<Vec<Track>, String> {
    let mut existing: HashMap<String, Track> = db.get_tracks_map().map_err(|e| e.to_string())?;
    let mut scanned: Vec<Track> = Vec::new();

    for dir in dirs {
        // Register the canonical path so the GUI library shows the same
        // folder the user pointed at (a bare "." would be meaningless).
        let absolute = dir.canonicalize().unwrap_or_else(|_| dir.clone());
        let root = absolute.to_string_lossy().to_string();
        db.add_directory(&root).map_err(|e| e.to_string())?;
        let result = scan_directory_incremental(&absolute, Some(&existing))
            .map_err(|e| format!("scan of {} failed: {e:?}", dir.display()))?;
        if !result.changed_tracks.is_empty() {
            db.upsert_tracks(&result.changed_tracks)
                .map_err(|e| e.to_string())?;
        }
        for track in &result.all_tracks {
            existing.insert(track.audio_path.clone(), track.clone());
        }
        if !quiet {
            println!(
                "scanned {:<40} {} track(s), {} changed",
                dir.display(),
                result.all_tracks.len(),
                result.changed_tracks.len()
            );
        }
        scanned.extend(result.all_tracks);
    }
    Ok(scanned)
}

fn dirs_or_dot(cli: &Cli) -> Vec<PathBuf> {
    if cli.positionals.is_empty() {
        vec![PathBuf::from(".")]
    } else {
        cli.positionals.iter().map(PathBuf::from).collect()
    }
}

fn status_counts(tracks: &[Track]) -> Value {
    let count = |status: LyricsStatus| tracks.iter().filter(|t| t.status == status).count();
    json!({
        "total": tracks.len(),
        "synced": count(LyricsStatus::Synced),
        "plain": count(LyricsStatus::Plain),
        "missing": count(LyricsStatus::Missing),
        "suspicious": count(LyricsStatus::Suspicious),
    })
}

fn print_status(tracks: &[Track]) {
    println!("total:      {}", tracks.len());
    let count = |status: LyricsStatus| tracks.iter().filter(|t| t.status == status).count();
    println!("synced:     {}", count(LyricsStatus::Synced));
    println!("plain:      {}", count(LyricsStatus::Plain));
    println!("missing:    {}", count(LyricsStatus::Missing));
    println!("suspicious: {}", count(LyricsStatus::Suspicious));
}

/// The enabled provider chain from the shared settings — the same selection
/// the desktop batch download uses, Genius included as the plain fallback.
/// With `--provider`, only that provider (and it must be usable).
fn build_providers(
    settings: &AppSettings,
    target: Option<ProviderName>,
) -> Result<Vec<Box<dyn LyricsProvider>>, String> {
    if let Some(name) = target {
        if !provider_enabled(settings, name) {
            return Err(format!("{} is disabled in Settings.", name.label()));
        }
    }
    let wanted =
        |name: ProviderName| provider_enabled(settings, name) && target.is_none_or(|t| t == name);
    let mut providers: Vec<Box<dyn LyricsProvider>> = Vec::new();
    if wanted(ProviderName::Lrclib) {
        providers.push(Box::new(
            LrclibProvider::new(&settings.lrclib_base_url).map_err(|e| e.to_string())?,
        ) as Box<dyn LyricsProvider>);
    }
    if wanted(ProviderName::Musixmatch) {
        providers.push(Box::new(
            MusixmatchProvider::new(settings.musixmatch_api_key.clone())
                .map_err(|e| e.to_string())?,
        ) as Box<dyn LyricsProvider>);
    }
    if wanted(ProviderName::Netease) {
        providers
            .push(Box::new(NeteaseProvider::new().map_err(|e| e.to_string())?)
                as Box<dyn LyricsProvider>);
    }
    if wanted(ProviderName::Megalobiz) {
        providers.push(
            Box::new(MegalobizProvider::new().map_err(|e| e.to_string())?)
                as Box<dyn LyricsProvider>,
        );
    }
    if wanted(ProviderName::Genius) {
        providers.push(Box::new(
            GeniusProvider::new(settings.genius_api_token.clone()).map_err(|e| e.to_string())?,
        ) as Box<dyn LyricsProvider>);
    }
    if wanted(ProviderName::Lrcmux) {
        providers
            .push(Box::new(LrcmuxProvider::new().map_err(|e| e.to_string())?)
                as Box<dyn LyricsProvider>);
    }
    if wanted(ProviderName::BetterLyrics) {
        providers.push(
            Box::new(BetterLyricsProvider::new().map_err(|e| e.to_string())?)
                as Box<dyn LyricsProvider>,
        );
    }
    if wanted(ProviderName::Amll) {
        providers
            .push(Box::new(AmllProvider::new().map_err(|e| e.to_string())?)
                as Box<dyn LyricsProvider>);
    }
    if wanted(ProviderName::Unison) {
        providers
            .push(Box::new(UnisonProvider::new().map_err(|e| e.to_string())?)
                as Box<dyn LyricsProvider>);
    }
    if wanted(ProviderName::QqMusic) {
        providers
            .push(Box::new(QqMusicProvider::new().map_err(|e| e.to_string())?)
                as Box<dyn LyricsProvider>);
    }
    Ok(providers)
}

fn cache_winner(db: &LibraryDb, track: &Track, provider: ProviderName, synced: bool, ttl: u64) {
    if ttl == 0 {
        return;
    }
    let Ok(text) = std::fs::read_to_string(&track.lrc_path) else {
        return;
    };
    let lyrics = ProviderLyrics {
        provider,
        synced: synced.then_some(text.clone()),
        plain: (!synced).then_some(text),
        confidence: 1.0,
    };
    let _ = db.cache_lyrics(&track.audio_path, &lyrics, ttl);
}

fn cache_negative(db: &LibraryDb, track: &Track, providers: &[ProviderName], ttl: u64) {
    if ttl == 0 {
        return;
    }
    let mut seen = HashSet::new();
    for provider in providers {
        if !seen.insert(*provider) {
            continue;
        }
        let lyrics = ProviderLyrics {
            provider: *provider,
            synced: None,
            plain: None,
            confidence: 0.0,
        };
        let _ = db.cache_lyrics(&track.audio_path, &lyrics, ttl);
    }
}

/// Resolve one audio file to a library track: database row when known,
/// otherwise a fresh single-file scan (not yet upserted — callers decide).
fn resolve_track(db: &LibraryDb, file: &str) -> Result<Track, String> {
    let path = PathBuf::from(file);
    if !path.is_file() {
        return Err(format!("audio file not found: {file}"));
    }
    let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
    let mut candidates = vec![canonical.to_string_lossy().into_owned(), file.to_string()];
    if !path.is_absolute() {
        if let Ok(cwd) = std::env::current_dir() {
            candidates.push(cwd.join(&path).to_string_lossy().into_owned());
        }
    }
    if let Ok(tracks) = db.tracks() {
        if let Some(track) = tracks.iter().find(|t| candidates.contains(&t.audio_path)) {
            return Ok(track.clone());
        }
    }
    let scanned = scan_audio_paths_incremental(vec![path.clone()], None, |_, _| {});
    scanned
        .all_tracks
        .into_iter()
        .next()
        .ok_or_else(|| format!("could not read audio file: {file}"))
}

/// Re-scan one file and upsert the result, returning the fresh track row.
fn rescan_and_upsert(db: &LibraryDb, audio_path: &str) -> Option<Track> {
    let scanned = scan_audio_paths_incremental(vec![PathBuf::from(audio_path)], None, |_, _| {});
    let track = scanned.all_tracks.into_iter().next()?;
    let _ = db.upsert_tracks(std::slice::from_ref(&track));
    Some(track)
}

/// Expire every cached provider answer for a track (TTL 0 = already expired).
fn expire_cache(db: &LibraryDb, audio_path: &str) {
    for provider in ProviderName::ALL {
        let lyrics = ProviderLyrics {
            provider,
            synced: None,
            plain: None,
            confidence: 0.0,
        };
        let _ = db.cache_lyrics(audio_path, &lyrics, 0);
    }
}

fn cache_candidate(db: &LibraryDb, track: &Track, scored: &ScoredCandidate, ttl: u64) {
    if ttl == 0 {
        return;
    }
    let lyrics = ProviderLyrics {
        provider: scored.candidate.provider,
        synced: scored.candidate.synced.clone(),
        plain: scored.candidate.plain.clone(),
        confidence: scored.match_score as f32,
    };
    let _ = db.cache_lyrics(&track.audio_path, &lyrics, ttl);
}

fn download_options_for(
    settings: &AppSettings,
    cli: &Cli,
    fast_synced_short_circuit: bool,
) -> DownloadOptions {
    let (cache_ttl, negative_ttl) = settings.cache_ttls();
    DownloadOptions {
        dry_run: cli.dry_run,
        backup_before_overwrite: settings.backup_lyrics_before_overwrite,
        embed_lyrics_in_tags: settings.embed_lyrics_in_tags,
        fast_synced_short_circuit,
        prefer_word_sync: settings.prefer_word_sync,
        cache_ttl_secs: cache_ttl,
        negative_cache_ttl_secs: negative_ttl,
        max_threads: cli.workers,
        ..DownloadOptions::default()
    }
}

fn candidate_kind(scored: &ScoredCandidate) -> &'static str {
    if scored.has_word_timings {
        "word-synced"
    } else if scored.candidate.synced.is_some() {
        "synced"
    } else {
        "plain"
    }
}

/// Write lyric text for a track (backup + optional tag embedding), refresh
/// its database row via rescan, expire stale cache entries, and — when the
/// text came from a provider — cache it positively and record history.
fn write_lyrics_for_track(
    db: &LibraryDb,
    track: &Track,
    text: &str,
    source: Option<ProviderName>,
    settings: &AppSettings,
) -> Result<Track, String> {
    let dest = if track.lrc_path.trim().is_empty() {
        PathBuf::from(&track.audio_path).with_extension("lrc")
    } else {
        PathBuf::from(&track.lrc_path)
    };
    write_atomic_with_backup(&dest, text, settings.backup_lyrics_before_overwrite)
        .map_err(|e| e.to_string())?;
    if settings.embed_lyrics_in_tags {
        if let Err(error) = embed_lyrics_in_audio_tags(&track.audio_path, text) {
            eprintln!("warning: could not embed lyrics in tags: {error}");
        }
    }
    expire_cache(db, &track.audio_path);
    let updated = rescan_and_upsert(db, &track.audio_path).unwrap_or_else(|| {
        let mut fallback = track.clone();
        fallback.lrc_path = dest.to_string_lossy().into_owned();
        fallback
    });
    if let Some(provider) = source {
        let synced = lyrics_core::is_synced(text);
        let (cache_ttl, _) = settings.cache_ttls();
        if cache_ttl > 0 {
            let lyrics = ProviderLyrics {
                provider,
                synced: synced.then(|| text.to_string()),
                plain: (!synced).then(|| text.to_string()),
                confidence: 1.0,
            };
            let _ = db.cache_lyrics(&updated.audio_path, &lyrics, cache_ttl);
        }
        let _ = db.add_history(
            &updated.audio_path,
            "download",
            Some(provider.label()),
            if synced { "synced" } else { "plain" },
        );
    }
    Ok(updated)
}

fn run_download(
    db: &LibraryDb,
    tracks: &[Track],
    cli: &Cli,
    settings: &AppSettings,
) -> Result<ExitCode, String> {
    let mut selected: Vec<&Track> = tracks
        .iter()
        .filter(|track| track.should_download(cli.mode))
        .collect();
    if cli.offset > 0 {
        selected = selected.into_iter().skip(cli.offset).collect();
    }
    if cli.limit > 0 {
        selected.truncate(cli.limit);
    }
    if selected.is_empty() {
        if cli.json {
            println!(
                "{}",
                json!({"downloaded":0,"not_found":0,"skipped":0,"errors":0,"dry_run":cli.dry_run,"selected":0})
            );
        } else {
            println!("nothing to download for this mode");
        }
        return Ok(ExitCode::SUCCESS);
    }
    if !cli.json {
        println!(
            "downloading for {} track(s){}...",
            selected.len(),
            if cli.dry_run { " (dry run)" } else { "" }
        );
    }

    let providers = build_providers(settings, cli.provider)?;
    if providers.is_empty() {
        return Err("no lyrics providers are enabled in settings".to_string());
    }
    let provider_names: Vec<ProviderName> = providers.iter().map(|p| p.name()).collect();
    let (cache_ttl, negative_ttl) = settings.cache_ttls();

    let options = DownloadOptions {
        dry_run: cli.dry_run,
        backup_before_overwrite: settings.backup_lyrics_before_overwrite,
        embed_lyrics_in_tags: settings.embed_lyrics_in_tags,
        // Batch runs in the GUI short-circuit the slow fallbacks once a fast
        // provider has a confident synced match; the CLI mirrors that.
        fast_synced_short_circuit: true,
        prefer_word_sync: settings.prefer_word_sync,
        cache_ttl_secs: cache_ttl,
        negative_cache_ttl_secs: negative_ttl,
        max_threads: cli.workers,
        ..DownloadOptions::default()
    };

    let cancelled = AtomicBool::new(false);
    let provider_failed = AtomicBool::new(false);

    let (mut downloaded, mut not_found, mut skipped, mut errors) = (0, 0, 0, 0);
    for track in selected {
        let label = format!("{} — {}", track.artist, track.title);
        provider_failed.store(false, Ordering::Relaxed);
        let failed_flag = &provider_failed;
        let result = download_track_with_options(
            track,
            cli.mode,
            &providers,
            &cancelled,
            options.clone(),
            |event| {
                if matches!(event, DownloadEvent::ProviderFailed { .. }) {
                    failed_flag.store(true, Ordering::Relaxed);
                }
            },
        );
        match result {
            Ok(DownloadOutcome::Downloaded { provider, synced }) => {
                downloaded += 1;
                if !cli.dry_run {
                    cache_winner(db, track, provider, synced, cache_ttl);
                }
                if cli.json {
                    // Summary JSON is printed once at the end.
                } else {
                    println!(
                        "  [{}] {label} ({provider:?})",
                        if synced { "synced" } else { "plain" }
                    );
                }
                let new_status = if synced {
                    LyricsStatus::Synced
                } else {
                    LyricsStatus::Plain
                };
                let _ =
                    db.update_lyrics_status(&track.audio_path, new_status, Some(provider.label()));
            }
            Ok(DownloadOutcome::DryRun { selected, .. }) => match selected {
                Some(provider) => {
                    downloaded += 1;
                    if !cli.json {
                        println!("  [dry-run:{provider:?}] {label}");
                    }
                }
                None => {
                    not_found += 1;
                    if !cli.json {
                        println!("  [dry-run:none] {label}");
                    }
                }
            },
            Ok(DownloadOutcome::NotFound) => {
                not_found += 1;
                if !cli.dry_run && !provider_failed.load(Ordering::Relaxed) {
                    cache_negative(db, track, &provider_names, negative_ttl);
                }
                if !cli.json {
                    println!("  [not found] {label}");
                }
            }
            Ok(DownloadOutcome::Skipped | DownloadOutcome::Cancelled) => skipped += 1,
            Err(error) => {
                errors += 1;
                eprintln!("  [error] {label}: {error}");
            }
        }
    }

    if cli.json {
        println!(
            "{}",
            json!({
                "downloaded": downloaded,
                "not_found": not_found,
                "skipped": skipped,
                "errors": errors,
                "dry_run": cli.dry_run,
                "selected": selected_count(&options, downloaded, not_found, skipped, errors),
            })
        );
    } else {
        println!(
            "done: {downloaded} downloaded, {not_found} not found, {skipped} skipped, {errors} errors"
        );
    }
    Ok(if errors > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn selected_count(
    _options: &DownloadOptions,
    downloaded: usize,
    not_found: usize,
    skipped: usize,
    errors: usize,
) -> usize {
    downloaded + not_found + skipped + errors
}

fn run_fetch(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let Some(file) = cli.positionals.first() else {
        return Err("fetch needs an audio file path".to_string());
    };
    let track = resolve_track(db, file)?;
    let _ = db.upsert_tracks(std::slice::from_ref(&track));
    let settings = load_settings().map_err(|e| e.to_string())?;
    let providers = build_providers(&settings, cli.provider)?;
    if providers.is_empty() {
        return Err("no lyrics providers are enabled in settings".to_string());
    }
    let provider_names: Vec<ProviderName> = providers.iter().map(|p| p.name()).collect();
    let (cache_ttl, negative_ttl) = settings.cache_ttls();
    // A one-file fetch always goes looking (Replace All) unless the caller
    // picked a narrower mode explicitly.
    let mode = if cli.mode_set {
        cli.mode
    } else {
        DownloadMode::ReplaceAll
    };
    let options = download_options_for(&settings, cli, false);
    let cancelled = AtomicBool::new(false);
    let provider_failed = AtomicBool::new(false);
    let failed_flag = &provider_failed;
    let outcome =
        download_track_with_options(&track, mode, &providers, &cancelled, options, |event| {
            if matches!(event, DownloadEvent::ProviderFailed { .. }) {
                failed_flag.store(true, Ordering::Relaxed);
            }
        })
        .map_err(|e| e.to_string())?;
    match outcome {
        DownloadOutcome::Downloaded { provider, synced } => {
            if !cli.dry_run {
                cache_winner(db, &track, provider, synced, cache_ttl);
            }
            let new_status = if synced {
                LyricsStatus::Synced
            } else {
                LyricsStatus::Plain
            };
            db.update_lyrics_status(&track.audio_path, new_status, Some(provider.label()))
                .map_err(|e| e.to_string())?;
            let _ = db.add_history(
                &track.audio_path,
                "download",
                Some(provider.label()),
                if synced { "synced" } else { "plain" },
            );
            if cli.json {
                println!(
                    "{}",
                    json!({"file": file, "provider": provider.label(), "synced": synced, "status": status_name(new_status), "dry_run": cli.dry_run})
                );
            } else if cli.dry_run {
                println!(
                    "would download {} lyrics from {} for {file}",
                    if synced { "synced" } else { "plain" },
                    provider.label()
                );
            } else {
                println!(
                    "saved {} lyrics from {} to {}",
                    if synced { "synced" } else { "plain" },
                    provider.label(),
                    track.lrc_path
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        DownloadOutcome::DryRun {
            candidates,
            selected,
        } => {
            if cli.json {
                println!(
                    "{}",
                    json!({"file": file, "dry_run": true, "selected": selected.map(|p| p.label()), "candidates": candidates.len()})
                );
            } else {
                match selected {
                    Some(provider) => println!(
                        "would download from {} ({} candidate(s))",
                        provider.label(),
                        candidates.len()
                    ),
                    None => println!("no candidate would be downloaded for {file}"),
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        DownloadOutcome::NotFound => {
            if !cli.dry_run && !provider_failed.load(Ordering::Relaxed) {
                cache_negative(db, &track, &provider_names, negative_ttl);
            }
            if cli.json {
                println!(
                    "{}",
                    json!({"file": file, "provider": null, "status": "missing"})
                );
            } else {
                eprintln!("no lyrics found for {file}");
            }
            Ok(ExitCode::FAILURE)
        }
        DownloadOutcome::Skipped => {
            if cli.json {
                println!("{}", json!({"file": file, "skipped": true}));
            } else {
                println!("skipped {file} (existing lyrics kept for this mode)");
            }
            Ok(ExitCode::SUCCESS)
        }
        DownloadOutcome::Cancelled => Err("download cancelled".to_string()),
    }
}

fn run_apply(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let Some(file) = cli.positionals.first() else {
        return Err("apply needs an audio file path".to_string());
    };
    let track = resolve_track(db, file)?;
    let _ = db.upsert_tracks(std::slice::from_ref(&track));
    let settings = load_settings().map_err(|e| e.to_string())?;
    let providers = build_providers(&settings, cli.provider)?;
    if providers.is_empty() {
        return Err("no lyrics providers are enabled in settings".to_string());
    }
    let cancelled = AtomicBool::new(false);
    let scored = collect_all_candidates_with_preference(
        &track,
        &providers,
        &cancelled,
        settings.prefer_word_sync,
        |_| {},
    );
    let (cache_ttl, _) = settings.cache_ttls();
    if !cli.dry_run {
        for candidate in &scored {
            cache_candidate(db, &track, candidate, cache_ttl);
        }
    }
    let Some(selected) = scored.get(cli.rank.saturating_sub(1)) else {
        return Err(format!(
            "candidate rank {} out of range ({} available)",
            cli.rank,
            scored.len()
        ));
    };
    let Some(text) = selected.candidate.best_text() else {
        return Err("selected candidate has no lyrics text".to_string());
    };
    let provider = selected.candidate.provider;
    let kind = candidate_kind(selected);
    if cli.dry_run {
        if cli.json {
            println!(
                "{}",
                json!({"file": file, "dry_run": true, "provider": provider.label(), "kind": kind, "match_score": selected.match_score, "bytes": text.len()})
            );
        } else {
            println!(
                "would write {kind} lyrics from {} (match {:.0}%, {} bytes) to {}",
                provider.label(),
                selected.match_score * 100.0,
                text.len(),
                track.lrc_path
            );
        }
        return Ok(ExitCode::SUCCESS);
    }
    let updated = write_lyrics_for_track(db, &track, text, Some(provider), &settings)?;
    if cli.json {
        println!(
            "{}",
            json!({"file": file, "provider": provider.label(), "kind": kind, "match_score": selected.match_score, "written": updated.lrc_path, "status": status_name(updated.status)})
        );
    } else {
        println!(
            "wrote {kind} lyrics from {} to {} [{}]",
            provider.label(),
            updated.lrc_path,
            status_name(updated.status)
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn run_favorite(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    if cli.positionals.is_empty() {
        return Err("favorite needs at least one audio file".to_string());
    }
    let favorite = !cli.unset;
    let mut failures = 0;
    let mut rows: Vec<Value> = Vec::new();
    for file in &cli.positionals {
        match resolve_track(db, file) {
            Ok(track) => {
                let _ = db.upsert_tracks(std::slice::from_ref(&track));
                match db.set_favorite(&track.audio_path, favorite) {
                    Ok(()) => {
                        rows.push(json!({"file": file, "audio_path": track.audio_path, "favorite": favorite}));
                        if !cli.json {
                            println!(
                                "{} {} — {}",
                                if favorite { "favorited" } else { "unfavorited" },
                                track.artist,
                                track.title
                            );
                        }
                    }
                    Err(error) => {
                        failures += 1;
                        eprintln!("{file}: {error}");
                    }
                }
            }
            Err(error) => {
                failures += 1;
                eprintln!("{file}: {error}");
            }
        }
    }
    if cli.json {
        println!("{}", json!({"results": rows}));
    }
    Ok(if failures > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn run_delete_lyrics(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    if cli.positionals.is_empty() {
        return Err("delete-lyrics needs at least one audio file".to_string());
    }
    let mut failures = 0;
    let mut rows: Vec<Value> = Vec::new();
    for file in &cli.positionals {
        let track = match resolve_track(db, file) {
            Ok(track) => track,
            Err(error) => {
                failures += 1;
                eprintln!("{file}: {error}");
                continue;
            }
        };
        let sidecar = PathBuf::from(&track.lrc_path);
        let sidecar_exists = sidecar.is_file();
        let embedded_exists = embedded_lyrics(Path::new(&track.audio_path)).is_some();
        if cli.dry_run {
            rows.push(json!({"file": file, "dry_run": true, "would_delete_sidecar": sidecar_exists, "sidecar": track.lrc_path, "would_clear_embedded": embedded_exists}));
            if !cli.json {
                println!(
                    "would delete lyrics for {} (sidecar {}, embedded {})",
                    file,
                    if sidecar_exists {
                        track.lrc_path.clone()
                    } else {
                        "none".to_string()
                    },
                    embedded_exists
                );
            }
            continue;
        }
        let mut deleted_sidecar = false;
        let mut cleared_embedded = false;
        if sidecar_exists {
            match std::fs::remove_file(&sidecar) {
                Ok(()) => deleted_sidecar = true,
                Err(error) => {
                    failures += 1;
                    eprintln!("{file}: could not delete {}: {error}", sidecar.display());
                }
            }
        }
        if embedded_exists {
            match clear_embedded_lyrics(&track.audio_path) {
                Ok(()) => cleared_embedded = true,
                Err(error) => {
                    failures += 1;
                    eprintln!("{file}: could not clear embedded lyrics: {error}");
                }
            }
        }
        expire_cache(db, &track.audio_path);
        let updated = rescan_and_upsert(db, &track.audio_path);
        let status = updated
            .as_ref()
            .map(|t| status_name(t.status))
            .unwrap_or("missing");
        rows.push(json!({"file": file, "deleted_sidecar": deleted_sidecar, "cleared_embedded": cleared_embedded, "status": status}));
        if !cli.json {
            println!("deleted lyrics for {file} (sidecar {deleted_sidecar}, embedded {cleared_embedded}) [{status}]");
        }
    }
    if cli.json {
        println!("{}", json!({"results": rows}));
    }
    Ok(if failures > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn canonical_string(path: &Path) -> String {
    path.canonicalize()
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn run_directories(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let action = cli
        .positionals
        .first()
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "list".to_string());
    match action.as_str() {
        "list" | "ls" | "show" => {
            let dirs = db.directories().map_err(|e| e.to_string())?;
            if cli.json {
                println!("{}", json!({"directories": dirs}));
            } else if dirs.is_empty() {
                println!("no library folders (run: scan <dir> or directories add <dir>)");
            } else {
                for dir in &dirs {
                    println!("{dir}");
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        "add" => {
            let rest = &cli.positionals[1..];
            if rest.is_empty() {
                return Err("directories add needs at least one folder".to_string());
            }
            let mut added: Vec<PathBuf> = Vec::new();
            let mut failures = 0;
            for dir in rest {
                let path = PathBuf::from(dir);
                if !path.is_dir() {
                    failures += 1;
                    eprintln!("{dir}: not a directory");
                    continue;
                }
                let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
                match db.add_directory(&canonical.to_string_lossy()) {
                    Ok(()) => added.push(canonical),
                    Err(error) => {
                        failures += 1;
                        eprintln!("{dir}: {error}");
                    }
                }
            }
            let scanned = if added.is_empty() {
                0
            } else {
                scan_folders(db, &added, cli.json)?.len()
            };
            if cli.json {
                println!(
                    "{}",
                    json!({"added": added.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>(), "scanned_tracks": scanned})
                );
            } else {
                for dir in &added {
                    println!("added {}", dir.display());
                }
                println!("scanned {scanned} track(s)");
            }
            Ok(if failures > 0 {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
        "remove" | "rm" | "delete" => {
            let rest = &cli.positionals[1..];
            if rest.is_empty() {
                return Err("directories remove needs at least one folder".to_string());
            }
            let mut rows: Vec<Value> = Vec::new();
            let mut failures = 0;
            for dir in rest {
                let before = db.directories().unwrap_or_default();
                let mut removed = false;
                for candidate in [canonical_string(Path::new(dir)), dir.clone()] {
                    if before.contains(&candidate) {
                        match db.remove_directory(&candidate) {
                            Ok(()) => removed = true,
                            Err(error) => eprintln!("{dir}: {error}"),
                        }
                    }
                }
                if !removed {
                    failures += 1;
                    eprintln!("{dir}: not a registered library folder");
                }
                rows.push(json!({"directory": dir, "removed": removed}));
                if !cli.json && removed {
                    println!("removed {dir}");
                }
            }
            if cli.json {
                println!("{}", json!({"results": rows}));
            }
            Ok(if failures > 0 {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
        other => Err(format!(
            "unknown directories action '{other}' (list|add|remove)"
        )),
    }
}

fn settings_to_json(s: &AppSettings) -> Value {
    json!({
        "lrclib_enabled": s.lrclib_enabled,
        "musixmatch_enabled": s.musixmatch_enabled,
        "musixmatch_api_key_configured": !s.musixmatch_api_key.trim().is_empty(),
        "netease_enabled": s.netease_enabled,
        "megalobiz_enabled": s.megalobiz_enabled,
        "genius_enabled": s.genius_enabled,
        "lrcmux_enabled": s.lrcmux_enabled,
        "betterlyrics_enabled": s.betterlyrics_enabled,
        "amll_enabled": s.amll_enabled,
        "unison_enabled": s.unison_enabled,
        "qqmusic_enabled": s.qqmusic_enabled,
        "genius_api_token_configured": !s.genius_api_token.trim().is_empty(),
        "lrclib_base_url": s.lrclib_base_url,
        "request_interval_secs": s.request_interval_secs,
        "retry_days": s.retry_days,
        "volume": s.volume,
        "muted": s.muted,
        "window_width": s.window_width,
        "window_height": s.window_height,
        "scan_on_startup": s.scan_on_startup,
        "backup_lyrics_before_overwrite": s.backup_lyrics_before_overwrite,
        "is_dark": s.is_dark,
        "embed_lyrics_in_tags": s.embed_lyrics_in_tags,
        "repeat_mode": s.repeat_mode,
        "shuffle_enabled": s.shuffle_enabled,
        "playback_speed": s.playback_speed,
        "crossfade_secs": s.crossfade_secs,
        "prefer_word_sync": s.prefer_word_sync,
        "sleep_timer_mins": s.sleep_timer_mins,
    })
}

fn settings_get(s: &AppSettings, key: &str) -> Result<Value, String> {
    let configured = |secret: &str| json!({"configured": !secret.trim().is_empty()});
    Ok(match key {
        "lrclib" | "lrclib.enabled" | "enable_lrclib" => json!(s.lrclib_enabled),
        "musixmatch" | "musixmatch.enabled" | "enable_musixmatch" => json!(s.musixmatch_enabled),
        "musixmatch_api_key" | "musixmatch.key" | "musixmatch_api" => {
            configured(&s.musixmatch_api_key)
        }
        "netease" | "netease.enabled" | "enable_netease" => json!(s.netease_enabled),
        "megalobiz" | "megalobiz.enabled" | "enable_megalobiz" => json!(s.megalobiz_enabled),
        "genius" | "genius.enabled" | "enable_genius" => json!(s.genius_enabled),
        "genius_api_token" | "genius.token" => configured(&s.genius_api_token),
        "lrcmux" | "lrcmux.enabled" | "enable_lrcmux" => json!(s.lrcmux_enabled),
        "betterlyrics" | "betterlyrics.enabled" | "enable_betterlyrics" => {
            json!(s.betterlyrics_enabled)
        }
        "amll" | "amll.enabled" | "enable_amll" => json!(s.amll_enabled),
        "unison" | "unison.enabled" | "enable_unison" => json!(s.unison_enabled),
        "qqmusic" | "qqmusic.enabled" | "enable_qqmusic" => json!(s.qqmusic_enabled),
        "lrclib_base_url" | "lrclib.url" => json!(s.lrclib_base_url),
        "request_interval_secs" | "request_interval" => json!(s.request_interval_secs),
        "retry_days" | "cache_period_days" | "cache_period" => json!(s.retry_days),
        "volume" => json!(s.volume),
        "muted" => json!(s.muted),
        "window_width" => json!(s.window_width),
        "window_height" => json!(s.window_height),
        "scan_on_startup" => json!(s.scan_on_startup),
        "backup_lyrics_before_overwrite" | "backup_before_overwrite" => {
            json!(s.backup_lyrics_before_overwrite)
        }
        "is_dark" | "dark_mode" => json!(s.is_dark),
        "embed_lyrics_in_tags" => json!(s.embed_lyrics_in_tags),
        "repeat_mode" => json!(s.repeat_mode),
        "shuffle_enabled" => json!(s.shuffle_enabled),
        "playback_speed" => json!(s.playback_speed),
        "crossfade_secs" => json!(s.crossfade_secs),
        "prefer_word_sync" => json!(s.prefer_word_sync),
        "sleep_timer_mins" | "sleep_timer" => json!(s.sleep_timer_mins),
        _ => {
            return Err(format!(
                "unknown setting '{key}' (try: lrclib.enabled, musixmatch_api_key, lrclib_base_url, request_interval_secs, retry_days, scan_on_startup, backup_before_overwrite, embed_lyrics_in_tags, prefer_word_sync, volume, muted, playback_speed, crossfade_secs, sleep_timer_mins, is_dark)"
            ))
        }
    })
}

fn parse_bool_value(value: &str) -> Result<bool, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Ok(true),
        "false" | "no" | "off" | "0" => Ok(false),
        _ => Err(format!("expected true/false, got '{value}'")),
    }
}

fn settings_set(s: &mut AppSettings, key: &str, value: &str) -> Result<(), String> {
    let trimmed = value.trim();
    match key {
        "lrclib" | "lrclib.enabled" | "enable_lrclib" => {
            s.lrclib_enabled = parse_bool_value(trimmed)?
        }
        "musixmatch" | "musixmatch.enabled" | "enable_musixmatch" => {
            s.musixmatch_enabled = parse_bool_value(trimmed)?
        }
        "musixmatch_api_key" | "musixmatch.key" | "musixmatch_api" => {
            s.musixmatch_api_key = trimmed.to_string()
        }
        "netease" | "netease.enabled" | "enable_netease" => {
            s.netease_enabled = parse_bool_value(trimmed)?
        }
        "megalobiz" | "megalobiz.enabled" | "enable_megalobiz" => {
            s.megalobiz_enabled = parse_bool_value(trimmed)?
        }
        "genius" | "genius.enabled" | "enable_genius" => {
            s.genius_enabled = parse_bool_value(trimmed)?
        }
        "genius_api_token" | "genius.token" => s.genius_api_token = trimmed.to_string(),
        "lrcmux" | "lrcmux.enabled" | "enable_lrcmux" => {
            s.lrcmux_enabled = parse_bool_value(trimmed)?
        }
        "betterlyrics" | "betterlyrics.enabled" | "enable_betterlyrics" => {
            s.betterlyrics_enabled = parse_bool_value(trimmed)?
        }
        "amll" | "amll.enabled" | "enable_amll" => s.amll_enabled = parse_bool_value(trimmed)?,
        "unison" | "unison.enabled" | "enable_unison" => {
            s.unison_enabled = parse_bool_value(trimmed)?
        }
        "qqmusic" | "qqmusic.enabled" | "enable_qqmusic" => {
            s.qqmusic_enabled = parse_bool_value(trimmed)?
        }
        "lrclib_base_url" | "lrclib.url" => {
            if trimmed.is_empty() {
                return Err("lrclib_base_url cannot be empty".to_string());
            }
            s.lrclib_base_url = trimmed.to_string();
        }
        "request_interval_secs" | "request_interval" => {
            let parsed: f64 = trimmed
                .parse()
                .map_err(|_| "request_interval_secs needs a number")?;
            if !(0.0 < parsed && parsed <= 60.0) {
                return Err("request_interval_secs must be > 0 and <= 60".to_string());
            }
            s.request_interval_secs = parsed;
        }
        "retry_days" | "cache_period_days" | "cache_period" => {
            s.retry_days =
                if trimmed.eq_ignore_ascii_case("always") {
                    0
                } else {
                    trimmed.parse::<u32>().ok().filter(|n| *n <= 3650).ok_or(
                        "retry_days needs a whole number of days (0 or 'always' = forever)",
                    )?
                };
        }
        "volume" => {
            let parsed: f32 = trimmed.parse().map_err(|_| "volume needs a number 0..1")?;
            if !(0.0..=1.0).contains(&parsed) {
                return Err("volume must be between 0 and 1".to_string());
            }
            s.volume = parsed;
        }
        "muted" => s.muted = parse_bool_value(trimmed)?,
        "window_width" => {
            s.window_width = trimmed
                .parse::<u32>()
                .ok()
                .filter(|n| *n >= 400)
                .ok_or("window_width needs an integer >= 400")?
        }
        "window_height" => {
            s.window_height = trimmed
                .parse::<u32>()
                .ok()
                .filter(|n| *n >= 300)
                .ok_or("window_height needs an integer >= 300")?
        }
        "scan_on_startup" => s.scan_on_startup = parse_bool_value(trimmed)?,
        "backup_lyrics_before_overwrite" | "backup_before_overwrite" => {
            s.backup_lyrics_before_overwrite = parse_bool_value(trimmed)?
        }
        "is_dark" | "dark_mode" => s.is_dark = parse_bool_value(trimmed)?,
        "embed_lyrics_in_tags" => s.embed_lyrics_in_tags = parse_bool_value(trimmed)?,
        "repeat_mode" => {
            s.repeat_mode = trimmed
                .parse::<u8>()
                .ok()
                .filter(|n| *n <= 2)
                .ok_or("repeat_mode needs 0, 1 or 2")?
        }
        "shuffle_enabled" => s.shuffle_enabled = parse_bool_value(trimmed)?,
        "playback_speed" => {
            let parsed: f32 = trimmed
                .parse()
                .map_err(|_| "playback_speed needs a number 0.5..2")?;
            if !(0.5..=2.0).contains(&parsed) {
                return Err("playback_speed must be between 0.5 and 2".to_string());
            }
            s.playback_speed = parsed;
        }
        "crossfade_secs" => {
            let parsed: f32 = trimmed
                .parse()
                .map_err(|_| "crossfade_secs needs a number >= 0")?;
            if !(0.0..=60.0).contains(&parsed) {
                return Err("crossfade_secs must be between 0 and 60".to_string());
            }
            s.crossfade_secs = parsed;
        }
        "prefer_word_sync" => s.prefer_word_sync = parse_bool_value(trimmed)?,
        "sleep_timer_mins" | "sleep_timer" => {
            let parsed: i32 = trimmed
                .parse()
                .map_err(|_| "sleep_timer_mins needs an integer (-1, 0 or minutes)")?;
            if !(-1..=720).contains(&parsed) {
                return Err("sleep_timer_mins must be -1, 0 or 1..720".to_string());
            }
            s.sleep_timer_mins = parsed;
        }
        _ => return Err(format!("unknown setting '{key}' (see `settings show`)")),
    }
    Ok(())
}

fn value_display(value: &Value) -> String {
    match value {
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Object(map) => map
            .get("configured")
            .and_then(Value::as_bool)
            .map(|configured| {
                if configured {
                    "configured".to_string()
                } else {
                    "not set".to_string()
                }
            })
            .unwrap_or_else(|| value.to_string()),
        _ => value.to_string(),
    }
}

fn run_settings(cli: &Cli) -> Result<ExitCode, String> {
    let action = cli
        .positionals
        .first()
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "show".to_string());
    let mut settings = load_settings().map_err(|e| e.to_string())?;
    match action.as_str() {
        "show" | "list" => {
            let report = settings_to_json(&settings);
            if cli.json {
                println!("{report}");
            } else if let Some(object) = report.as_object() {
                for (key, value) in object {
                    println!("{key} = {}", value_display(value));
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        "get" => {
            let Some(key) = cli.positionals.get(1) else {
                return Err("settings get needs a key".to_string());
            };
            let value = settings_get(&settings, key)?;
            if cli.json {
                println!("{}", json!({"key": key, "value": value}));
            } else {
                println!("{}", value_display(&value));
            }
            Ok(ExitCode::SUCCESS)
        }
        "set" => {
            let Some(key) = cli.positionals.get(1) else {
                return Err("settings set needs a key and a value".to_string());
            };
            let raw_value = match cli.positionals.get(2) {
                Some(value) if value != "-" => value.clone(),
                Some(_) => {
                    use std::io::Read as _;
                    let mut buf = String::new();
                    std::io::stdin()
                        .read_to_string(&mut buf)
                        .map_err(|e| format!("could not read value from stdin: {e}"))?;
                    buf.trim_end_matches(['\n', '\r']).to_string()
                }
                None => return Err("settings set needs a value (or - for stdin)".to_string()),
            };
            settings_set(&mut settings, key, &raw_value)?;
            save_settings(&settings).map_err(|e| e.to_string())?;
            let value = settings_get(&settings, key)?;
            if cli.json {
                println!("{}", json!({"key": key, "value": value}));
            } else {
                println!("{key} = {}", value_display(&value));
            }
            Ok(ExitCode::SUCCESS)
        }
        other => Err(format!("unknown settings action '{other}' (show|get|set)")),
    }
}

fn run_write(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let Some(file) = cli.positionals.first() else {
        return Err("write needs an audio file path".to_string());
    };
    let track = resolve_track(db, file)?;
    let _ = db.upsert_tracks(std::slice::from_ref(&track));
    let settings = load_settings().map_err(|e| e.to_string())?;
    let text = if let Some(path) = &cli.lyrics_file {
        std::fs::read_to_string(path)
            .map_err(|e| format!("could not read lyrics file {path}: {e}"))?
    } else if let Some(text) = &cli.lyrics_text {
        text.clone()
    } else {
        use std::io::Read as _;
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| format!("could not read lyrics from stdin: {e}"))?;
        buf
    };
    if text.trim().is_empty() {
        return Err("lyrics text is empty".to_string());
    }
    let dest = if track.lrc_path.trim().is_empty() {
        PathBuf::from(&track.audio_path).with_extension("lrc")
    } else {
        PathBuf::from(&track.lrc_path)
    };
    if cli.dry_run {
        if cli.json {
            println!(
                "{}",
                json!({"file": file, "dry_run": true, "would_write": dest.to_string_lossy(), "bytes": text.len()})
            );
        } else {
            println!(
                "would write {} bytes of lyrics to {}",
                text.len(),
                dest.display()
            );
        }
        return Ok(ExitCode::SUCCESS);
    }
    let updated = write_lyrics_for_track(db, &track, &text, None, &settings)?;
    if cli.json {
        println!(
            "{}",
            json!({"file": file, "written": updated.lrc_path, "status": status_name(updated.status), "bytes": text.len()})
        );
    } else {
        println!(
            "wrote {} bytes to {} [{}]",
            text.len(),
            updated.lrc_path,
            status_name(updated.status)
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn run_offset(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let Some(file) = cli.positionals.first() else {
        return Err("offset needs an audio file path".to_string());
    };
    let ms: i64 = match cli.offset_ms {
        Some(ms) => ms,
        None => cli
            .positionals
            .get(1)
            .and_then(|value| value.parse::<i64>().ok())
            .ok_or("offset needs <ms> (e.g. -250) or --offset-ms -250")?,
    };
    let track = resolve_track(db, file)?;
    let _ = db.upsert_tracks(std::slice::from_ref(&track));
    let settings = load_settings().map_err(|e| e.to_string())?;
    let sidecar = PathBuf::from(&track.lrc_path);
    let contents = std::fs::read_to_string(&sidecar)
        .ok()
        .filter(|text| !text.trim().is_empty())
        .or_else(|| embedded_lyrics(Path::new(&track.audio_path)))
        .ok_or_else(|| format!("no lyrics found to offset for {file}"))?;
    let shifted = apply_offset_tag(&contents, ms as f64 / 1000.0);
    let dest = if sidecar.is_file() {
        sidecar.clone()
    } else {
        PathBuf::from(&track.audio_path).with_extension("lrc")
    };
    if cli.dry_run {
        if cli.json {
            println!(
                "{}",
                json!({"file": file, "dry_run": true, "shift_ms": ms, "would_write": dest.to_string_lossy()})
            );
        } else {
            println!("would shift lyrics by {ms}ms in {}", dest.display());
        }
        return Ok(ExitCode::SUCCESS);
    }
    let mut target = track.clone();
    target.lrc_path = dest.to_string_lossy().into_owned();
    let updated = write_lyrics_for_track(db, &target, &shifted, None, &settings)?;
    let _ = db.update_track_offset(&updated.audio_path, 0);
    if cli.json {
        println!(
            "{}",
            json!({"file": file, "shift_ms": ms, "written": updated.lrc_path, "status": status_name(updated.status)})
        );
    } else {
        println!(
            "shifted lyrics in {} by {ms}ms [{}]",
            updated.lrc_path,
            status_name(updated.status)
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn tail_file_lines(path: &Path, max_lines: usize) -> Vec<String> {
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].iter().map(|line| line.to_string()).collect()
}

fn run_logs(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let log_path = app_log_path().map_err(|e| e.to_string())?;
    let history = db.history_entries(500).unwrap_or_default();
    let tail = tail_file_lines(&log_path, cli.lines.min(10_000));
    if let Some(export) = &cli.export_path {
        let mut text = String::from("Synced Lyrics GUI — CLI log export\n\nHistory:\n");
        for entry in &history {
            text.push_str(&format!(
                "[{}] {} — {} · {} {}\n",
                entry.action,
                entry.artist,
                entry.title,
                entry.provider.as_deref().unwrap_or("-"),
                entry.details
            ));
        }
        text.push_str(&format!("\n--- app.log (last {} lines) ---\n", tail.len()));
        for line in &tail {
            text.push_str(line);
            text.push('\n');
        }
        let export_path = PathBuf::from(export);
        if let Some(parent) = export_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
            }
        }
        std::fs::write(&export_path, &text)
            .map_err(|e| format!("could not write export {}: {e}", export_path.display()))?;
        if cli.json {
            println!(
                "{}",
                json!({"exported": export_path.to_string_lossy(), "history_entries": history.len(), "log_lines": tail.len()})
            );
        } else {
            println!(
                "exported {} history entr{} and {} log line(s) to {}",
                history.len(),
                if history.len() == 1 { "y" } else { "ies" },
                tail.len(),
                export_path.display()
            );
        }
        return Ok(ExitCode::SUCCESS);
    }
    if cli.json {
        println!(
            "{}",
            json!({"app_log": log_path.to_string_lossy(), "lines": tail})
        );
    } else if tail.is_empty() {
        println!("no app.log entries yet ({})", log_path.display());
    } else {
        for line in &tail {
            println!("{line}");
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn version_is_newer_cli(candidate: &str, current: &str) -> bool {
    fn numbers(version: &str) -> Option<Vec<u32>> {
        version
            .split('.')
            .map(|part| part.trim().parse().ok())
            .collect()
    }
    let (Some(candidate), Some(current)) = (numbers(candidate), numbers(current)) else {
        return false;
    };
    for index in 0..candidate.len().max(current.len()) {
        let new = candidate.get(index).copied().unwrap_or(0);
        let old = current.get(index).copied().unwrap_or(0);
        if new != old {
            return new > old;
        }
    }
    false
}

fn run_update(cli: &Cli) -> Result<ExitCode, String> {
    if cli.apply {
        return Err(
            "CLI cannot install updates safely while running — use GUI Settings → Check for Updates → Download & Install"
                .to_string(),
        );
    }
    let client = reqwest::blocking::Client::builder()
        .user_agent(concat!("SyncedLyricsCLI/", env!("CARGO_PKG_VERSION")))
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| format!("could not create HTTP client: {e}"))?;
    let response = client
        .get("https://api.github.com/repos/Sandeep2062/Synced-Lyrics-GUI/releases/latest")
        .send()
        .map_err(|e| format!("could not reach GitHub: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("GitHub returned {}", response.status()));
    }
    let body: Value = response
        .json()
        .map_err(|e| format!("unexpected reply from GitHub: {e}"))?;
    let Some(tag) = body.get("tag_name").and_then(Value::as_str) else {
        return Err("no releases published yet".to_string());
    };
    let current = env!("CARGO_PKG_VERSION");
    let available = version_is_newer_cli(tag.trim_start_matches(['v', 'V']), current);
    let url = body
        .get("html_url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if cli.json {
        println!(
            "{}",
            json!({"current": current, "latest": tag, "update_available": available, "release_url": url})
        );
    } else if available {
        println!("version {tag} is available (current v{current}): {url}");
    } else {
        println!("up to date (v{current})");
    }
    Ok(ExitCode::SUCCESS)
}

fn providers_report(settings: &AppSettings, as_json: bool) -> Value {
    let snapshots = provider_quota_snapshots();
    let rows: Vec<Value> = ProviderName::ALL
        .iter()
        .map(|&name| {
            let s = snapshots
                .iter()
                .find(|snapshot| snapshot.provider == name)
                .expect("quota snapshot for every provider");
            json!({
                "provider": name.label(),
                "enabled": provider_enabled(settings, name),
                "requests_per_minute": s.requests_per_minute(),
                "daily_used": s.daily_used(),
                "minute_remaining": s.minute_remaining(),
                "cooldown_seconds": s.cooldown_seconds(),
                "daily_reset_seconds": s.daily_reset_seconds(),
                "daily_limit_exhausted": s.daily_limit_exhausted(),
            })
        })
        .collect();
    if as_json {
        json!({"providers": rows})
    } else {
        for row in &rows {
            let enabled = row["enabled"].as_bool().unwrap_or(false);
            println!(
                "{:<14} {} limit {}/min · used today {} · remaining {} · cooldown {}",
                row["provider"].as_str().unwrap_or(""),
                if enabled { "[on ]" } else { "[off]" },
                row["requests_per_minute"],
                row["daily_used"],
                row["minute_remaining"],
                row["cooldown_seconds"]
                    .as_u64()
                    .map(|s| format!("{s}s"))
                    .unwrap_or_else(|| "-".to_string()),
            );
        }
        Value::Null
    }
}

fn run_doctor(cli: &Cli) -> Result<ExitCode, String> {
    let settings = load_settings().unwrap_or_default();
    let data_dir = app_data_dir().map_err(|e| e.to_string())?;
    let db_path = library_db_path().map_err(|e| e.to_string())?;
    let db = LibraryDb::open(&db_path).map_err(|e| e.to_string())?;
    let tracks = db.tracks().unwrap_or_default();
    let integrity = db
        .integrity_check()
        .unwrap_or_else(|e| format!("error: {e}"));
    let directories = db.directories().unwrap_or_default();
    let providers = providers_report(&settings, true);
    let file_size = |path: &Path| std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let report = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "data_dir": data_dir.to_string_lossy(),
        "database": db_path.to_string_lossy(),
        "integrity": integrity,
        "counts": status_counts(&tracks),
        "library_folders": directories,
        "providers": providers["providers"],
        "musixmatch_key_configured": !settings.musixmatch_api_key.trim().is_empty(),
        "genius_token_configured": !settings.genius_api_token.trim().is_empty(),
        "prefer_word_sync": settings.prefer_word_sync,
        "backup_before_overwrite": settings.backup_lyrics_before_overwrite,
        "embed_lyrics_in_tags": settings.embed_lyrics_in_tags,
        "app_log": app_log_path().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
        "app_log_bytes": app_log_path().map(|p| file_size(&p)).unwrap_or(0),
        "panic_log": panic_log_path().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
        "panic_log_bytes": panic_log_path().map(|p| file_size(&p)).unwrap_or(0),
    });
    if cli.json {
        println!("{report}");
    } else {
        println!("Synced Lyrics GUI diagnostics");
        println!("Version:        {}", env!("CARGO_PKG_VERSION"));
        println!("App data dir:   {}", data_dir.display());
        println!("Database:       {}", db_path.display());
        println!(
            "Integrity:      {}",
            report["integrity"].as_str().unwrap_or("?")
        );
        println!("Tracks:         {}", tracks.len());
        println!("Folders:        {}", directories.len());
        println!(
            "Counts:         synced {} · plain {} · missing {} · suspicious {}",
            report["counts"]["synced"],
            report["counts"]["plain"],
            report["counts"]["missing"],
            report["counts"]["suspicious"]
        );
        println!(
            "Keys configured: musixmatch {} · genius {}",
            report["musixmatch_key_configured"], report["genius_token_configured"]
        );
        println!(
            "Logs:           app.log {} bytes · panic.log {} bytes",
            report["app_log_bytes"], report["panic_log_bytes"]
        );
        providers_report(&settings, false);
    }
    Ok(ExitCode::SUCCESS)
}

fn run_search(cli: &Cli) -> Result<ExitCode, String> {
    let artist = cli
        .artist
        .clone()
        .ok_or("--artist is required for search")?;
    let title = cli.title.clone().ok_or("--title is required for search")?;
    let settings = load_settings().map_err(|e| e.to_string())?;
    let providers = build_providers(&settings, cli.provider)?;
    if providers.is_empty() {
        return Err("no lyrics providers are enabled in settings".to_string());
    }
    let track = Track {
        audio_path: String::new(),
        lrc_path: String::new(),
        artist,
        title,
        album: String::new(),
        duration_seconds: cli.duration,
        status: LyricsStatus::Missing,
        mtime: None,
        last_checked: None,
        suspicious_reason: None,
        lyrics_offset_ms: 0,
        audit_approved: false,
    };
    let cancelled = AtomicBool::new(false);
    let scored = collect_all_candidates_with_preference(
        &track,
        &providers,
        &cancelled,
        settings.prefer_word_sync,
        |_| {},
    );
    let kind = |candidate: &lyrics_core::Candidate, word: bool| {
        if word {
            "word-synced"
        } else if candidate.synced.is_some() {
            "synced"
        } else {
            "plain"
        }
    };
    let text_of = |candidate: &lyrics_core::Candidate| -> Option<String> {
        match cli.text_kind.as_str() {
            "synced" => candidate.synced.clone().or_else(|| candidate.plain.clone()),
            "plain" => candidate.plain.clone().or_else(|| candidate.synced.clone()),
            _ => candidate.best_text().map(str::to_string),
        }
    };
    if cli.json {
        let rows: Vec<Value> = scored
            .iter()
            .map(|s| {
                json!({
                    "provider": s.candidate.provider.label(),
                    "kind": kind(&s.candidate, s.has_word_timings),
                    "match_score": s.match_score,
                    "duration_seconds": s.candidate.duration_seconds,
                    "artist": s.candidate.artist,
                    "title": s.candidate.title,
                    "selection_reason": s.selection_reason,
                    "text": text_of(&s.candidate),
                })
            })
            .collect();
        println!("{}", json!({"candidates": rows}));
        return Ok(ExitCode::SUCCESS);
    }
    if scored.is_empty() {
        println!("no candidates from any provider");
        return Ok(ExitCode::SUCCESS);
    }
    for s in &scored {
        println!(
            "{:<14} {:<11} match {:>3.0}%  {} — {} ({})",
            s.candidate.provider.label(),
            kind(&s.candidate, s.has_word_timings),
            s.match_score * 100.0,
            s.candidate.artist,
            s.candidate.title,
            s.candidate
                .duration_seconds
                .map(|d| format!("{:.0}s", d))
                .unwrap_or_else(|| "?s".to_string()),
        );
        if let Some(reason) = &s.selection_reason {
            println!("               {reason}");
        }
    }
    if cli.text_kind != "none" {
        if let Some(text) = scored.first().and_then(|s| text_of(&s.candidate)) {
            println!("\n--- {} ---\n{text}", scored[0].candidate.provider.label());
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn run_find(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let mut tracks = db.tracks().unwrap_or_default();
    match cli.status_filter.to_ascii_lowercase().as_str() {
        "all" | "" => {}
        "missing" => tracks.retain(|t| t.status == LyricsStatus::Missing),
        "plain" => tracks.retain(|t| t.status == LyricsStatus::Plain),
        "synced" => tracks.retain(|t| t.status == LyricsStatus::Synced),
        "suspicious" => tracks.retain(|t| t.status == LyricsStatus::Suspicious),
        "favorite" | "favorites" => {
            let favs: HashSet<String> = db
                .favorite_paths()
                .unwrap_or_default()
                .into_iter()
                .collect();
            tracks.retain(|t| favs.contains(&t.audio_path));
        }
        "recent" => {
            let recent: HashSet<String> = db
                .recent_played_paths(usize::MAX)
                .unwrap_or_default()
                .into_iter()
                .collect();
            tracks.retain(|t| recent.contains(&t.audio_path));
        }
        "duplicate" | "duplicates" => {
            let mut counts: HashMap<String, usize> = HashMap::new();
            for t in &tracks {
                *counts
                    .entry(format!(
                        "{}|{}",
                        lyrics_core::matching::normalize_title(&t.artist),
                        lyrics_core::matching::normalize_title(&t.title)
                    ))
                    .or_default() += 1;
            }
            tracks.retain(|t| {
                counts
                    .get(&format!(
                        "{}|{}",
                        lyrics_core::matching::normalize_title(&t.artist),
                        lyrics_core::matching::normalize_title(&t.title)
                    ))
                    .is_some_and(|n| *n > 1)
            });
        }
        other => return Err(format!("unknown --status '{other}' (see --help)")),
    }
    let query_text = cli
        .query
        .clone()
        .unwrap_or_else(|| cli.positionals.join(" "));
    let needle = lyrics_core::matching::normalize_title(&query_text);
    if !needle.is_empty() {
        tracks.retain(|t| {
            let hay = format!("{} {} {} {}", t.artist, t.title, t.album, t.audio_path);
            lyrics_core::matching::normalize_title(&hay).contains(&needle)
        });
    }
    if cli.limit > 0 {
        tracks.truncate(cli.limit);
    }
    if cli.json {
        let rows: Vec<Value> = tracks
            .iter()
            .map(|t| {
                json!({
                    "artist": t.artist, "title": t.title, "album": t.album,
                    "status": status_name(t.status),
                    "duration_seconds": t.duration_seconds,
                    "audio_path": t.audio_path, "lrc_path": t.lrc_path,
                })
            })
            .collect();
        println!("{}", json!({"tracks": rows, "count": rows.len()}));
    } else {
        for t in &tracks {
            println!(
                "{} — {} [{}] {}",
                t.artist,
                t.title,
                status_name(t.status),
                t.audio_path
            );
        }
        println!("{} track(s)", tracks.len());
    }
    Ok(ExitCode::SUCCESS)
}

fn run_identify(cli: &Cli) -> Result<ExitCode, String> {
    if cli.positionals.is_empty() {
        return Err("identify needs at least one audio file".to_string());
    }
    let settings = load_settings().unwrap_or_default();
    let base = (!cli.offline)
        .then_some(settings.lrclib_base_url.as_str())
        .filter(|url| !url.trim().is_empty());
    let mut failures = 0;
    let mut rows: Vec<Value> = Vec::new();
    let db_for_apply = if cli.apply && !cli.dry_run {
        open_database().ok()
    } else {
        None
    };
    for file in &cli.positionals {
        let path = PathBuf::from(file);
        let scanned = scan_audio_paths_incremental(vec![path.clone()], None, |_, _| {});
        let Some(track) = scanned.all_tracks.into_iter().next() else {
            failures += 1;
            eprintln!("{file}: could not read audio file");
            continue;
        };
        match identify_track(&track, base) {
            Some(suggestion) => {
                let mut applied = false;
                let mut apply_error: Option<String> = None;
                if cli.apply && !cli.dry_run {
                    match apply_tag_suggestion(&path, &suggestion) {
                        Ok(()) => {
                            applied = true;
                            if let Some(db) = &db_for_apply {
                                let _ = rescan_and_upsert(db, &track.audio_path);
                            }
                        }
                        Err(error) => {
                            failures += 1;
                            apply_error = Some(error.to_string());
                        }
                    }
                }
                rows.push(json!({
                    "file": file,
                    "current_artist": suggestion.current_artist,
                    "current_title": suggestion.current_title,
                    "suggested_artist": suggestion.suggested_artist,
                    "suggested_title": suggestion.suggested_title,
                    "suggested_album": suggestion.suggested_album,
                    "confidence": suggestion.confidence,
                    "source": suggestion.source,
                    "reason": suggestion.reason,
                    "applied": applied,
                    "apply_error": apply_error,
                }));
                if !cli.json {
                    println!(
                        "{file}\n  current:  {} — {}\n  suggested: {} — {} (confidence {:.0}%, {}: {})",
                        suggestion.current_artist,
                        suggestion.current_title,
                        suggestion.suggested_artist,
                        suggestion.suggested_title,
                        suggestion.confidence * 100.0,
                        suggestion.source,
                        suggestion.reason,
                    );
                    if cli.apply {
                        if cli.dry_run {
                            println!("  would apply (dry run)");
                        } else if applied {
                            println!("  applied: yes");
                        } else if let Some(error) = &apply_error {
                            println!("  apply failed: {error}");
                        }
                    }
                }
            }
            None => {
                rows.push(json!({"file": file, "suggestion": null}));
                if !cli.json {
                    println!("{file}\n  no suggestion");
                }
            }
        }
    }
    if cli.json {
        println!("{}", json!({"results": rows}));
    }
    Ok(if failures > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn run_health(cli: &Cli, db: &LibraryDb, tracks: &[Track]) -> Result<ExitCode, String> {
    let (stats, mut issues) = compute_health_summary(tracks);
    if let Some(query) = &cli.query {
        let needle = lyrics_core::matching::normalize_title(query);
        if !needle.is_empty() {
            issues.retain(|issue| {
                let haystack = format!(
                    "{} {} {} {}",
                    issue.artist, issue.title, issue.album, issue.reason
                );
                lyrics_core::matching::normalize_title(&haystack).contains(&needle)
            });
        }
    }

    let fixing = cli.apply || cli.offset_only;
    if !fixing {
        if cli.json {
            let rows: Vec<Value> = issues
                .iter()
                .map(|issue| {
                    json!({
                        "artist": issue.artist, "title": issue.title, "album": issue.album,
                        "category": format!("{:?}", issue.category),
                        "status": status_name(issue.status),
                        "reason": issue.reason, "safe": issue.is_safe,
                        "suggested_offset_ms": issue.suggested_offset_ms,
                        "audio_path": issue.audio_path, "lrc_path": issue.lrc_path,
                    })
                })
                .collect();
            println!(
                "{}",
                json!({
                    "total": stats.total, "synced": stats.synced, "plain": stats.plain,
                    "missing": stats.missing, "suspicious": stats.suspicious,
                    "safe_issues": stats.safe_issues,
                    "wrong_song": stats.wrong_song_count, "offset": stats.offset_count,
                    "too_short_long": stats.too_short_long_count, "issues": rows,
                })
            );
            return Ok(ExitCode::SUCCESS);
        }
        println!(
            "total {} · synced {} · plain {} · missing {} · suspicious {} · safe-to-fix {} · wrong-song {} · offset {} · length {}",
            stats.total, stats.synced, stats.plain, stats.missing, stats.suspicious,
            stats.safe_issues, stats.wrong_song_count, stats.offset_count,
            stats.too_short_long_count
        );
        for issue in &issues {
            println!(
                "[{:?}] {} — {}: {}{}",
                issue.category,
                issue.artist,
                issue.title,
                issue.reason,
                if issue.is_safe { " (safe fix)" } else { "" }
            );
        }
        return Ok(ExitCode::SUCCESS);
    }

    // Fixing path: offset issues are repaired in place; missing/wrong-song/
    // length issues are re-downloaded through the normal provider pipeline
    // (the same engine behind `download --mode fix-suspicious`).
    let settings = load_settings().map_err(|e| e.to_string())?;
    let (cache_ttl, negative_ttl) = settings.cache_ttls();
    let need_downloads = !cli.offset_only
        && issues
            .iter()
            .any(|issue| issue.is_safe && issue.category != HealthCategory::Offset);
    let providers: Vec<Box<dyn LyricsProvider>> = if need_downloads {
        let built = build_providers(&settings, cli.provider)?;
        if built.is_empty() {
            return Err("no lyrics providers are enabled in settings".to_string());
        }
        built
    } else {
        Vec::new()
    };
    let provider_names: Vec<ProviderName> = providers.iter().map(|p| p.name()).collect();
    let options = download_options_for(&settings, cli, true);
    let cancelled = AtomicBool::new(false);

    let (mut fixed, mut failed, mut skipped) = (0usize, 0usize, 0usize);
    let mut processed = 0usize;
    let mut rows: Vec<Value> = Vec::new();
    for issue in &issues {
        if cli.limit > 0 && processed >= cli.limit {
            break;
        }
        let label = format!("{} — {}", issue.artist, issue.title);
        if !issue.is_safe {
            skipped += 1;
            rows.push(json!({"audio_path": issue.audio_path, "action": "skip-unsafe", "category": format!("{:?}", issue.category)}));
            continue;
        }
        processed += 1;
        match issue.category {
            HealthCategory::Offset => {
                let Some(ms) = issue.suggested_offset_ms else {
                    skipped += 1;
                    rows.push(json!({"audio_path": issue.audio_path, "action": "skip-no-offset-suggestion"}));
                    continue;
                };
                if cli.dry_run {
                    fixed += 1;
                    rows.push(json!({"audio_path": issue.audio_path, "action": "would-apply-offset", "offset_ms": ms}));
                    if !cli.json {
                        println!("would apply {ms}ms offset: {label}");
                    }
                    continue;
                }
                match std::fs::read_to_string(&issue.lrc_path) {
                    Ok(text) => {
                        let shifted = apply_offset_to_lrc(&text, ms);
                        match write_atomic_with_backup(
                            &issue.lrc_path,
                            &shifted,
                            settings.backup_lyrics_before_overwrite,
                        ) {
                            Ok(()) => {
                                if settings.embed_lyrics_in_tags {
                                    let _ = embed_lyrics_in_audio_tags(&issue.audio_path, &shifted);
                                }
                                rescan_and_upsert(db, &issue.audio_path);
                                let _ = db.update_track_offset(&issue.audio_path, 0);
                                fixed += 1;
                                rows.push(json!({"audio_path": issue.audio_path, "action": "applied-offset", "offset_ms": ms}));
                                if !cli.json {
                                    println!("applied {ms}ms offset: {label}");
                                }
                            }
                            Err(error) => {
                                failed += 1;
                                eprintln!("{label}: could not write offset fix: {error}");
                            }
                        }
                    }
                    Err(error) => {
                        failed += 1;
                        eprintln!("{label}: could not read {}: {error}", issue.lrc_path);
                    }
                }
            }
            _ if cli.offset_only => {
                skipped += 1;
                rows.push(json!({"audio_path": issue.audio_path, "action": "skip-offset-only", "category": format!("{:?}", issue.category)}));
            }
            _ => {
                let Some(track) = tracks.iter().find(|t| t.audio_path == issue.audio_path) else {
                    failed += 1;
                    eprintln!("{label}: track not found in library");
                    continue;
                };
                let mode = if issue.category == HealthCategory::Missing {
                    DownloadMode::MissingOnly
                } else {
                    DownloadMode::SmartUpdate
                };
                if cli.dry_run {
                    match download_track_dry_run(track, mode, &providers, &cancelled, None) {
                        Ok(candidates) => {
                            fixed += 1;
                            let selected = candidates
                                .first()
                                .map(|c| c.candidate.provider.label().to_string());
                            rows.push(json!({"audio_path": issue.audio_path, "action": "would-download", "selected": selected, "candidates": candidates.len()}));
                            if !cli.json {
                                println!(
                                    "would re-download: {label} (selected: {})",
                                    selected.as_deref().unwrap_or("none")
                                );
                            }
                        }
                        Err(error) => {
                            failed += 1;
                            eprintln!("{label}: dry run failed: {error}");
                        }
                    }
                    continue;
                }
                let provider_failed = AtomicBool::new(false);
                let failed_flag = &provider_failed;
                let outcome = download_track_with_options(
                    track,
                    mode,
                    &providers,
                    &cancelled,
                    options.clone(),
                    |event| {
                        if matches!(event, DownloadEvent::ProviderFailed { .. }) {
                            failed_flag.store(true, Ordering::Relaxed);
                        }
                    },
                );
                match outcome {
                    Ok(DownloadOutcome::Downloaded { provider, synced }) => {
                        cache_winner(db, track, provider, synced, cache_ttl);
                        let new_status = if synced {
                            LyricsStatus::Synced
                        } else {
                            LyricsStatus::Plain
                        };
                        let _ = db.update_lyrics_status(
                            &track.audio_path,
                            new_status,
                            Some(provider.label()),
                        );
                        let _ = db.add_history(
                            &track.audio_path,
                            "download",
                            Some(provider.label()),
                            if synced { "synced" } else { "plain" },
                        );
                        fixed += 1;
                        rows.push(json!({"audio_path": issue.audio_path, "action": "downloaded", "provider": provider.label(), "synced": synced}));
                        if !cli.json {
                            println!(
                                "re-downloaded {} lyrics from {}: {label}",
                                if synced { "synced" } else { "plain" },
                                provider.label()
                            );
                        }
                    }
                    Ok(DownloadOutcome::NotFound) => {
                        if !provider_failed.load(Ordering::Relaxed) {
                            cache_negative(db, track, &provider_names, negative_ttl);
                        }
                        skipped += 1;
                        rows.push(json!({"audio_path": issue.audio_path, "action": "not-found"}));
                        if !cli.json {
                            println!("no replacement found: {label}");
                        }
                    }
                    Ok(DownloadOutcome::Skipped | DownloadOutcome::Cancelled) => {
                        skipped += 1;
                        rows.push(json!({"audio_path": issue.audio_path, "action": "skipped"}));
                    }
                    Ok(DownloadOutcome::DryRun { .. }) => {
                        skipped += 1;
                    }
                    Err(error) => {
                        failed += 1;
                        eprintln!("{label}: {error}");
                    }
                }
            }
        }
    }

    if cli.json {
        println!(
            "{}",
            json!({"dry_run": cli.dry_run, "offset_only": cli.offset_only, "fixed": fixed, "failed": failed, "skipped": skipped, "results": rows})
        );
    } else {
        println!(
            "done: {fixed} fixed, {failed} failed, {skipped} skipped{}",
            if cli.dry_run { " (dry run)" } else { "" }
        );
    }
    Ok(if failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn run_show(cli: &Cli) -> Result<ExitCode, String> {
    let Some(file) = cli.positionals.first() else {
        return Err("show needs an audio file path".to_string());
    };
    let path = PathBuf::from(file);
    let scanned = scan_audio_paths_incremental(vec![path.clone()], None, |_, _| {});
    let Some(track) = scanned.all_tracks.into_iter().next() else {
        return Err(format!("could not read audio file: {file}"));
    };
    let text = std::fs::read_to_string(&track.lrc_path)
        .ok()
        .filter(|contents| !contents.trim().is_empty())
        .or_else(|| embedded_lyrics(&path));
    match (&text, cli.text_kind.as_str()) {
        (Some(contents), _) => {
            if cli.json {
                println!(
                    "{}",
                    json!({
                        "artist": track.artist, "title": track.title,
                        "status": status_name(track.status),
                        "lrc_path": track.lrc_path, "text": contents,
                    })
                );
            } else {
                println!("{contents}");
            }
            Ok(ExitCode::SUCCESS)
        }
        (None, _) => {
            if cli.json {
                println!(
                    "{}",
                    json!({"artist": track.artist, "title": track.title, "status": "missing", "text": null})
                );
            } else {
                println!("no lyrics found for {file}");
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn timestamp_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn run_backup(cli: &Cli) -> Result<ExitCode, String> {
    let db = open_database()?;
    let destination = match cli.positionals.first() {
        Some(value) => {
            let path = PathBuf::from(value);
            if path.is_dir() || value.ends_with('/') || value.ends_with('\\') {
                path.join(format!("library-{}.sqlite3", timestamp_secs()))
            } else {
                path
            }
        }
        None => app_data_dir()
            .map_err(|e| e.to_string())?
            .join("backups")
            .join(format!("library-{}.sqlite3", timestamp_secs())),
    };
    db.backup_to(&destination).map_err(|e| e.to_string())?;
    if cli.json {
        println!(
            "{}",
            json!({"backup": destination.to_string_lossy(), "bytes": std::fs::metadata(&destination).map(|m| m.len()).unwrap_or(0)})
        );
    } else {
        println!("library backup written to {}", destination.display());
    }
    Ok(ExitCode::SUCCESS)
}

fn run_restore(cli: &Cli) -> Result<ExitCode, String> {
    let Some(source) = cli.positionals.first() else {
        return Err("restore needs a backup file path".to_string());
    };
    if !cli.yes {
        return Err("restore replaces library.sqlite3 — re-run with --yes to confirm".to_string());
    }
    let source_path = PathBuf::from(source);
    if !source_path.is_file() {
        return Err(format!("backup file not found: {source}"));
    }
    let db_path = library_db_path().map_err(|e| e.to_string())?;
    // Safety copy of the current database before replacing it.
    if db_path.is_file() {
        let current = open_database()?;
        let safety =
            db_path.with_file_name(format!("library-pre-restore-{}.sqlite3", timestamp_secs()));
        current.backup_to(&safety).map_err(|e| e.to_string())?;
        if !cli.json {
            println!("current library saved to {}", safety.display());
        }
    }
    // VACUUM INTO refuses existing destinations, and stale WAL sidecars from
    // the old file must not be replayed onto the restored one.
    for suffix in ["", "-wal", "-shm"] {
        let mut candidate = db_path.clone().into_os_string();
        candidate.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(candidate));
    }
    let backup_db = LibraryDb::open(&source_path).map_err(|e| e.to_string())?;
    backup_db.backup_to(&db_path).map_err(|e| e.to_string())?;
    if cli.json {
        println!(
            "{}",
            json!({"restored_from": source, "database": db_path.to_string_lossy()})
        );
    } else {
        println!("library restored from {source}");
    }
    Ok(ExitCode::SUCCESS)
}

fn run(cli: Cli) -> Result<ExitCode, String> {
    let started = Instant::now();
    match cli.command.as_str() {
        "doctor" => run_doctor(&cli),
        "providers" => {
            let settings = load_settings().map_err(|e| e.to_string())?;
            let report = providers_report(&settings, cli.json);
            if cli.json {
                println!("{report}");
            }
            Ok(ExitCode::SUCCESS)
        }
        "search" => run_search(&cli),
        "find" => {
            let db = open_database()?;
            run_find(&cli, &db)
        }
        "identify" => run_identify(&cli),
        "show" => run_show(&cli),
        "fetch" => {
            let db = open_database()?;
            run_fetch(&cli, &db)
        }
        "apply" => {
            let db = open_database()?;
            run_apply(&cli, &db)
        }
        "favorite" | "favourite" => {
            let db = open_database()?;
            run_favorite(&cli, &db)
        }
        "delete-lyrics" => {
            let db = open_database()?;
            run_delete_lyrics(&cli, &db)
        }
        "directories" => {
            let db = open_database()?;
            run_directories(&cli, &db)
        }
        "settings" => run_settings(&cli),
        "write" => {
            let db = open_database()?;
            run_write(&cli, &db)
        }
        "offset" => {
            let db = open_database()?;
            run_offset(&cli, &db)
        }
        "logs" => {
            let db = open_database()?;
            run_logs(&cli, &db)
        }
        "update" => run_update(&cli),
        "backup" => run_backup(&cli),
        "restore" => run_restore(&cli),
        "health" => {
            let db = open_database()?;
            let tracks = if cli.positionals.is_empty() {
                db.tracks().unwrap_or_default()
            } else {
                scan_folders(&db, &dirs_or_dot(&cli), cli.json)?
            };
            run_health(&cli, &db, &tracks)
        }
        "scan" | "status" | "download" => {
            let db = open_database()?;
            let tracks = scan_folders(&db, &dirs_or_dot(&cli), cli.json)?;
            match cli.command.as_str() {
                "scan" => {
                    if cli.json {
                        println!(
                            "{}",
                            json!({"tracks": tracks.len(), "counts": status_counts(&tracks), "elapsed_secs": started.elapsed().as_secs_f64()})
                        );
                    }
                    Ok(ExitCode::SUCCESS)
                }
                "status" => {
                    if cli.json {
                        println!("{}", status_counts(&tracks));
                    } else {
                        print_status(&tracks);
                    }
                    Ok(ExitCode::SUCCESS)
                }
                _ => {
                    let settings = load_settings().map_err(|e| e.to_string())?;
                    run_download(&db, &tracks, &cli, &settings)
                }
            }
        }
        _ => unreachable!("command was validated in parse_args"),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cli = match parse_args(&args) {
        Ok(cli) => cli,
        Err(message) if message == "help" => {
            print!("{HELP}");
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            eprintln!("error: {message}\n\n{HELP}");
            return ExitCode::from(2);
        }
    };
    match run(cli) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::FAILURE
        }
    }
}
