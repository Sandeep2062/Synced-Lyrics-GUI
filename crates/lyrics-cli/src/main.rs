//! Headless command-line front end for the lyrics-core engine.
//!
//! The desktop app and this binary share the same SQLite library, settings
//! (including OS-keyring credentials), providers and download pipeline, so a
//! folder scanned or filled here shows up in the GUI unchanged — and the
//! other way round. Nothing GUI-specific lives in lyrics-core, which is what
//! makes this binary possible.
//!
//! Command surface mirrors the GUI: scan/status/download (batch modes),
//! doctor/providers (Settings diagnostics), search (provider chooser),
//! find (library filters incl. Favorites/Recent/Duplicates), identify
//! (track identification), health (Health dashboard audit), show (lyrics
//! display), and backup/restore (library database safety).

use lyrics_core::{
    app_data_dir, app_log_path, collect_all_candidates_with_preference, compute_health_summary,
    download_track_with_options, embedded_lyrics, identify_track, library_db_path, load_settings,
    panic_log_path, provider_quota_snapshots, scan_audio_paths_incremental,
    scan_directory_incremental, AmllProvider, AppSettings, BetterLyricsProvider, DownloadEvent,
    DownloadMode, DownloadOptions, DownloadOutcome, GeniusProvider, LibraryDb, LrclibProvider,
    LrcmuxProvider, LyricsProvider, LyricsStatus, MegalobizProvider, MusixmatchProvider,
    NeteaseProvider, ProviderLyrics, ProviderName, QqMusicProvider, Track, UnisonProvider,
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
  doctor                     Database/settings/provider/log diagnostics (no scan)
  providers                  Enabled providers with live quota/cooldown state
  search                     Query providers for one artist/title (chooser parity)
  find [query...]            Search the library database (no scan)
  identify <file...>         Suggest corrected tags for audio files
  health [dir...]            Lyrics-health audit (counts + issues)
  show <audio-file>          Print a track's current lyrics (sidecar or embedded)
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
  --help             show this text

EXAMPLES:
  synced-lyrics-cli download --mode missing ~/Music
  synced-lyrics-cli download --provider lrclib --workers 8 --json ~/Music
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
            "--mode" => {
                let value = take_value("--mode")?;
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
            other if other.starts_with('-') && other != "-" => {
                return Err(format!("unknown option '{other}' (see --help)"));
            }
            other if command.is_none() => command = Some(other.to_string()),
            other => cli.positionals.push(other.to_string()),
        }
    }

    let command = command.ok_or_else(|| "no command given (see --help)".to_string())?;
    match command.as_str() {
        "scan" | "status" | "download" | "doctor" | "providers" | "search" | "find"
        | "identify" | "health" | "show" | "backup" | "restore" => {}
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
    let (stats, issues) = compute_health_summary(tracks);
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
    let _ = db;
    Ok(ExitCode::SUCCESS)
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
