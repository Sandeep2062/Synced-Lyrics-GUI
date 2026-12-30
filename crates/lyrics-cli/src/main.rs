#![recursion_limit = "256"]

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
//! Favorites/Recent/Duplicates/Rated), identify (track identification incl.
//! AcoustID batch, optional tag writes), tags (single + batch editing, tag
//! snapshots, Filename → Tags, rename undo), rename/autotag/missing-tracks
//! (album completeness + exports), covers (candidates + batch missing-cover
//! fetch), health/tag-health (audit, safe fixes, approve warnings),
//! show/write/offset/autosync/translate (lyrics display and editing),
//! favorite/rating/delete-lyrics, play (terminal playback), directories/
//! settings/cache administration, logs, update check, and backup/restore
//! (library database safety).

mod missing_tracks;
mod play;

#[allow(unused_imports)] // content_duplicate_groups is currently test-only
use lyrics_core::{
    active_cover_sources, align_plain_lines, app_data_dir, app_log_path, apply_offset_tag,
    apply_offset_to_lrc, apply_tag_health_patch, apply_tag_patch, apply_tag_suggestion,
    audit_tag_health, auto_sync_lines, clear_embedded_lyrics,
    collect_all_candidates_with_preference, compute_health_summary, compute_insights,
    content_duplicate_groups, cover_source_label, create_tag_snapshot, delete_rename_undo,
    delete_tag_snapshot, download_track_dry_run, download_track_with_options,
    embed_lyrics_in_audio_tags, embed_sidecar_lyrics, embedded_lyrics,
    extract_embedded_lyrics_to_sidecar, fetch_cover_art, fetch_cover_art_sources,
    fetch_cover_candidates, fetch_discogs_cover_art, fetch_musicbrainz_release, filename_tag_patch,
    fingerprint_with_fpcalc, fit_affine_transfer, folder_cover_art, format_number_pair,
    identify_track, latest_rename_undo, latest_tag_snapshot, library_db_path, list_operations,
    load_media_server_inputs, load_rename_undo, load_settings, load_tag_health_inputs,
    load_tag_snapshot, lookup_acoustid, lookup_musicbrainz_match, match_online_playlist,
    measure_album_loudness, measure_loudness, measure_loudness_detailed, media_server_report,
    optimize_embedded_cover, panic_log_path, parse_m3u, parse_online_playlist,
    plain_lines_from_text, plan_batch_rename, plan_musicbrainz_release, plan_organize,
    provider_quota_snapshots, read_cover_bytes, read_cover_image, read_tags, read_tar,
    rename_audio_file, render_filename_template, replace_embedded_cover, restore_operation,
    restore_tag_snapshot, safe_arcname, save_rename_undo, save_settings,
    scan_audio_paths_incremental, scan_directory_incremental, search_musicbrainz_releases,
    sniff_image_mime, tag_export_rows, tags_to_csv, tags_to_json,
    validate_album_source_credentials, write_atomic_with_backup, write_atomic_with_version,
    write_m3u, write_replay_gain, write_tags, write_tags_patch, write_tar, AlbumSourceCredentials,
    AmllProvider, AppSettings, AudioTags, BetterLyricsProvider, CoverAction, DownloadEvent,
    DownloadMode, DownloadOptions, DownloadOutcome, FingerprintRecord, GeniusProvider,
    HealthCategory, LibraryDb, LoudnessMeasurement, LrclibProvider, LrcmuxProvider, LyricsProvider,
    LyricsStatus, MegalobizProvider, MusicBrainzReleaseLocalTrack, MusixmatchProvider,
    NeteaseProvider, OnlinePlaylistEntry, OperationKind, OperationRecord, OrganizeItem,
    ProviderLyrics, ProviderName, QqMusicProvider, ReplayGainValues, ScoredCandidate,
    TagHealthCategory, Track, TrackMetadata, UnisonProvider,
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
  albums [query...]          List album groups with coverage/cover status
  artists [query...]         List artist groups with coverage counts
  identify <file...>         Suggest corrected tags (--apply writes them;
                             --acoustid = batch fingerprint identification)
  autotag <file|dir...>      Batch MusicBrainz auto-tag by current title/artist/
                             album (preview; --apply writes with a snapshot)
  filename-tags <file|dir...> Batch Filename → Tags converter (preview; --apply)
  rename <file|dir...>       Batch Tags → Filename with --template (preview;
                             --apply renames audio + .lrc, undoable)
  undo-rename                Restore the newest rename/organize manifest
  tags <file...>             Show audio tags, or edit them with --set/--cover
                             (--acoustid/--musicbrainz identify, --extract-lyrics/
                             --embed-lyrics/--remove-embedded-lyrics move lyrics
                             between tags and sidecar; multiple files = batch edit;
                             edits take an Undo Tags snapshot automatically)
  export-tags [--json] [--format csv|json] [--export <path>]
                             Dump every library track's full tags as CSV (or JSON)
  undo-tags                  Restore the newest tag snapshot (taken automatically
                             before tag changes here and in the GUI)
  fingerprints scan [file...]
                             Cache fpcalc fingerprints (no API key needed);
                             no files = whole library
  health [dir...]            Lyrics-health audit (--apply/--offset-only fix safe
                             issues; --approve <file...> marks lyrics as good)
  tag-health [dir...]        Tag & audio audit: missing/invalid tags, album
                             inconsistencies, covers, bitrates, loudness
                             (--apply applies safe local fixes with a snapshot)
  missing-tracks [dir...]    Album completeness: find release tracks missing from
                             each local album (MusicBrainz + fallback catalogs;
                             --album/--artist/--query filter; --export <path>
                             with --format csv|txt|html|json)
  autosync <audio-file>      Guided plain-lyrics timing transfer from a timed
                             reference (--reference <lrc> or best provider
                             candidate; --dry-run previews, --anchors fits tempo)
  history [list|restore <n>] Restore Center: tag snapshots, renames, lyrics
                             versions, newest first
  covers [list] <file>       Cover candidates (MusicBrainz/Discogs/folder);
                             covers apply <file> <n> | covers optimize <files...>
                             covers extract <file> [out] (default: cover.<ext> beside file)
                             covers fetch [dir|file...] batch-fetch missing album
                             covers across MusicBrainz/iTunes/Deezer (+configured
                             Spotify/Last.fm/Discogs); --album/--artist/--all
  release-tag <file...>      Match files to one MusicBrainz release (--release-id
                             or --artist/--album search; --apply writes)
  organize <root>            Move files into a folder template under <root>
                             (--template required; --apply moves, undoable)
  insights                   Listening insights from play history
  media-report [dir...]      Media-server readiness (Plex/Jellyfin/Navidrome):
                             tags, covers, synced lyrics, ReplayGain
  show <audio-file>          Print a track's current lyrics (sidecar or embedded;
                             --lang <code> also prints the aligned translation)
  write <audio-file>         Write lyrics from --lyrics-text/--lyrics-file/stdin
  offset <audio-file> <ms>   Shift lyric timing by ms (writes [offset:] tag;
                             --rewrite shifts timestamps in place instead)
  translate <file|dir...> [lang]
                             Auto-translate lyrics into <song>.trans.<lang>.lrc
                             (MyMemory; --lang/--album/--json; multiple files/dirs)
  favorite <file...>         Mark favorites (--unset removes)
  rating <file...> <0-5>     Set star ratings 0-5 (0 clears; or --rating <n>)
  delete-lyrics <file...>    Delete sidecar lyrics + embedded tag lyrics
  play <file|dir...>         Play audio in the terminal (--playlist <id|name>,
                             --queue, --shuffle, --repeat off|all|one, --volume,
                             --speed, --duration <secs>, --lyrics, --json)
  directories [list|add|remove] <dir...>
                             List/add/remove library folders in the database
  settings [show|get|set|verify]
                             View/change shared settings (secrets never printed);
                             verify checks configured album-source keys live
  cache [stats|prune-covers|clean]
                             Cover/waveform/lyrics-cache/backup stats and cleanup
  logs                       Tail app.log (--export <path> writes history+log export)
  update                     Check GitHub for a newer release (install via GUI)
  playlist <action>          list|create|create-from <name> [filters]|import|export|
                             show|add|remove|delete (.m3u)
  queue [list|add|remove|clear|pop]
                             Manual play queue (consumed by GUI/CLI playback)
  duplicates [--apply]       List duplicate groups (or move extras to _Duplicates)
  bundle export|import       Lyrics .tar bundle export/import (portable .lrc set)
  replaygain scan|show|write Measure loudness; write = also store track+album
                             ReplayGain gain/peak into the audio tags
  smart-playlists <action>   list|create|delete|show|tracks (auto-updating rules)
                             create <name> [genre=.. artist=.. decade=1990 bitrate=320
                             status=synced plays=0 favorites=1 lossless=1 word=1 rating=]
  backup [destination]       Consistent backup of library.sqlite3 (VACUUM INTO)
  restore <backup> --yes     Restore library.sqlite3 from a backup

OPTIONS:
  --mode <mode>      download selection (default: missing)
                       missing        tracks with no .lrc file
                       smart          missing + plain + suspicious
                       upgrade-plain  plain lyrics only, upgrade to synced
                       fix-suspicious suspicious lyrics only
                       replace-all    every track
                       word-sync      line/plain lyrics -> word-timed only
  --provider <name>  limit download/search to one provider (lrclib, musixmatch,
                     netease, megalobiz, genius, lrcmux, betterlyrics, amll,
                     unison, qqmusic) or 'all' (default)
  --workers <n>      provider parallelism per track (default 4, max 16)
  --limit <n>        max tracks/albums to process (find/download/missing-tracks;
                     0 = unlimited)
  --offset <n>       skip this many selected tracks first (download)
  --dry-run          report what a mutating command would do, write nothing
  --json             machine-readable output (per-track chatter suppressed)
  --format <fmt>     export format: csv|txt|html|json (missing-tracks/export-tags)
  --artist <name>    search: artist name (required); filters albums/missing-tracks/
                     covers fetch/release-tag/translate when used with those commands
  --title <name>     search: track title (required)
  --duration <secs>  search: expected duration; play: stop after this many seconds
  --text <kind>      search/show: none (default) | best | synced | plain
  --status <s>       find filter: missing|plain|synced|suspicious|favorite|
                     recent|duplicate|word-synced|line-synced|lossless|rated|
                     frequent|unplayed|all (default all)
  --query <text>     find/health/missing-tracks/translate text filter (or positional words)
  --album <name>     album filter (find/missing-tracks/covers fetch/translate)
  --playlist <ref>   find/play/playlist create-from: saved playlist id or name
  --rating <0-5>     rating command: star value to set (0 clears)
  --min-rating <0-5> find: minimum star rating
  --lang <code>      translate/show: translation language code (e.g. es, de)
  --offline          identify: filename/tags only, no LRCLib lookup
  --yes              restore: confirm replacing the current database
  --apply            identify/health/tags/autotag/filename-tags/rename/covers:
                     perform the write; fetch/apply write by default
  --unset            favorite: unset instead of set
  --approve          health: mark the given files' audit warnings as good
  --offset-only      health: only apply suggested timing-offset fixes
  --rewrite          offset: rewrite timestamps in the .lrc instead of adding
                     an [offset:] tag
  --rank <n>         apply: 1-based candidate rank within --provider (default 1)
  --lines <n>        logs: tail length (default 200)
  --export <path>    logs/missing-tracks/export-tags/media-report: write file
  --lyrics-text <s>  write: lyrics text directly
  --lyrics-file <p>  write: read lyrics from a text file (else stdin)
  --offset-ms <ms>   offset: shift amount (alternative to positional <ms>)
  --set <key=value>  tags: set a field (title, artist, album, album-artist,
                       composer, genre, year, track=7/12, disc=1/2, comment,
                       compilation=true, bpm=128, musical-key=8A, isrc=..,
                       label=..); empty value clears the field
  --template <t>     organize/rename: filename template, e.g.
                       '{album-artist}/{album}/{track} - {title}'
  --release-id <id>  release-tag: MusicBrainz release to match against
  --reference <path> autosync: timed .lrc reference file
  --anchors <list>   autosync: 'plainIndex:seconds,...' tempo-fit anchors
  --delay-ms <n>     missing-tracks/autotag: override request throttle (default
                     respects MusicBrainz's ~1 req/sec guidance)
  --cover <image>    tags: replace the embedded cover art with an image file
  --remove-cover     tags: remove the embedded cover art
  --remove-embedded-lyrics
                     tags: remove lyrics stored in the audio tags (snapshot first)
  --fetch-cover      tags: fetch front-cover art from MusicBrainz by artist+album
  --fetch-discogs-cover tags: fetch front-cover art from Discogs (needs token)
  --acoustid         tags/identify: AcoustID fingerprint lookup (identify caches
                     fingerprints and --apply writes matched tags)
  --rename-template <t> tags: rename the file (and its .lrc) from a template
                       like '{track} - {title}' using the final tags
  --all              covers fetch: include albums that already have a cover
  --no-cover         albums: only list albums without artwork
  --by-folder        status: per-folder coverage breakdown
  --dest <path>      duplicates/bundle: destination root
  --name <name>      playlist import: playlist name (default: file stem)
  --volume <0..1>    play: output volume (default from settings)
  --speed <0.5..2>   play: playback speed (default from settings)
  --shuffle          play: shuffle the queue
  --repeat <mode>    play: off|all|one (default from settings)
  --queue            play: play the manual play queue
  --lyrics           play: print active synced lyric lines while playing
  --no-record-play   play: do not record plays in library history
  --force            replaygain: re-measure tracks that already have loudness
  --genre <text>     find: genre substring filter
  --year <spec>      find: year filter (1999 | 1990-1999 | 1990s)
  --min-bitrate <k>  find: minimum bitrate in kbps
  --sort <field>     find: title|artist|album|duration|status|year|genre|bitrate|
                     size|plays|loudness|rating
  --desc             find: descending sort
  --help             show this text

EXAMPLES:
  synced-lyrics-cli download --mode missing ~/Music
  synced-lyrics-cli download --provider lrclib --workers 8 --json ~/Music
  synced-lyrics-cli fetch '~/Music/Artist/Album/01. Song.flac' --dry-run
  synced-lyrics-cli apply '~/Music/Artist/Album/01. Song.flac' --provider lrcmux
  synced-lyrics-cli favorite '~/Music/Artist/Album/01. Song.flac'
  synced-lyrics-cli rating '~/Music/Artist/Album/01. Song.flac' 5
  synced-lyrics-cli settings set lrclib.enabled false
  synced-lyrics-cli settings verify
  synced-lyrics-cli offset '~/Music/Artist/Album/01. Song.flac' -250
  synced-lyrics-cli offset '~/Music/Artist/Album/01. Song.flac' -250 --rewrite
  synced-lyrics-cli tags '~/Music/01. Song.mp3' --set track=1/12 --set album-artist='Nils Frahm'
  synced-lyrics-cli tags '~/Music/01. Song.mp3' --json
  synced-lyrics-cli tags ~/Music/Album/*.flac --set genre=Rock
  synced-lyrics-cli filename-tags ~/Music/Album --apply
  synced-lyrics-cli rename ~/Music/Album --template '{track} - {title}' --apply
  synced-lyrics-cli undo-rename
  synced-lyrics-cli autotag '~/Music/Album' --apply
  synced-lyrics-cli identify --acoustid --apply '~/Music/Album'
  synced-lyrics-cli missing-tracks --album 'Anxiety' --json
  synced-lyrics-cli missing-tracks ~/Music --export ~/missing.html --format html
  synced-lyrics-cli covers fetch ~/Music --album 'Anxiety' --dry-run
  synced-lyrics-cli health --approve '~/Music/Artist/Album/01. Song.flac'
  synced-lyrics-cli translate ~/Music/Album --lang es
  synced-lyrics-cli show '~/Music/Artist/Album/01. Song.flac' --lang es
  synced-lyrics-cli play '~/Music/Artist/Album/01. Song.flac' --lyrics
  synced-lyrics-cli play --playlist favourites --shuffle --repeat all
  synced-lyrics-cli cache stats
  synced-lyrics-cli cache clean
  synced-lyrics-cli playlist import ~/playlists/favs.m3u
  synced-lyrics-cli playlist export favourites ~/favs.m3u
  synced-lyrics-cli queue add '~/Music/Artist/Album/01. Song.flac'
  synced-lyrics-cli duplicates
  synced-lyrics-cli duplicates --apply
  synced-lyrics-cli bundle export ~/lyrics-bundle.tar
  synced-lyrics-cli status --by-folder /mnt/data/Music
  synced-lyrics-cli find --genre rock --year 1990s --sort plays --desc
  synced-lyrics-cli find --status rated --min-rating 4
  synced-lyrics-cli doctor --json
  synced-lyrics-cli search --artist \"Cold Hart\" --title Anxiety --text best
  synced-lyrics-cli find cold hart --status missing
  synced-lyrics-cli identify \"~/Music/song (1).mp3\"
  synced-lyrics-cli health --json ~/Music
  synced-lyrics-cli tag-health ~/Music --apply
  synced-lyrics-cli replaygain write ~/Music/Album/*.flac
  synced-lyrics-cli organize ~/Music --template '{album-artist}/{album}/{track} - {title}'
  synced-lyrics-cli organize ~/Music --template '{album-artist}/{album}/{track} - {title}' --apply
  synced-lyrics-cli history restore 1
  synced-lyrics-cli insights
  synced-lyrics-cli media-report --json ~/Music
  synced-lyrics-cli autosync '~/Music/song.flac' --dry-run
  synced-lyrics-cli playlist import ~/Music/spotify-playlist.csv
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
        "word-sync" | "upgrade-word-sync" | "word" => Some(DownloadMode::UpgradeWordSync),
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
    tag_sets: Vec<String>,
    cover_path: Option<String>,
    remove_cover: bool,
    fetch_cover: bool,
    fetch_discogs_cover: bool,
    acoustid_lookup: bool,
    musicbrainz_lookup: bool,
    extract_lyrics: bool,
    embed_lyrics: bool,
    rename_template: Option<String>,
    by_folder: bool,
    dest: Option<String>,
    playlist_name: Option<String>,
    force: bool,
    genre: Option<String>,
    year_spec: Option<String>,
    min_bitrate: Option<u32>,
    sort_field: Option<String>,
    desc: bool,
    template: Option<String>,
    release_id: Option<String>,
    album: Option<String>,
    reference: Option<String>,
    anchors: Option<String>,
    format: Option<String>,
    rating: Option<i32>,
    min_rating: Option<i32>,
    translation_lang: Option<String>,
    all: bool,
    rewrite: bool,
    remove_embedded_lyrics: bool,
    approve: bool,
    delay_ms: Option<u64>,
    volume: Option<f32>,
    speed: Option<f32>,
    shuffle: bool,
    repeat: Option<String>,
    play_queue: bool,
    no_record_play: bool,
    play_lyrics: bool,
    playlist_ref: Option<String>,
    no_cover: bool,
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
            tag_sets: Vec::new(),
            cover_path: None,
            remove_cover: false,
            fetch_cover: false,
            fetch_discogs_cover: false,
            acoustid_lookup: false,
            musicbrainz_lookup: false,
            extract_lyrics: false,
            embed_lyrics: false,
            rename_template: None,
            by_folder: false,
            dest: None,
            playlist_name: None,
            force: false,
            genre: None,
            year_spec: None,
            min_bitrate: None,
            sort_field: None,
            desc: false,
            template: None,
            release_id: None,
            album: None,
            reference: None,
            anchors: None,
            format: None,
            rating: None,
            min_rating: None,
            translation_lang: None,
            all: false,
            rewrite: false,
            remove_embedded_lyrics: false,
            approve: false,
            delay_ms: None,
            volume: None,
            speed: None,
            shuffle: false,
            repeat: None,
            play_queue: false,
            no_record_play: false,
            play_lyrics: false,
            playlist_ref: None,
            no_cover: false,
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
            "--by-folder" => cli.by_folder = true,
            "--force" => cli.force = true,
            "--desc" => cli.desc = true,
            "--all" => cli.all = true,
            "--rewrite" => cli.rewrite = true,
            "--remove-embedded-lyrics" => cli.remove_embedded_lyrics = true,
            "--approve" => cli.approve = true,
            "--shuffle" => cli.shuffle = true,
            "--queue" => cli.play_queue = true,
            "--no-record-play" => cli.no_record_play = true,
            "--lyrics" => cli.play_lyrics = true,
            "--no-cover" => cli.no_cover = true,
            "--format" => cli.format = Some(take_value("--format")?),
            "--lang" => cli.translation_lang = Some(take_value("--lang")?),
            "--repeat" => cli.repeat = Some(take_value("--repeat")?),
            "--playlist" => cli.playlist_ref = Some(take_value("--playlist")?),
            "--rating" => {
                let value = take_value("--rating")?;
                cli.rating = Some(
                    value
                        .trim()
                        .parse::<i32>()
                        .ok()
                        .filter(|n| (0..=5).contains(n))
                        .ok_or("--rating needs a number 0-5")?,
                );
            }
            "--min-rating" => {
                let value = take_value("--min-rating")?;
                cli.min_rating = Some(
                    value
                        .trim()
                        .parse::<i32>()
                        .ok()
                        .filter(|n| (0..=5).contains(n))
                        .ok_or("--min-rating needs a number 0-5")?,
                );
            }
            "--delay-ms" => {
                let value = take_value("--delay-ms")?;
                cli.delay_ms = Some(
                    value
                        .trim()
                        .parse::<u64>()
                        .map_err(|_| "--delay-ms needs a number of milliseconds")?,
                );
            }
            "--volume" => {
                let value = take_value("--volume")?;
                cli.volume = Some(
                    value
                        .trim()
                        .parse::<f32>()
                        .ok()
                        .filter(|n| (0.0..=2.0).contains(n))
                        .ok_or("--volume needs a number 0..2")?,
                );
            }
            "--speed" => {
                let value = take_value("--speed")?;
                cli.speed = Some(
                    value
                        .trim()
                        .parse::<f32>()
                        .ok()
                        .filter(|n| (0.5..=2.0).contains(n))
                        .ok_or("--speed needs a number 0.5..2")?,
                );
            }
            "--dest" => cli.dest = Some(take_value("--dest")?),
            "--template" => cli.template = Some(take_value("--template")?),
            "--release-id" => cli.release_id = Some(take_value("--release-id")?),
            "--album" => cli.album = Some(take_value("--album")?),
            "--reference" => cli.reference = Some(take_value("--reference")?),
            "--anchors" => cli.anchors = Some(take_value("--anchors")?),
            "--name" => cli.playlist_name = Some(take_value("--name")?),
            "--genre" => cli.genre = Some(take_value("--genre")?),
            "--year" => cli.year_spec = Some(take_value("--year")?),
            "--sort" => cli.sort_field = Some(take_value("--sort")?),
            "--min-bitrate" => {
                let value = take_value("--min-bitrate")?;
                cli.min_bitrate = Some(
                    value
                        .trim()
                        .parse::<u32>()
                        .map_err(|_| "--min-bitrate needs a number (kbps)")?,
                );
            }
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
            "--set" => cli.tag_sets.push(take_value("--set")?),
            "--cover" => cli.cover_path = Some(take_value("--cover")?),
            "--remove-cover" => cli.remove_cover = true,
            "--fetch-cover" => cli.fetch_cover = true,
            "--fetch-discogs-cover" => cli.fetch_discogs_cover = true,
            "--acoustid" => cli.acoustid_lookup = true,
            "--musicbrainz" => cli.musicbrainz_lookup = true,
            "--extract-lyrics" => cli.extract_lyrics = true,
            "--embed-lyrics" => cli.embed_lyrics = true,
            "--rename-template" => cli.rename_template = Some(take_value("--rename-template")?),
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
            other if other.starts_with("--set=") => {
                cli.tag_sets.push(other["--set=".len()..].to_string());
            }
            other if other.starts_with("--rename-template=") => {
                cli.rename_template = Some(other["--rename-template=".len()..].to_string());
            }
            other if other.starts_with("--template=") => {
                cli.template = Some(other["--template=".len()..].to_string());
            }
            other if other.starts_with("--release-id=") => {
                cli.release_id = Some(other["--release-id=".len()..].to_string());
            }
            other if other.starts_with("--album=") => {
                cli.album = Some(other["--album=".len()..].to_string());
            }
            other if other.starts_with("--reference=") => {
                cli.reference = Some(other["--reference=".len()..].to_string());
            }
            other if other.starts_with("--anchors=") => {
                cli.anchors = Some(other["--anchors=".len()..].to_string());
            }
            other if other.starts_with("--format=") => {
                cli.format = Some(other["--format=".len()..].to_string());
            }
            other if other.starts_with("--lang=") => {
                cli.translation_lang = Some(other["--lang=".len()..].to_string());
            }
            other if other.starts_with("--repeat=") => {
                cli.repeat = Some(other["--repeat=".len()..].to_string());
            }
            other if other.starts_with("--playlist=") => {
                cli.playlist_ref = Some(other["--playlist=".len()..].to_string());
            }
            other if other.starts_with("--rating=") => {
                let value = &other["--rating=".len()..];
                cli.rating = Some(
                    value
                        .trim()
                        .parse::<i32>()
                        .ok()
                        .filter(|n| (0..=5).contains(n))
                        .ok_or("--rating needs a number 0-5")?,
                );
            }
            other if other.starts_with("--min-rating=") => {
                let value = &other["--min-rating=".len()..];
                cli.min_rating = Some(
                    value
                        .trim()
                        .parse::<i32>()
                        .ok()
                        .filter(|n| (0..=5).contains(n))
                        .ok_or("--min-rating needs a number 0-5")?,
                );
            }
            other if other.starts_with("--delay-ms=") => {
                let value = &other["--delay-ms=".len()..];
                cli.delay_ms = Some(
                    value
                        .trim()
                        .parse::<u64>()
                        .map_err(|_| "--delay-ms needs a number of milliseconds")?,
                );
            }
            other if other.starts_with("--volume=") => {
                let value = &other["--volume=".len()..];
                cli.volume = Some(
                    value
                        .trim()
                        .parse::<f32>()
                        .ok()
                        .filter(|n| (0.0..=2.0).contains(n))
                        .ok_or("--volume needs a number 0..2")?,
                );
            }
            other if other.starts_with("--speed=") => {
                let value = &other["--speed=".len()..];
                cli.speed = Some(
                    value
                        .trim()
                        .parse::<f32>()
                        .ok()
                        .filter(|n| (0.5..=2.0).contains(n))
                        .ok_or("--speed needs a number 0.5..2")?,
                );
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
        | "find" | "identify" | "tags" | "health" | "show" | "write" | "offset" | "favorite"
        | "favourite" | "delete-lyrics" | "directories" | "settings" | "logs" | "update"
        | "playlist" | "queue" | "duplicates" | "bundle" | "replaygain" | "backup" | "restore"
        | "export-tags" | "undo-tags" | "smart-playlists" | "translate" | "fingerprints"
        | "tag-health" | "autosync" | "history" | "covers" | "release-tag" | "organize"
        | "insights" | "media-report" | "missing-tracks" | "autotag" | "filename-tags"
        | "rename" | "undo-rename" | "rating" | "cache" | "albums" | "artists" | "play" => {}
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
    // Tracks whose tag metadata was never captured (pre-metadata scans)
    // get probed on this pass so Genre/Year browse + smart playlists fill in.
    let backfill = db.paths_missing_tag_metadata().unwrap_or_default();
    let mut scanned: Vec<Track> = Vec::new();

    for dir in dirs {
        // Register the canonical path so the GUI library shows the same
        // folder the user pointed at (a bare "." would be meaningless).
        let absolute = dir.canonicalize().unwrap_or_else(|_| dir.clone());
        let root = absolute.to_string_lossy().to_string();
        db.add_directory(&root).map_err(|e| e.to_string())?;
        let result = lyrics_core::scan_directory_incremental_with_backfill(
            &absolute,
            Some(&existing),
            &backfill,
            |_, _| {},
        )
        .map_err(|e| format!("scan of {} failed: {e:?}", dir.display()))?;
        db.upsert_scan(&result.changed_tracks, &result.metadata)
            .map_err(|e| e.to_string())?;
        let present: std::collections::HashSet<String> = result
            .all_tracks
            .iter()
            .map(|t| t.audio_path.clone())
            .collect();
        let pruned = db
            .prune_missing_tracks_under(&absolute, &present)
            .map_err(|e| e.to_string())?;
        for track in &result.all_tracks {
            existing.insert(track.audio_path.clone(), track.clone());
        }
        if !quiet {
            println!(
                "scanned {:<40} {} track(s), {} changed, {} pruned",
                dir.display(),
                result.all_tracks.len(),
                result.changed_tracks.len(),
                pruned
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
    let version_source = source
        .map(|provider| provider.label().to_string())
        .unwrap_or_else(|| "manual".to_string());
    write_atomic_with_version(
        &dest,
        text,
        &version_source,
        settings.backup_lyrics_before_overwrite,
    )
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
        "acoustid_api_key_configured": !s.acoustid_api_key.trim().is_empty(),
        "discogs_token_configured": !s.discogs_token.trim().is_empty(),
        "lastfm_api_key_configured": !s.lastfm_api_key.trim().is_empty(),
        "spotify_client_id_configured": !s.spotify_client_id.trim().is_empty(),
        "spotify_client_secret_configured": !s.spotify_client_secret.trim().is_empty(),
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
        "replay_gain_enabled": s.replay_gain_enabled,
        "radio_mode": s.radio_mode,
        "show_translation": s.show_translation,
        "translation_lang": s.translation_lang,
        "measure_loudness_on_scan": s.measure_loudness_on_scan,
        "write_replaygain_tags": s.write_replaygain_tags,
        "watch_auto_lyrics": s.watch_auto_lyrics,
        "watch_auto_covers": s.watch_auto_covers,
        "watch_auto_loudness": s.watch_auto_loudness,
        "inbox_dir": s.inbox_dir,
        "tray_enabled": s.tray_enabled,
        "close_to_tray": s.close_to_tray,
        "minimize_to_tray": s.minimize_to_tray,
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
        "acoustid_api_key" | "acoustid.key" | "acoustid_api" => configured(&s.acoustid_api_key),
        "discogs_token" | "discogs.token" => configured(&s.discogs_token),
        "lastfm_api_key" | "lastfm.key" | "lastfm_api" => configured(&s.lastfm_api_key),
        "spotify_client_id" | "spotify.id" | "spotify.client_id" => {
            configured(&s.spotify_client_id)
        }
        "spotify_client_secret" | "spotify.secret" | "spotify.client_secret" => {
            configured(&s.spotify_client_secret)
        }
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
        "replay_gain_enabled" | "replaygain" | "replay_gain" => json!(s.replay_gain_enabled),
        "radio_mode" | "radio" => json!(s.radio_mode),
        "show_translation" => json!(s.show_translation),
        "translation_lang" | "translation.language" | "translation.lang" => {
            json!(s.translation_lang)
        }
        "tray_enabled" | "tray.enabled" => json!(s.tray_enabled),
        "close_to_tray" => json!(s.close_to_tray),
        "minimize_to_tray" => json!(s.minimize_to_tray),
        "measure_loudness_on_scan" | "measure_loudness.scan" => {
            json!(s.measure_loudness_on_scan)
        }
        "write_replaygain_tags" | "write_replaygain" => json!(s.write_replaygain_tags),
        "watch_auto_lyrics" | "watch.auto_lyrics" => json!(s.watch_auto_lyrics),
        "watch_auto_covers" | "watch.auto_covers" => json!(s.watch_auto_covers),
        "watch_auto_loudness" | "watch.auto_loudness" => json!(s.watch_auto_loudness),
        "inbox_dir" | "inbox" => json!(s.inbox_dir),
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
        "acoustid_api_key" | "acoustid.key" | "acoustid_api" => {
            s.acoustid_api_key = trimmed.to_string()
        }
        "discogs_token" | "discogs.token" => s.discogs_token = trimmed.to_string(),
        "lastfm_api_key" | "lastfm.key" | "lastfm_api" => s.lastfm_api_key = trimmed.to_string(),
        "spotify_client_id" | "spotify.id" | "spotify.client_id" => {
            s.spotify_client_id = trimmed.to_string()
        }
        "spotify_client_secret" | "spotify.secret" | "spotify.client_secret" => {
            s.spotify_client_secret = trimmed.to_string()
        }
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
        "replay_gain_enabled" | "replaygain" | "replay_gain" => {
            s.replay_gain_enabled = parse_bool_value(trimmed)?
        }
        "radio_mode" | "radio" => {
            s.radio_mode = parse_bool_value(trimmed)?;
        }
        "show_translation" => s.show_translation = parse_bool_value(trimmed)?,
        "translation_lang" | "translation.language" | "translation.lang" => {
            if trimmed.is_empty() {
                return Err("translation_lang cannot be empty".to_string());
            }
            s.translation_lang = trimmed.to_string();
        }
        "tray_enabled" | "tray.enabled" => s.tray_enabled = parse_bool_value(trimmed)?,
        "close_to_tray" => s.close_to_tray = parse_bool_value(trimmed)?,
        "minimize_to_tray" => s.minimize_to_tray = parse_bool_value(trimmed)?,
        "measure_loudness_on_scan" | "measure_loudness.scan" => {
            s.measure_loudness_on_scan = parse_bool_value(trimmed)?
        }
        "write_replaygain_tags" | "write_replaygain" => {
            s.write_replaygain_tags = parse_bool_value(trimmed)?
        }
        "watch_auto_lyrics" | "watch.auto_lyrics" => {
            s.watch_auto_lyrics = parse_bool_value(trimmed)?
        }
        "watch_auto_covers" | "watch.auto_covers" => {
            s.watch_auto_covers = parse_bool_value(trimmed)?
        }
        "watch_auto_loudness" | "watch.auto_loudness" => {
            s.watch_auto_loudness = parse_bool_value(trimmed)?
        }
        "inbox_dir" | "inbox" => s.inbox_dir = trimmed.to_string(),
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
        "verify" | "check" => {
            let credentials = AlbumSourceCredentials::from_settings(&settings);
            let checks = validate_album_source_credentials(&credentials);
            let active = lyrics_core::active_album_source_labels(&credentials);
            let all_ok = checks.iter().all(|check| check.ok);
            if cli.json {
                let rows: Vec<Value> = checks
                    .iter()
                    .map(|check| {
                        json!({"source": check.source, "ok": check.ok, "message": check.message})
                    })
                    .collect();
                println!(
                    "{}",
                    json!({"checks": rows, "all_ok": all_ok, "active_catalogs": active})
                );
            } else {
                if checks.is_empty() {
                    println!("no optional catalog keys configured — keyless catalogs active");
                }
                for check in &checks {
                    println!(
                        "{} {}: {}",
                        if check.ok { "✓" } else { "✗" },
                        check.source,
                        check.message
                    );
                }
                println!("active catalogs: {}", active.join(", "));
            }
            Ok(if all_ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        other => Err(format!(
            "unknown settings action '{other}' (show|get|set|verify)"
        )),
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
    let shifted = if cli.rewrite {
        lyrics_core::rewrite_timestamps_with_offset(&contents, ms as f64 / 1000.0)
    } else {
        apply_offset_tag(&contents, ms as f64 / 1000.0)
    };
    let dest = if sidecar.is_file() {
        sidecar.clone()
    } else {
        PathBuf::from(&track.audio_path).with_extension("lrc")
    };
    if cli.dry_run {
        if cli.json {
            println!(
                "{}",
                json!({"file": file, "dry_run": true, "shift_ms": ms, "rewrite": cli.rewrite, "would_write": dest.to_string_lossy()})
            );
        } else if cli.rewrite {
            println!("would rewrite timestamps by {ms}ms in {}", dest.display());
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
            json!({"file": file, "shift_ms": ms, "rewrite": cli.rewrite, "written": updated.lrc_path, "status": status_name(updated.status)})
        );
    } else if cli.rewrite {
        println!(
            "rewrote timestamps in {} by {ms}ms [{}]",
            updated.lrc_path,
            status_name(updated.status)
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

fn providers_report(settings: &AppSettings, as_json: bool, chosen: &HashMap<String, i64>) -> Value {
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
                "downloads_chosen": chosen.get(name.label()).copied().unwrap_or(0),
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
                "{:<14} {} limit {}/min · used today {} · remaining {} · chosen {}× · cooldown {}",
                row["provider"].as_str().unwrap_or(""),
                if enabled { "[on ]" } else { "[off]" },
                row["requests_per_minute"],
                row["daily_used"],
                row["minute_remaining"],
                row["downloads_chosen"],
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
    let chosen = db.provider_download_counts().unwrap_or_default();
    let providers = providers_report(&settings, true, &chosen);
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
        "discogs_token_configured": !settings.discogs_token.trim().is_empty(),
        "acoustid_key_configured": !settings.acoustid_api_key.trim().is_empty(),
        "lastfm_key_configured": !settings.lastfm_api_key.trim().is_empty(),
        "spotify_configured": !settings.spotify_client_id.trim().is_empty()
            && !settings.spotify_client_secret.trim().is_empty(),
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
            "Keys configured: musixmatch {} · genius {} · discogs {} · acoustid {} · lastfm {} · spotify {}",
            report["musixmatch_key_configured"],
            report["genius_token_configured"],
            report["discogs_token_configured"],
            report["acoustid_key_configured"],
            report["lastfm_key_configured"],
            report["spotify_configured"]
        );
        println!(
            "Logs:           app.log {} bytes · panic.log {} bytes",
            report["app_log_bytes"], report["panic_log_bytes"]
        );
        providers_report(&settings, false, &chosen);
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

fn parse_year_spec(spec: &str) -> Result<(i32, i32), String> {
    let trimmed = spec.trim();
    if let Some(decade) = trimmed.strip_suffix('s') {
        if decade.len() == 4 {
            if let Ok(start) = decade.parse::<i32>() {
                return Ok((start, start + 9));
            }
        }
    }
    if let Some((lo, hi)) = trimmed.split_once('-') {
        let lo: i32 = lo
            .trim()
            .parse()
            .map_err(|_| format!("invalid --year '{spec}'"))?;
        let hi: i32 = hi
            .trim()
            .parse()
            .map_err(|_| format!("invalid --year '{spec}'"))?;
        return Ok((lo.min(hi), lo.max(hi)));
    }
    let year: i32 = trimmed
        .parse()
        .map_err(|_| format!("invalid --year '{spec}' (try 1999, 1990-1999 or 1990s)"))?;
    Ok((year, year))
}

fn is_lossless_track(t: &Track, metadata: &HashMap<String, TrackMetadata>) -> bool {
    let lossless_ext = t.audio_path.rsplit('.').next().is_some_and(|ext| {
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "flac" | "wav" | "wave" | "ape" | "wv" | "aiff" | "aif" | "alac"
        )
    });
    lossless_ext
        || metadata
            .get(&t.audio_path)
            .and_then(|m| m.bitrate_kbps)
            .is_some_and(|kbps| kbps >= 800)
}

struct FindContext {
    tracks: Vec<Track>,
    metadata: HashMap<String, TrackMetadata>,
    play_counts: HashMap<String, i64>,
    ratings: HashMap<String, i32>,
    favorites: HashSet<String>,
}

fn fuzzy_token_matches(token: &str, hay: &str) -> bool {
    if hay.contains(token) {
        return true;
    }
    let chars: Vec<char> = token.chars().collect();
    if chars.len() >= 3 {
        let mut hay_chars = hay.chars();
        if chars.iter().all(|c| hay_chars.any(|h| h == *c)) {
            return true;
        }
    }
    if chars.len() >= 4 {
        if lyrics_core::matching::normalized_levenshtein(token, hay) >= 0.8 {
            return true;
        }
        if hay
            .split_whitespace()
            .any(|word| lyrics_core::matching::normalized_levenshtein(token, word) >= 0.8)
        {
            return true;
        }
    }
    false
}

fn find_query_matches(query: &str, hay: &str) -> bool {
    let needle = lyrics_core::matching::normalize_title(query);
    if needle.is_empty() {
        return true;
    }
    let hay = lyrics_core::matching::normalize_title(hay);
    if hay.contains(&needle) {
        return true;
    }
    needle
        .split_whitespace()
        .all(|token| fuzzy_token_matches(token, &hay))
}

fn collect_find_tracks(cli: &Cli, db: &LibraryDb, query_text: &str) -> Result<FindContext, String> {
    let mut tracks = db.tracks().unwrap_or_default();
    let metadata = db.track_metadata_map().unwrap_or_default();
    let play_counts = db.play_counts().unwrap_or_default();
    let ratings = db.ratings_map().unwrap_or_default();
    let favorites: HashSet<String> = db
        .favorite_paths()
        .unwrap_or_default()
        .into_iter()
        .collect();
    let has_word = |t: &Track| {
        metadata
            .get(&t.audio_path)
            .is_some_and(|m| m.has_word_timings)
    };
    match cli.status_filter.to_ascii_lowercase().as_str() {
        "all" | "" => {}
        "missing" => tracks.retain(|t| t.status == LyricsStatus::Missing),
        "plain" => tracks.retain(|t| t.status == LyricsStatus::Plain),
        "synced" => tracks.retain(|t| t.status == LyricsStatus::Synced),
        "suspicious" => tracks.retain(|t| t.status == LyricsStatus::Suspicious),
        "word-synced" | "word" => tracks.retain(|t| has_word(t)),
        "line-synced" => tracks.retain(|t| t.status == LyricsStatus::Synced && !has_word(t)),
        "lossless" => tracks.retain(|t| is_lossless_track(t, &metadata)),
        "frequent" => tracks.retain(|t| play_counts.get(&t.audio_path).copied().unwrap_or(0) >= 5),
        "unplayed" => tracks.retain(|t| play_counts.get(&t.audio_path).copied().unwrap_or(0) == 0),
        "favorite" | "favorites" => tracks.retain(|t| favorites.contains(&t.audio_path)),
        "rated" => tracks.retain(|t| ratings.get(&t.audio_path).copied().unwrap_or(0) > 0),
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
    if let Some(genre) = &cli.genre {
        let needle = lyrics_core::matching::normalize_title(genre);
        tracks.retain(|t| {
            metadata
                .get(&t.audio_path)
                .and_then(|m| m.genre.as_deref())
                .is_some_and(|g| lyrics_core::matching::normalize_title(g).contains(&needle))
        });
    }
    if let Some(spec) = &cli.year_spec {
        let (lo, hi) = parse_year_spec(spec)?;
        tracks.retain(|t| {
            metadata
                .get(&t.audio_path)
                .and_then(|m| m.year)
                .is_some_and(|year| (lo..=hi).contains(&year))
        });
    }
    if let Some(min_bitrate) = cli.min_bitrate {
        tracks.retain(|t| {
            metadata
                .get(&t.audio_path)
                .and_then(|m| m.bitrate_kbps)
                .is_some_and(|kbps| kbps >= min_bitrate)
        });
    }
    if let Some(min_rating) = cli.min_rating {
        tracks.retain(|t| ratings.get(&t.audio_path).copied().unwrap_or(0) >= min_rating);
    }
    if let Some(album) = &cli.album {
        let needle = lyrics_core::matching::normalize_title(album);
        if !needle.is_empty() {
            tracks.retain(|t| lyrics_core::matching::normalize_title(&t.album).contains(&needle));
        }
    }
    if let Some(artist) = &cli.artist {
        let needle = lyrics_core::matching::normalize_title(artist);
        if !needle.is_empty() {
            tracks.retain(|t| lyrics_core::matching::normalize_title(&t.artist).contains(&needle));
        }
    }
    if let Some(reference) = &cli.playlist_ref {
        let (id, _) = resolve_playlist(db, reference)?;
        let paths: HashSet<String> = db
            .playlist_tracks(id)
            .map_err(|e| e.to_string())?
            .into_iter()
            .collect();
        tracks.retain(|t| paths.contains(&t.audio_path));
    }
    if !query_text.trim().is_empty() {
        tracks.retain(|t| {
            let genre = metadata
                .get(&t.audio_path)
                .and_then(|m| m.genre.as_deref())
                .unwrap_or("");
            let hay = format!(
                "{} {} {} {} {}",
                t.artist, t.title, t.album, genre, t.audio_path
            );
            find_query_matches(query_text, &hay)
        });
    }
    if let Some(field) = &cli.sort_field {
        let meta = |t: &Track| metadata.get(&t.audio_path);
        match field.to_ascii_lowercase().as_str() {
            "title" => tracks.sort_by(|a, b| a.title.cmp(&b.title)),
            "artist" => tracks.sort_by(|a, b| a.artist.cmp(&b.artist)),
            "album" => tracks.sort_by(|a, b| a.album.cmp(&b.album)),
            "duration" => tracks.sort_by(|a, b| {
                a.duration_seconds
                    .unwrap_or(0.0)
                    .partial_cmp(&b.duration_seconds.unwrap_or(0.0))
                    .unwrap_or(std::cmp::Ordering::Equal)
            }),
            "status" => tracks.sort_by_key(|t| status_name(t.status)),
            "year" => tracks.sort_by_key(|t| meta(t).and_then(|m| m.year).unwrap_or(0)),
            "genre" => tracks.sort_by(|a, b| {
                meta(a)
                    .and_then(|m| m.genre.as_deref())
                    .unwrap_or("")
                    .cmp(meta(b).and_then(|m| m.genre.as_deref()).unwrap_or(""))
            }),
            "bitrate" => tracks.sort_by_key(|t| meta(t).and_then(|m| m.bitrate_kbps).unwrap_or(0)),
            "size" => tracks.sort_by_key(|t| meta(t).and_then(|m| m.file_size_bytes).unwrap_or(0)),
            "plays" => {
                tracks.sort_by_key(|t| play_counts.get(&t.audio_path).copied().unwrap_or(0))
            }
            "rating" => {
                tracks.sort_by_key(|t| ratings.get(&t.audio_path).copied().unwrap_or(0))
            }
            "loudness" => tracks.sort_by(|a, b| {
                meta(a)
                    .and_then(|m| m.loudness_lufs)
                    .unwrap_or(f64::NEG_INFINITY)
                    .partial_cmp(
                        &meta(b)
                            .and_then(|m| m.loudness_lufs)
                            .unwrap_or(f64::NEG_INFINITY),
                    )
                    .unwrap_or(std::cmp::Ordering::Equal)
            }),
            other => {
                return Err(format!(
                    "unknown --sort '{other}' (title|artist|album|duration|status|year|genre|bitrate|size|plays|loudness|rating)"
                ))
            }
        }
        if cli.desc {
            tracks.reverse();
        }
    } else if cli.desc {
        tracks.reverse();
    }
    if cli.limit > 0 {
        tracks.truncate(cli.limit);
    }
    Ok(FindContext {
        tracks,
        metadata,
        play_counts,
        ratings,
        favorites,
    })
}

fn run_find(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let query_text = cli
        .query
        .clone()
        .unwrap_or_else(|| cli.positionals.join(" "));
    let context = collect_find_tracks(cli, db, &query_text)?;
    let tracks = &context.tracks;
    if cli.json {
        let rows: Vec<Value> = tracks
            .iter()
            .map(|t| {
                let meta = context.metadata.get(&t.audio_path);
                json!({
                    "artist": t.artist, "title": t.title, "album": t.album,
                    "status": status_name(t.status),
                    "duration_seconds": t.duration_seconds,
                    "genre": meta.and_then(|m| m.genre.clone()),
                    "year": meta.and_then(|m| m.year),
                    "bitrate_kbps": meta.and_then(|m| m.bitrate_kbps),
                    "file_size_bytes": meta.and_then(|m| m.file_size_bytes),
                    "has_word_timings": meta.is_some_and(|m| m.has_word_timings),
                    "plays": context.play_counts.get(&t.audio_path).copied().unwrap_or(0),
                    "rating": context.ratings.get(&t.audio_path).copied().unwrap_or(0),
                    "favorite": context.favorites.contains(&t.audio_path),
                    "loudness_lufs": meta.and_then(|m| m.loudness_lufs),
                    "audio_path": t.audio_path, "lrc_path": t.lrc_path,
                })
            })
            .collect();
        println!("{}", json!({"tracks": rows, "count": rows.len()}));
    } else {
        for t in tracks {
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

fn expand_identify_paths(inputs: &[String]) -> Result<Vec<PathBuf>, String> {
    let mut files: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for input in inputs {
        let path = PathBuf::from(input);
        if path.is_dir() {
            let start = files.len();
            lyrics_core::collect_audio_paths(&path, &mut files)
                .map_err(|error| format!("could not read {}: {error:?}", path.display()))?;
            files[start..].sort();
        } else if path.is_file() {
            files.push(path);
        } else {
            return Err(format!("audio file or folder not found: {input}"));
        }
    }
    let mut unique: Vec<PathBuf> = Vec::new();
    for file in files {
        let key = file
            .canonicalize()
            .unwrap_or_else(|_| file.clone())
            .to_string_lossy()
            .into_owned();
        if seen.insert(key) {
            unique.push(file);
        }
    }
    if unique.is_empty() {
        return Err("no audio files found".to_string());
    }
    Ok(unique)
}

fn run_identify_acoustid(
    cli: &Cli,
    files: &[PathBuf],
    settings: &AppSettings,
) -> Result<ExitCode, String> {
    let api_key = settings.acoustid_api_key.trim();
    if api_key.is_empty() {
        return Err(
            "AcoustID lookup needs an API key — add one in Settings (free at acoustid.org)."
                .to_string(),
        );
    }
    let db = open_database()?;
    let mut pending: Vec<(String, lyrics_core::AcoustIdMatch)> = Vec::new();
    let mut unmatched = 0usize;
    let mut failures = 0usize;
    let mut rows: Vec<Value> = Vec::new();
    for path in files {
        let file_string = path.to_string_lossy().into_owned();
        let track = resolve_track(&db, &file_string).ok();
        let audio_path = track
            .as_ref()
            .map(|track| PathBuf::from(&track.audio_path))
            .unwrap_or_else(|| path.clone());
        let audio_string = audio_path.to_string_lossy().into_owned();
        match lookup_acoustid(&audio_path, api_key) {
            Ok(Some(found)) => {
                let _ = db.upsert_fingerprint(&FingerprintRecord {
                    audio_path: audio_string.clone(),
                    fingerprint: found.fingerprint.clone(),
                    duration_secs: found.duration_secs,
                    acoustid_id: found.acoustid_id.clone(),
                    recording_id: found.recording_id.clone(),
                    match_title: found.title.clone(),
                    match_artist: found.artist.clone(),
                    score: found.score,
                    checked_at: timestamp_secs() as i64,
                });
                let differs = track.as_ref().is_some_and(|track| {
                    lyrics_core::matching::normalize_title(&found.title)
                        != lyrics_core::matching::normalize_title(&track.title)
                        || (!found.artist.trim().is_empty()
                            && lyrics_core::matching::normalize_title(&found.artist)
                                != lyrics_core::matching::normalize_title(&track.artist))
                });
                rows.push(json!({
                    "file": audio_string,
                    "matched": true,
                    "score": found.score,
                    "title": found.title,
                    "artist": found.artist,
                    "album": found.album,
                    "year": found.year,
                    "track_number": found.track_number,
                    "track_total": found.track_total,
                    "recording_id": found.recording_id,
                    "release_id": found.release_id,
                    "artist_id": found.artist_id,
                    "acoustid_id": found.acoustid_id,
                    "fingerprint": found.fingerprint,
                    "duration_secs": found.duration_secs,
                    "differs": differs,
                }));
                pending.push((audio_string, found));
            }
            Ok(None) => {
                unmatched += 1;
                if let Ok((fingerprint, duration)) = fingerprint_with_fpcalc(&audio_path) {
                    let _ = db.upsert_fingerprint(&FingerprintRecord {
                        audio_path: audio_string.clone(),
                        fingerprint,
                        duration_secs: duration,
                        acoustid_id: String::new(),
                        recording_id: String::new(),
                        match_title: String::new(),
                        match_artist: String::new(),
                        score: 0.0,
                        checked_at: timestamp_secs() as i64,
                    });
                }
                rows.push(json!({"file": audio_string, "matched": false}));
            }
            Err(error) => {
                if error.contains("fpcalc") || error.contains("API key") {
                    return Err(error);
                }
                failures += 1;
                eprintln!("{audio_string}: {error}");
                rows.push(json!({"file": audio_string, "matched": false, "error": error}));
            }
        }
    }
    if !cli.apply || cli.dry_run {
        if cli.json {
            println!(
                "{}",
                json!({
                    "dry_run": cli.dry_run,
                    "matched": pending.len(),
                    "unmatched": unmatched,
                    "failed": failures,
                    "results": rows,
                })
            );
        } else {
            for row in &rows {
                if row["matched"].as_bool().unwrap_or(false) {
                    println!(
                        "{}: {} — {} ({}%){}",
                        row["file"].as_str().unwrap_or(""),
                        row["artist"].as_str().unwrap_or(""),
                        row["title"].as_str().unwrap_or(""),
                        (row["score"].as_f64().unwrap_or(0.0) * 100.0).round() as i32,
                        if row["differs"].as_bool().unwrap_or(false) {
                            "  ⚠ tags differ"
                        } else {
                            ""
                        }
                    );
                }
            }
            println!(
                "AcoustID identified {} of {} track(s) ({unmatched} unmatched, {failures} failed){}",
                pending.len(),
                files.len(),
                if cli.apply {
                    " (dry run)"
                } else {
                    " — apply with --apply"
                }
            );
        }
        return Ok(if failures > 0 {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        });
    }
    if pending.is_empty() {
        if cli.json {
            println!(
                "{}",
                json!({
                    "applied": 0,
                    "failed": 0,
                    "matched": 0,
                    "unmatched": unmatched,
                    "results": rows,
                })
            );
        } else {
            println!(
                "AcoustID identified none of the {} track(s) ({unmatched} unmatched, {failures} failed)",
                files.len()
            );
        }
        return Ok(if failures > 0 {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        });
    }
    let paths: Vec<String> = pending.iter().map(|(path, _)| path.clone()).collect();
    let snapshot = cli_snapshot("acoustid-identify", &paths)?;
    let undo_ref = snapshot_ref(&snapshot);
    let mut applied = 0usize;
    let mut apply_failed = 0usize;
    let mut apply_rows: Vec<Value> = Vec::new();
    for (path, found) in &pending {
        let result = (|| -> Result<(), String> {
            let mut tags = read_tags(path).map_err(|error| error.to_string())?;
            if !found.title.is_empty() {
                tags.title = found.title.clone();
            }
            if !found.artist.is_empty() {
                tags.artist = found.artist.clone();
            }
            if !found.album.is_empty() {
                tags.album = found.album.clone();
            }
            if found.year.is_some() {
                tags.year = found.year;
            }
            if found.track_number.is_some() {
                tags.track_number = found.track_number;
            }
            if found.track_total.is_some() {
                tags.track_total = found.track_total;
            }
            let track_id = if !found.recording_id.is_empty() {
                found.recording_id.clone()
            } else {
                found.track_id.clone()
            };
            if !track_id.is_empty() {
                tags.musicbrainz_track_id = track_id;
            }
            if !found.release_id.is_empty() {
                tags.musicbrainz_release_id = found.release_id.clone();
            }
            if !found.artist_id.is_empty() {
                tags.musicbrainz_artist_id = found.artist_id.clone();
            }
            if !found.acoustid_id.is_empty() {
                tags.acoustid_id = found.acoustid_id.clone();
            }
            write_tags(Path::new(path), &tags, &CoverAction::Keep)
                .map_err(|error| error.to_string())?;
            let _ = rescan_and_upsert(&db, path);
            persist_tag_write(
                &db,
                path,
                Path::new(path),
                &tags,
                "acoustid-identify",
                &format!(
                    "AcoustID: {} — {} ({}%)",
                    found.artist,
                    found.title,
                    (found.score * 100.0).round() as i32
                ),
                undo_ref.as_deref(),
            );
            Ok(())
        })();
        match result {
            Ok(()) => {
                applied += 1;
                apply_rows.push(json!({"path": path, "applied": true}));
            }
            Err(error) => {
                apply_failed += 1;
                eprintln!("{path}: {error}");
                apply_rows.push(json!({"path": path, "applied": false, "error": error}));
            }
        }
    }
    if cli.json {
        println!(
            "{}",
            json!({
                "applied": applied,
                "failed": apply_failed,
                "matched": pending.len(),
                "unmatched": unmatched,
                "undo_snapshot": snapshot.as_ref().map(|path| path.to_string_lossy().into_owned()),
                "results": rows,
                "applied_results": apply_rows,
            })
        );
    } else {
        println!(
            "applied AcoustID tags to {applied} track(s), {apply_failed} failed{}",
            undo_ref
                .as_ref()
                .map(|r| format!(" (undo snapshot {r})"))
                .unwrap_or_default()
        );
    }
    Ok(if apply_failed > 0 || failures > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn run_identify(cli: &Cli) -> Result<ExitCode, String> {
    if cli.positionals.is_empty() {
        return Err("identify needs at least one audio file or folder".to_string());
    }
    let files = expand_identify_paths(&cli.positionals)?;
    let settings = load_settings().unwrap_or_default();
    if cli.acoustid_lookup {
        return run_identify_acoustid(cli, &files, &settings);
    }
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
    for path in &files {
        let file = path.to_string_lossy().into_owned();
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
                    let canonical = path
                        .canonicalize()
                        .unwrap_or_else(|_| path.clone())
                        .to_string_lossy()
                        .into_owned();
                    let snapshot = cli_snapshot("identify", &[canonical]).ok().flatten();
                    let undo_ref = snapshot_ref(&snapshot);
                    match apply_tag_suggestion(path, &suggestion) {
                        Ok(()) => {
                            applied = true;
                            if let Some(db) = &db_for_apply {
                                let _ = rescan_and_upsert(db, &track.audio_path);
                                let _ = db.add_history_detailed(
                                    &track.audio_path,
                                    "identify",
                                    None,
                                    &format!(
                                        "{} — {} -> {} — {} ({}, {:.0}%)",
                                        suggestion.current_artist,
                                        suggestion.current_title,
                                        suggestion.suggested_artist,
                                        suggestion.suggested_title,
                                        suggestion.source,
                                        suggestion.confidence * 100.0
                                    ),
                                    None,
                                    undo_ref.as_deref(),
                                );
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
    if cli.approve {
        if cli.positionals.is_empty() {
            return Err("health --approve needs at least one audio file".to_string());
        }
        let mut failures = 0usize;
        let mut approved = 0usize;
        let mut rows: Vec<Value> = Vec::new();
        for file in &cli.positionals {
            match resolve_track(db, file) {
                Ok(track) => {
                    if cli.dry_run {
                        rows.push(json!({
                            "file": file,
                            "audio_path": track.audio_path,
                            "approved": false,
                            "dry_run": true,
                        }));
                        if !cli.json {
                            println!(
                                "would mark lyrics as good: {} — {}",
                                track.artist, track.title
                            );
                        }
                        continue;
                    }
                    let _ = db.upsert_tracks(std::slice::from_ref(&track));
                    match db.approve_track_audit(&track.audio_path) {
                        Ok(()) => {
                            approved += 1;
                            let _ = db.add_history(
                                &track.audio_path,
                                "approve",
                                None,
                                "Marked lyrics as good",
                            );
                            rows.push(json!({
                                "file": file,
                                "audio_path": track.audio_path,
                                "approved": true,
                            }));
                            if !cli.json {
                                println!(
                                    "marked lyrics as good: {} — {}",
                                    track.artist, track.title
                                );
                            }
                        }
                        Err(error) => {
                            failures += 1;
                            eprintln!("{file}: {error}");
                            rows.push(json!({
                                "file": file,
                                "audio_path": track.audio_path,
                                "approved": false,
                                "error": error.to_string(),
                            }));
                        }
                    }
                }
                Err(error) => {
                    failures += 1;
                    eprintln!("{file}: {error}");
                    rows.push(json!({"file": file, "approved": false, "error": error}));
                }
            }
        }
        if cli.json {
            println!(
                "{}",
                json!({
                    "dry_run": cli.dry_run,
                    "approved": approved,
                    "failed": failures,
                    "results": rows,
                })
            );
        }
        return Ok(if failures > 0 {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        });
    }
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

fn format_lrc_timestamp(seconds: f64) -> String {
    let total_cs = (seconds.max(0.0) * 100.0).round() as u64;
    let minutes = total_cs / 6000;
    let secs = (total_cs % 6000) / 100;
    let cs = total_cs % 100;
    format!("[{minutes:02}:{secs:02}.{cs:02}]")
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
    let lang = cli.translation_lang.clone();
    match (&text, cli.text_kind.as_str()) {
        (Some(contents), _) => {
            let translation = match &lang {
                Some(lang) => {
                    let lines = lyrics_core::load_translation_lines_for_lang(
                        Path::new(&track.audio_path),
                        lang,
                    );
                    if lines.is_empty() {
                        return Err(format!(
                            "no '{lang}' translation found for {file} (translate it first)"
                        ));
                    }
                    Some(lines)
                }
                None => None,
            };
            if cli.json {
                let mut object = serde_json::Map::new();
                object.insert("artist".to_string(), json!(track.artist));
                object.insert("title".to_string(), json!(track.title));
                object.insert("status".to_string(), json!(status_name(track.status)));
                object.insert("lrc_path".to_string(), json!(track.lrc_path));
                object.insert("text".to_string(), json!(contents));
                if let (Some(lang), Some(translation)) = (&lang, &translation) {
                    let parsed = lyrics_core::parse_lines(contents);
                    let aligned = if parsed.is_empty() {
                        let originals: Vec<lyrics_core::LrcLine> =
                            lyrics_core::plain_lines_from_text(contents)
                                .into_iter()
                                .map(|text| lyrics_core::LrcLine {
                                    timestamp_seconds: 0.0,
                                    text,
                                    words: Vec::new(),
                                })
                                .collect();
                        lyrics_core::align_translations(&originals, translation)
                    } else {
                        lyrics_core::align_translations(&parsed, translation)
                    };
                    object.insert("translation_lang".to_string(), json!(lang));
                    object.insert("translation".to_string(), json!(aligned));
                }
                println!("{}", Value::Object(object));
            } else if let (Some(_lang), Some(translation)) = (&lang, &translation) {
                let parsed = lyrics_core::parse_lines(contents);
                if parsed.is_empty() {
                    let originals = lyrics_core::plain_lines_from_text(contents);
                    let aligned = {
                        let original_lines: Vec<lyrics_core::LrcLine> = originals
                            .iter()
                            .map(|text| lyrics_core::LrcLine {
                                timestamp_seconds: 0.0,
                                text: text.clone(),
                                words: Vec::new(),
                            })
                            .collect();
                        lyrics_core::align_translations(&original_lines, translation)
                    };
                    for (index, original) in originals.iter().enumerate() {
                        println!("{original}");
                        if let Some(translated) = aligned.get(index) {
                            if !translated.trim().is_empty() {
                                println!("    {translated}");
                            }
                        }
                    }
                } else {
                    let aligned = lyrics_core::align_translations(&parsed, translation);
                    for (index, line) in parsed.iter().enumerate() {
                        println!(
                            "{} {}",
                            format_lrc_timestamp(line.timestamp_seconds),
                            line.text
                        );
                        if let Some(translated) = aligned.get(index) {
                            if !translated.trim().is_empty() {
                                println!("    {translated}");
                            }
                        }
                    }
                }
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

fn persist_tag_write(
    db: &LibraryDb,
    source: &str,
    path: &Path,
    tags: &AudioTags,
    action: &str,
    details: &str,
    undo_ref: Option<&str>,
) {
    let canonical = path
        .canonicalize()
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned();
    let Some(mut track) = db
        .track(&canonical)
        .ok()
        .flatten()
        .or_else(|| db.track(source).ok().flatten())
    else {
        let _ = db.add_history_detailed(&canonical, action, None, details, None, undo_ref);
        return;
    };
    if !tags.title.trim().is_empty() {
        track.title = tags.title.trim().to_string();
    }
    if !tags.artist.trim().is_empty() {
        track.artist = tags.artist.trim().to_string();
    }
    if !tags.album.trim().is_empty() {
        track.album = tags.album.trim().to_string();
    }
    track.mtime = std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|age| age.as_secs_f64());
    let _ = db.upsert_tracks(std::slice::from_ref(&track));
    let mut metadata = db
        .track_metadata_map()
        .ok()
        .and_then(|mut map| map.remove(&track.audio_path))
        .unwrap_or_default();
    metadata.audio_path = track.audio_path.clone();
    let genre = (!tags.genre.trim().is_empty()).then(|| tags.genre.trim().to_string());
    let year = tags.year.map(|year| year as i32);
    metadata.genre = genre.clone();
    metadata.year = year;
    metadata.file_size_bytes = std::fs::metadata(path).map(|m| m.len()).ok();
    let _ = db.upsert_track_metadata(&[TrackMetadata {
        has_word_timings: metadata.has_word_timings,
        loudness_lufs: metadata.loudness_lufs,
        ..metadata
    }]);
    let _ = db.set_track_genre_year(&track.audio_path, genre.as_deref(), year);
    let _ = db.add_history_detailed(&track.audio_path, action, None, details, None, undo_ref);
}

struct TagsFileResult {
    source: String,
    final_path: String,
    renamed: bool,
    tags: AudioTags,
    notices: Vec<String>,
    changed: bool,
    rename_pair: Option<(String, String)>,
}

fn process_tags_target(
    cli: &Cli,
    db: &LibraryDb,
    source: &str,
    undo_ref: Option<&str>,
    settings: &AppSettings,
) -> Result<TagsFileResult, String> {
    let path = PathBuf::from(source);
    let mut tags = read_tags(&path).map_err(|error| error.to_string())?;
    for assignment in &cli.tag_sets {
        apply_tag_patch(&mut tags, assignment)?;
    }

    let mut lookup_applied = false;
    if cli.musicbrainz_lookup {
        let found = lookup_musicbrainz_match(&tags.artist, &tags.title, &tags.album)?;
        let Some(found) = found else {
            return Err(format!(
                "no MusicBrainz recording matched '{} — {}'",
                tags.artist, tags.title
            ));
        };
        if !found.title.is_empty() {
            tags.title = found.title;
        }
        if !found.artist.is_empty() {
            tags.artist = found.artist;
        }
        if !found.album.is_empty() {
            tags.album = found.album;
        }
        if !found.album_artist.is_empty() {
            tags.album_artist = found.album_artist;
        }
        if found.year.is_some() {
            tags.year = found.year;
        }
        if found.track_number.is_some() {
            tags.track_number = found.track_number;
        }
        if found.track_total.is_some() {
            tags.track_total = found.track_total;
        }
        if !found.recording_id.is_empty() {
            tags.musicbrainz_track_id = found.recording_id;
        }
        if !found.track_id.is_empty() && tags.musicbrainz_track_id.is_empty() {
            tags.musicbrainz_track_id = found.track_id;
        }
        if !found.release_id.is_empty() {
            tags.musicbrainz_release_id = found.release_id;
        }
        if !found.artist_id.is_empty() {
            tags.musicbrainz_artist_id = found.artist_id;
        }
        if !found.album_artist_id.is_empty() {
            tags.musicbrainz_album_artist_id = found.album_artist_id;
        }
        lookup_applied = true;
    }
    if cli.acoustid_lookup {
        let found = lookup_acoustid(&path, &settings.acoustid_api_key)?;
        let Some(found) = found else {
            return Err("AcoustID did not confidently identify this recording".to_string());
        };
        if !found.title.is_empty() {
            tags.title = found.title;
        }
        if !found.artist.is_empty() {
            tags.artist = found.artist;
        }
        if !found.album.is_empty() {
            tags.album = found.album;
        }
        if found.year.is_some() {
            tags.year = found.year;
        }
        if found.track_number.is_some() {
            tags.track_number = found.track_number;
        }
        if found.track_total.is_some() {
            tags.track_total = found.track_total;
        }
        if !found.recording_id.is_empty() {
            tags.musicbrainz_track_id = found.recording_id;
        }
        if !found.track_id.is_empty() && tags.musicbrainz_track_id.is_empty() {
            tags.musicbrainz_track_id = found.track_id;
        }
        if !found.release_id.is_empty() {
            tags.musicbrainz_release_id = found.release_id;
        }
        if !found.artist_id.is_empty() {
            tags.musicbrainz_artist_id = found.artist_id;
        }
        if !found.acoustid_id.is_empty() {
            tags.acoustid_id = found.acoustid_id;
        }
        lookup_applied = true;
    }

    let mut notices: Vec<String> = Vec::new();
    let mut changed = false;
    if cli.extract_lyrics {
        if cli.dry_run {
            notices.push("would extract embedded lyrics".to_string());
        } else {
            let sidecar = extract_embedded_lyrics_to_sidecar(&path)?;
            notices.push(format!(
                "Extracted embedded lyrics to {}",
                sidecar.display()
            ));
            changed = true;
        }
    }
    if cli.embed_lyrics {
        if cli.dry_run {
            notices.push("would embed sidecar lyrics".to_string());
        } else {
            embed_sidecar_lyrics(&path)?;
            notices.push(format!("Embedded sidecar lyrics into {}", path.display()));
            changed = true;
        }
    }
    let had_embedded_lyrics = cli.remove_embedded_lyrics && embedded_lyrics(&path).is_some();
    if cli.remove_embedded_lyrics {
        if !had_embedded_lyrics {
            notices.push("No embedded lyrics to remove".to_string());
        } else if cli.dry_run {
            notices.push("would remove embedded lyrics".to_string());
        } else {
            clear_embedded_lyrics(&path).map_err(|error| error.to_string())?;
            notices.push(format!("Removed embedded lyrics from {}", path.display()));
            changed = true;
        }
    }

    let cover = if cli.fetch_discogs_cover {
        match fetch_discogs_cover_art(&tags.artist, &tags.album, &settings.discogs_token)? {
            Some(found) => {
                if !found.artist.is_empty() {
                    tags.artist = found.artist;
                }
                if !found.album.is_empty() {
                    tags.album = found.album;
                }
                if found.year.is_some() {
                    tags.year = found.year;
                }
                CoverAction::Replace {
                    data: found.cover_bytes,
                }
            }
            None => {
                return Err(format!(
                    "no cover art found for '{} — {}' on Discogs",
                    tags.artist, tags.album
                ));
            }
        }
    } else if cli.fetch_cover {
        match fetch_cover_art(&tags.artist, &tags.album)? {
            Some(data) => CoverAction::Replace { data },
            None => {
                return Err(format!(
                    "no cover art found for '{} — {}' on MusicBrainz",
                    tags.artist, tags.album
                ));
            }
        }
    } else if cli.remove_cover {
        CoverAction::Remove
    } else if let Some(cover_path) = &cli.cover_path {
        CoverAction::Replace {
            data: read_cover_image(Path::new(cover_path))?,
        }
    } else {
        CoverAction::Keep
    };
    let edits = !cli.tag_sets.is_empty() || lookup_applied || cover != CoverAction::Keep;
    let mut details: Vec<String> = Vec::new();
    if !cli.tag_sets.is_empty() {
        details.push(format!("set {}", cli.tag_sets.join(", ")));
    }
    if lookup_applied {
        details.push("identifier lookup".to_string());
    }
    if cover != CoverAction::Keep {
        details.push("cover".to_string());
    }
    if had_embedded_lyrics && !cli.dry_run {
        details.push("removed embedded lyrics".to_string());
    }
    let details = if details.is_empty() {
        "Updated audio tags".to_string()
    } else {
        details.join("; ")
    };

    let old_canonical = path
        .canonicalize()
        .unwrap_or_else(|_| path.clone())
        .to_string_lossy()
        .into_owned();

    if edits {
        if cli.dry_run {
            notices.push("would write tag changes".to_string());
        } else {
            write_tags(&path, &tags, &cover).map_err(|error| error.to_string())?;
            persist_tag_write(db, source, &path, &tags, "edit-tags", &details, undo_ref);
            tags = read_tags(&path).map_err(|error| error.to_string())?;
            changed = true;
        }
    } else if changed && !cli.dry_run {
        persist_tag_write(db, source, &path, &tags, "edit-tags", &details, undo_ref);
    }

    let mut final_path = path.clone();
    let mut renamed = false;
    let mut rename_pair: Option<(String, String)> = None;
    if let Some(template) = &cli.rename_template {
        let stem = render_filename_template(template, &tags)?;
        let trimmed = stem.trim().trim_end_matches(['.', ' ']).trim();
        if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
            return Err("the new file name is empty".to_string());
        }
        if trimmed.contains('/') || trimmed.contains('\\') {
            return Err("the new file name must not contain path separators".to_string());
        }
        let new_name = match path.extension() {
            Some(extension) => format!("{trimmed}.{}", extension.to_string_lossy()),
            None => trimmed.to_string(),
        };
        let target = path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(&new_name);
        if cli.dry_run {
            if target != path {
                notices.push(format!("would rename to {}", target.display()));
            }
        } else {
            let new_path = rename_audio_file(&path, &stem)?;
            if new_path != path {
                if let Some(track) = db
                    .track(&old_canonical)
                    .ok()
                    .flatten()
                    .or_else(|| db.track(source).ok().flatten())
                {
                    let new_lrc = new_path.with_extension("lrc");
                    let _ = db.rename_track_path(
                        &track.audio_path,
                        &new_path.to_string_lossy(),
                        &new_lrc.to_string_lossy(),
                    );
                }
                let new_canonical = new_path
                    .canonicalize()
                    .unwrap_or_else(|_| new_path.clone())
                    .to_string_lossy()
                    .into_owned();
                rename_pair = Some((old_canonical.clone(), new_canonical.clone()));
                final_path = new_path;
                renamed = true;
                changed = true;
                tags = read_tags(&final_path).map_err(|error| error.to_string())?;
                let _ = rescan_and_upsert(db, &new_canonical);
                let _ = db.add_history(
                    &new_canonical,
                    "rename",
                    None,
                    &format!("{source} -> {}", final_path.display()),
                );
            }
        }
    }

    Ok(TagsFileResult {
        source: source.to_string(),
        final_path: final_path.to_string_lossy().into_owned(),
        renamed,
        tags,
        notices,
        changed,
        rename_pair,
    })
}

fn run_tags(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    if cli.positionals.is_empty() {
        return Err("tags needs at least one audio file path".to_string());
    }
    let mut probe = AudioTags::default();
    for assignment in &cli.tag_sets {
        apply_tag_patch(&mut probe, assignment)?;
    }
    let cover_requests = cli.fetch_cover as usize
        + cli.fetch_discogs_cover as usize
        + cli.cover_path.is_some() as usize
        + cli.remove_cover as usize;
    if cover_requests > 1 {
        return Err(
            "use only one of --fetch-cover, --fetch-discogs-cover, --cover and --remove-cover"
                .to_string(),
        );
    }

    let mut sources: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for input in &cli.positionals {
        let path = Path::new(input);
        if path.is_dir() {
            let mut files = Vec::new();
            lyrics_core::collect_audio_paths(path, &mut files)
                .map_err(|error| format!("could not read {}: {error:?}", path.display()))?;
            files.sort();
            for file in files {
                let file_string = file.to_string_lossy().into_owned();
                let key = file
                    .canonicalize()
                    .unwrap_or(file)
                    .to_string_lossy()
                    .into_owned();
                if seen.insert(key) {
                    sources.push(file_string);
                }
            }
        } else if path.is_file() {
            let key = path
                .canonicalize()
                .unwrap_or_else(|_| path.to_path_buf())
                .to_string_lossy()
                .into_owned();
            if seen.insert(key) {
                sources.push(input.clone());
            }
        } else {
            return Err(format!("audio file not found: {input}"));
        }
    }
    if sources.is_empty() {
        return Err("no audio files found".to_string());
    }
    let batch = sources.len() > 1;
    let tag_mutating = !cli.tag_sets.is_empty()
        || cli.musicbrainz_lookup
        || cli.acoustid_lookup
        || cli.extract_lyrics
        || cli.embed_lyrics
        || cli.remove_embedded_lyrics
        || cover_requests > 0;
    let snapshot = if tag_mutating && !cli.dry_run {
        let paths: Vec<String> = sources
            .iter()
            .map(|source| {
                Path::new(source)
                    .canonicalize()
                    .unwrap_or_else(|_| PathBuf::from(source))
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        cli_snapshot("tag-save", &paths)?
    } else {
        None
    };
    let undo_ref = snapshot_ref(&snapshot);
    let settings = load_settings().map_err(|error| error.to_string())?;

    let mut results: Vec<TagsFileResult> = Vec::new();
    let mut rows: Vec<Value> = Vec::new();
    let mut failures = 0usize;
    let mut updated = 0usize;
    let mut rename_pairs: Vec<(String, String)> = Vec::new();
    for source in &sources {
        match process_tags_target(cli, db, source, undo_ref.as_deref(), &settings) {
            Ok(result) => {
                if let Some(pair) = &result.rename_pair {
                    rename_pairs.push(pair.clone());
                }
                if result.changed {
                    updated += 1;
                }
                rows.push(json!({
                    "path": if result.renamed { result.final_path.clone() } else { source.clone() },
                    "renamed_from": result.renamed.then(|| source.clone()),
                    "tags": serde_json::to_value(&result.tags).unwrap_or(Value::Null),
                    "notices": result.notices.clone(),
                    "changed": result.changed,
                }));
                results.push(result);
            }
            Err(error) => {
                failures += 1;
                if !batch {
                    return Err(error);
                }
                eprintln!("{source}: {error}");
                rows.push(json!({"path": source, "error": error}));
            }
        }
    }

    let mut undo_manifest: Option<String> = None;
    if !rename_pairs.is_empty() && !cli.dry_run {
        let undo_root = app_data_dir()
            .map_err(|error| error.to_string())?
            .join("rename-undo");
        std::fs::create_dir_all(&undo_root).map_err(|error| error.to_string())?;
        if let Ok(dir) = save_rename_undo(&undo_root, &rename_pairs) {
            undo_manifest = dir
                .file_name()
                .map(|name| name.to_string_lossy().into_owned());
        }
    }

    if cli.json {
        if batch {
            println!(
                "{}",
                json!({
                    "dry_run": cli.dry_run,
                    "total": sources.len(),
                    "updated": updated,
                    "failed": failures,
                    "undo_snapshot": snapshot.as_ref().map(|path| path.to_string_lossy().into_owned()),
                    "undo_manifest": undo_manifest,
                    "results": rows,
                })
            );
        } else if let Some(result) = results.first() {
            println!(
                "{}",
                json!({
                    "path": if result.renamed { result.final_path.clone() } else { result.source.clone() },
                    "renamed_from": result.renamed.then(|| result.source.clone()),
                    "tags": serde_json::to_value(&result.tags).unwrap_or(Value::Null),
                    "notices": result.notices.clone(),
                    "changed": result.changed,
                    "dry_run": cli.dry_run,
                    "undo_snapshot": snapshot.as_ref().map(|path| path.to_string_lossy().into_owned()),
                    "undo_manifest": undo_manifest,
                })
            );
        } else {
            println!(
                "{}",
                json!({
                    "dry_run": cli.dry_run,
                    "total": sources.len(),
                    "updated": updated,
                    "failed": failures,
                    "undo_snapshot": snapshot.as_ref().map(|path| path.to_string_lossy().into_owned()),
                    "undo_manifest": undo_manifest,
                    "results": rows,
                })
            );
        }
    } else if batch {
        for result in &results {
            if result.renamed {
                println!("{} -> {}", result.source, result.final_path);
            } else if result.notices.is_empty() {
                println!("{}: ok", result.source);
            } else {
                println!("{}: {}", result.source, result.notices.join("; "));
            }
        }
        println!(
            "updated {updated} of {} file(s), {failures} failed{}{}{}",
            sources.len(),
            if cli.dry_run { " (dry run)" } else { "" },
            undo_ref
                .as_ref()
                .map(|r| format!(" (undo snapshot {r})"))
                .unwrap_or_default(),
            undo_manifest
                .as_ref()
                .map(|r| format!(" (undo manifest {r})"))
                .unwrap_or_default()
        );
    } else if let Some(result) = results.first() {
        for notice in &result.notices {
            println!("{notice}");
        }
        if result.renamed {
            println!("Renamed to: {}", result.final_path);
        }
        let tags = &result.tags;
        let mut lines: Vec<String> = Vec::new();
        fn show(lines: &mut Vec<String>, label: &str, value: &str) {
            if !value.trim().is_empty() {
                lines.push(format!("{label}: {}", value.trim()));
            }
        }
        show(&mut lines, "Title", &tags.title);
        show(&mut lines, "Artist", &tags.artist);
        show(&mut lines, "Album", &tags.album);
        show(&mut lines, "Album Artist", &tags.album_artist);
        show(&mut lines, "Composer", &tags.composer);
        show(&mut lines, "Genre", &tags.genre);
        if let Some(year) = tags.year {
            lines.push(format!("Year: {year}"));
        }
        let track = format_number_pair(tags.track_number, tags.track_total);
        show(&mut lines, "Track", &track);
        let disc = format_number_pair(tags.disc_number, tags.disc_total);
        show(&mut lines, "Disc", &disc);
        show(&mut lines, "Comment", &tags.comment);
        if tags.compilation {
            lines.push("Compilation: true".to_string());
        }
        show(
            &mut lines,
            "MusicBrainz Track ID",
            &tags.musicbrainz_track_id,
        );
        show(
            &mut lines,
            "MusicBrainz Release ID",
            &tags.musicbrainz_release_id,
        );
        show(
            &mut lines,
            "MusicBrainz Artist ID",
            &tags.musicbrainz_artist_id,
        );
        show(
            &mut lines,
            "MusicBrainz Album Artist ID",
            &tags.musicbrainz_album_artist_id,
        );
        show(&mut lines, "AcoustID", &tags.acoustid_id);
        match &tags.cover {
            Some(cover) => lines.push(format!("Cover: {}", cover.display_text())),
            None => lines.push("Cover: (none)".to_string()),
        }
        if lines.iter().all(|line| line.starts_with("Cover:")) {
            lines.insert(0, "(no tags set)".to_string());
        }
        for line in lines {
            println!("{line}");
        }
    } else {
        println!("no files updated");
    }
    Ok(if failures > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

/// Dump every library track's full tag set as CSV (default) or JSON
/// (`--json`), to `--export <path>` or stdout.
fn run_export_tags(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let tracks = db.tracks().map_err(|e| e.to_string())?;
    let paths: Vec<String> = tracks.iter().map(|t| t.audio_path.clone()).collect();
    let rows = tag_export_rows(&paths);
    let want_json = match cli.format.as_deref() {
        Some(value) => match value.trim().to_ascii_lowercase().as_str() {
            "json" => true,
            "csv" => false,
            other => {
                return Err(format!(
                    "unknown --format '{other}' for export-tags (csv|json)"
                ))
            }
        },
        None => cli.json,
    };
    let body = if want_json {
        tags_to_json(&rows)
    } else {
        tags_to_csv(&rows)
    };
    match &cli.export_path {
        Some(destination) => {
            std::fs::write(destination, &body)
                .map_err(|error| format!("could not write {destination}: {error}"))?;
            println!("wrote {} tag row(s) to {destination}", rows.len());
        }
        None => print!("{body}"),
    }
    Ok(ExitCode::SUCCESS)
}

/// Restore the newest GUI tag snapshot (tags + covers), then consume it.
fn run_undo_tags(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let root = app_data_dir().map_err(|e| e.to_string())?.join("tag-undo");
    let Some(dir) = latest_tag_snapshot(&root) else {
        return Err("no tag snapshot to undo".to_string());
    };
    let snapshot = load_tag_snapshot(&dir)?;
    let restored = restore_tag_snapshot(&dir)?;
    delete_tag_snapshot(&dir);
    for entry in &snapshot.entries {
        let _ = rescan_and_upsert(db, &entry.audio_path);
        persist_tag_write(
            db,
            &entry.audio_path,
            Path::new(&entry.audio_path),
            &entry.tags,
            "undo-tags",
            "Restored tag snapshot",
            None,
        );
    }
    if cli.json {
        let files: Vec<&str> = snapshot
            .entries
            .iter()
            .map(|entry| entry.audio_path.as_str())
            .collect();
        println!(
            "{}",
            json!({
                "restored": restored,
                "label": snapshot.label,
                "snapshot": dir.to_string_lossy(),
                "files": files,
            })
        );
    } else {
        println!(
            "restored {restored} file(s) from '{}' snapshot ({})",
            snapshot.label,
            dir.display()
        );
    }
    Ok(ExitCode::SUCCESS)
}

/// Keyless fingerprint scan: cache fpcalc fingerprints for the given
/// files (or every library track) without any AcoustID lookup. Powers
/// same-audio duplicate groups; previously matched fields are kept.
fn run_fingerprints(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let action = cli
        .positionals
        .first()
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "scan".to_string());
    if action != "scan" {
        return Err(format!("unknown fingerprints action '{action}' (scan)"));
    }
    let mut paths: Vec<String> = cli.positionals.iter().skip(1).cloned().collect();
    if paths.is_empty() {
        paths = db
            .tracks()
            .map_err(|e| e.to_string())?
            .iter()
            .map(|t| t.audio_path.clone())
            .collect();
    }
    let existing = db.fingerprint_map().unwrap_or_default();
    let mut scanned = 0usize;
    let mut failures = 0usize;
    for path in &paths {
        match fingerprint_with_fpcalc(Path::new(path)) {
            Ok((fingerprint, duration)) => {
                let prior = existing.get(path.as_str());
                db.upsert_fingerprint(&FingerprintRecord {
                    audio_path: path.clone(),
                    fingerprint,
                    duration_secs: duration,
                    acoustid_id: prior.map(|r| r.acoustid_id.clone()).unwrap_or_default(),
                    recording_id: prior.map(|r| r.recording_id.clone()).unwrap_or_default(),
                    match_title: prior.map(|r| r.match_title.clone()).unwrap_or_default(),
                    match_artist: prior.map(|r| r.match_artist.clone()).unwrap_or_default(),
                    score: prior.map(|r| r.score).unwrap_or(0.0),
                    checked_at: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|age| age.as_secs() as i64)
                        .unwrap_or(0),
                })
                .map_err(|e| e.to_string())?;
                scanned += 1;
            }
            Err(error) => {
                if error.contains("fpcalc") {
                    return Err(error);
                }
                failures += 1;
            }
        }
    }
    if cli.json {
        println!(
            "{}",
            json!({"scanned": scanned, "failed": failures, "total": paths.len()})
        );
    } else {
        println!(
            "fingerprinted {scanned} of {} file(s) ({failures} failed)",
            paths.len()
        );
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

fn run_status_by_folder(
    cli: &Cli,
    tracks: &[Track],
    roots: &[PathBuf],
) -> Result<ExitCode, String> {
    let root_strings: Vec<String> = roots
        .iter()
        .map(|root| {
            root.canonicalize()
                .unwrap_or_else(|_| root.clone())
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    let mut folders: HashMap<String, (usize, usize, usize, usize, usize)> = HashMap::new();
    for track in tracks {
        let mut folder = "(other)".to_string();
        for root in &root_strings {
            let prefix = format!("{root}/");
            if let Some(rel) = track.audio_path.strip_prefix(&prefix) {
                folder = rel
                    .split('/')
                    .next()
                    .map(str::to_string)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "(root files)".to_string());
                if folder.contains('.') && !rel.contains('/') {
                    folder = "(root files)".to_string();
                }
                break;
            }
        }
        let entry = folders.entry(folder).or_default();
        entry.0 += 1;
        match track.status {
            LyricsStatus::Synced => entry.1 += 1,
            LyricsStatus::Plain => entry.2 += 1,
            LyricsStatus::Missing => entry.3 += 1,
            LyricsStatus::Suspicious => entry.4 += 1,
        }
    }
    let mut rows: Vec<(String, usize, usize, usize, usize, usize)> = folders
        .into_iter()
        .map(|(folder, (total, synced, plain, missing, suspicious))| {
            (folder, total, synced, plain, missing, suspicious)
        })
        .collect();
    rows.sort_by(|a, b| b.4.cmp(&a.4).then_with(|| a.0.cmp(&b.0)));
    if cli.json {
        let values: Vec<Value> = rows
            .iter()
            .map(|(folder, total, synced, plain, missing, suspicious)| {
                json!({"folder": folder, "total": total, "synced": synced, "plain": plain, "missing": missing, "suspicious": suspicious})
            })
            .collect();
        println!("{}", json!({"folders": values}));
    } else {
        for (folder, total, synced, plain, missing, suspicious) in &rows {
            println!(
                "{folder}: {total} track(s) · synced {synced} · plain {plain} · missing {missing} · suspicious {suspicious}"
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn resolve_playlist(db: &LibraryDb, reference: &str) -> Result<(i64, String), String> {
    if let Ok(id) = reference.trim().parse::<i64>() {
        if let Some(info) = db
            .list_playlists()
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|p| p.id == id)
        {
            return Ok((info.id, info.name));
        }
    }
    match db
        .playlist_id_by_name(reference)
        .map_err(|e| e.to_string())?
    {
        Some(id) => Ok((id, reference.to_string())),
        None => Err(format!("playlist not found: {reference}")),
    }
}

/// `#EXTINF` metadata per M3U path line, in file order (aligned with
/// `parse_m3u`'s candidates), for fuzzy-matching unresolved entries.
fn m3u_extinf_entries(text: &str) -> Vec<Option<OnlinePlaylistEntry>> {
    let mut entries: Vec<Option<OnlinePlaylistEntry>> = Vec::new();
    let mut pending: Option<OnlinePlaylistEntry> = None;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if let Some(rest) = line.strip_prefix("#EXTINF") {
            let rest = rest.strip_prefix(':').unwrap_or(rest);
            let (head, label) = match rest.split_once(',') {
                Some((head, label)) => (head, label),
                None => (rest, ""),
            };
            let duration_secs = head.trim().parse::<f64>().ok().filter(|d| *d > 0.0);
            let (artist, title) = match label.split_once(" - ") {
                Some((artist, title)) => (artist.trim().to_string(), title.trim().to_string()),
                None => (String::new(), label.trim().to_string()),
            };
            pending = Some(OnlinePlaylistEntry {
                title,
                artist,
                album: String::new(),
                duration_secs,
                raw: line.to_string(),
            });
        } else if line.is_empty() || line.starts_with('#') {
            continue;
        } else {
            entries.push(pending.take());
        }
    }
    entries
}

fn run_playlist(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let action = cli
        .positionals
        .first()
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "list".to_string());
    match action.as_str() {
        "list" | "ls" | "show-all" => {
            let playlists = db.list_playlists().map_err(|e| e.to_string())?;
            if cli.json {
                println!(
                    "{}",
                    json!({"playlists": playlists.iter().map(|p| json!({"id": p.id, "name": p.name, "track_count": p.track_count})).collect::<Vec<_>>()})
                );
            } else if playlists.is_empty() {
                println!("no playlists (create one with: playlist create <name>)");
            } else {
                for p in &playlists {
                    println!("{}\t{} ({} track(s))", p.id, p.name, p.track_count);
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        "create" => {
            let name = cli.positionals[1..].join(" ");
            if name.trim().is_empty() {
                return Err("playlist create needs a name".to_string());
            }
            let id = db.create_playlist(name.trim()).map_err(|e| e.to_string())?;
            if cli.json {
                println!("{}", json!({"id": id, "name": name.trim()}));
            } else {
                println!("created playlist {id}: {}", name.trim());
            }
            Ok(ExitCode::SUCCESS)
        }
        "create-from" => {
            let Some(name) = cli.positionals.get(1) else {
                return Err(
                    "playlist create-from needs a name (filters: --status/--genre/--year/--album/--artist/--min-rating/--query)"
                        .to_string(),
                );
            };
            let name = name.trim();
            if name.is_empty() {
                return Err("playlist create-from needs a name".to_string());
            }
            let query_text = cli.query.clone().unwrap_or_else(|| {
                cli.positionals
                    .iter()
                    .skip(2)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(" ")
            });
            let context = collect_find_tracks(cli, db, &query_text)?;
            if context.tracks.is_empty() {
                return Err("no tracks match the current filters".to_string());
            }
            let track_rows: Vec<Value> = context
                .tracks
                .iter()
                .map(|track| {
                    json!({
                        "artist": track.artist,
                        "title": track.title,
                        "status": status_name(track.status),
                        "audio_path": track.audio_path,
                    })
                })
                .collect();
            if cli.dry_run {
                if cli.json {
                    println!(
                        "{}",
                        json!({
                            "dry_run": true,
                            "name": name,
                            "matched": context.tracks.len(),
                            "tracks": track_rows,
                        })
                    );
                } else {
                    println!(
                        "would create playlist '{name}' with {} track(s)",
                        context.tracks.len()
                    );
                }
                return Ok(ExitCode::SUCCESS);
            }
            let id = db.create_playlist(name).map_err(|e| e.to_string())?;
            let mut added = 0usize;
            for track in &context.tracks {
                if db.playlist_add_track(id, &track.audio_path).is_ok() {
                    added += 1;
                }
            }
            if cli.json {
                println!(
                    "{}",
                    json!({
                        "id": id,
                        "name": name,
                        "track_count": added,
                        "matched": context.tracks.len(),
                        "tracks": track_rows,
                    })
                );
            } else {
                println!(
                    "created playlist {id} ({name}) with {added} track(s) from find filters"
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        "import" => {
            let Some(file) = cli.positionals.get(1) else {
                return Err("playlist import needs a playlist file (.m3u, or a Spotify/YouTube CSV/JSON export)".to_string());
            };
            let path = PathBuf::from(file);
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("could not read {file}: {e}"))?;
            let base = path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."));
            let name = cli.playlist_name.clone().unwrap_or_else(|| {
                path.file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "Imported playlist".to_string())
            });
            let extension = path
                .extension()
                .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            let is_m3u = text.trim_start().starts_with("#EXTM3U")
                || extension == "m3u"
                || extension == "m3u8";
            let id = db.create_playlist(&name).map_err(|e| e.to_string())?;
            if !is_m3u {
                // Online export (Spotify/YouTube Music CSV/JSON/text):
                // every entry is matched against the library by
                // artist/title/duration.
                let entries = parse_online_playlist(&text)?;
                let tracks = db.tracks().map_err(|e| e.to_string())?;
                let matches = match_online_playlist(&entries, &tracks);
                let (mut imported, mut ambiguous) = (0usize, 0usize);
                let mut unmatched: Vec<Value> = Vec::new();
                for m in &matches {
                    if m.ambiguous {
                        ambiguous += 1;
                    }
                    match &m.matched_path {
                        Some(matched) => {
                            let _ = db.playlist_add_track(id, matched);
                            imported += 1;
                        }
                        None => unmatched.push(json!({
                            "title": m.entry.title,
                            "artist": m.entry.artist,
                            "score": m.score,
                            "ambiguous": m.ambiguous,
                        })),
                    }
                }
                let skipped = entries.len() - imported;
                if cli.json {
                    println!(
                        "{}",
                        json!({"id": id, "name": name, "imported": imported, "fuzzy": imported, "skipped": skipped, "ambiguous": ambiguous, "unmatched": unmatched})
                    );
                } else {
                    println!(
                        "imported {imported} track(s) into playlist {id} ({name}) by fuzzy match, {skipped} unmatched ({ambiguous} ambiguous)"
                    );
                }
                return Ok(ExitCode::SUCCESS);
            }
            let (mut imported, mut fuzzy_matched) = (0usize, 0usize);
            let candidates = parse_m3u(&text, &base);
            let extinf = m3u_extinf_entries(&text);
            let mut unresolved: Vec<(PathBuf, Option<OnlinePlaylistEntry>)> = Vec::new();
            for (index, candidate) in candidates.iter().enumerate() {
                match resolve_track(db, &candidate.to_string_lossy()) {
                    Ok(track) => {
                        let _ = db.upsert_tracks(std::slice::from_ref(&track));
                        let _ = db.playlist_add_track(id, &track.audio_path);
                        imported += 1;
                    }
                    Err(_) => {
                        let entry = extinf.get(index).cloned().flatten().or_else(|| {
                            lyrics_core::parse_filename(&candidate.to_string_lossy()).map(
                                |parsed| OnlinePlaylistEntry {
                                    title: parsed.title,
                                    artist: parsed.artist.unwrap_or_default(),
                                    album: parsed.album.unwrap_or_default(),
                                    duration_secs: None,
                                    raw: candidate.to_string_lossy().into_owned(),
                                },
                            )
                        });
                        unresolved.push((candidate.clone(), entry));
                    }
                }
            }
            let mut unmatched: Vec<Value> = Vec::new();
            let mut ambiguous = 0usize;
            let fuzzy_entries: Vec<OnlinePlaylistEntry> = unresolved
                .iter()
                .filter_map(|(_, entry)| entry.clone())
                .collect();
            if !fuzzy_entries.is_empty() {
                let tracks = db.tracks().unwrap_or_default();
                let matches = match_online_playlist(&fuzzy_entries, &tracks);
                for m in &matches {
                    if m.ambiguous {
                        ambiguous += 1;
                    }
                    match &m.matched_path {
                        Some(matched) => {
                            let _ = db.playlist_add_track(id, matched);
                            fuzzy_matched += 1;
                        }
                        None => unmatched.push(json!({
                            "title": m.entry.title,
                            "artist": m.entry.artist,
                            "score": m.score,
                            "ambiguous": m.ambiguous,
                        })),
                    }
                }
            }
            for (candidate, entry) in &unresolved {
                if entry.is_none() {
                    unmatched.push(json!({"path": candidate.to_string_lossy()}));
                }
            }
            let skipped = unresolved.len() - fuzzy_matched;
            if cli.json {
                println!(
                    "{}",
                    json!({"id": id, "name": name, "imported": imported, "fuzzy": fuzzy_matched, "skipped": skipped, "ambiguous": ambiguous, "unmatched": unmatched})
                );
            } else {
                println!(
                    "imported {imported} track(s) into playlist {id} ({name}) exactly, {fuzzy_matched} more by fuzzy match, {skipped} unmatched"
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        "export" => {
            let (Some(reference), Some(out)) = (cli.positionals.get(1), cli.positionals.get(2))
            else {
                return Err("playlist export needs <id|name> <out.m3u>".to_string());
            };
            let (id, _) = resolve_playlist(db, reference)?;
            let paths = db.playlist_tracks(id).map_err(|e| e.to_string())?;
            let track_map = db.get_tracks_map().map_err(|e| e.to_string())?;
            let rows: Vec<(String, String, PathBuf)> = paths
                .iter()
                .map(|path| match track_map.get(path) {
                    Some(t) => (t.artist.clone(), t.title.clone(), PathBuf::from(path)),
                    None => (
                        String::new(),
                        Path::new(path)
                            .file_stem()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                        PathBuf::from(path),
                    ),
                })
                .collect();
            let out_path = PathBuf::from(out);
            if let Some(parent) = out_path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
                }
            }
            let text = write_m3u(&rows, &out_path);
            std::fs::write(&out_path, text).map_err(|e| format!("could not write {out}: {e}"))?;
            if cli.json {
                println!("{}", json!({"exported": out, "tracks": rows.len()}));
            } else {
                println!("exported {} track(s) to {out}", rows.len());
            }
            Ok(ExitCode::SUCCESS)
        }
        "show" => {
            let Some(reference) = cli.positionals.get(1) else {
                return Err("playlist show needs <id|name>".to_string());
            };
            let (id, name) = resolve_playlist(db, reference)?;
            let paths = db.playlist_tracks(id).map_err(|e| e.to_string())?;
            let track_map = db.get_tracks_map().map_err(|e| e.to_string())?;
            if cli.json {
                let rows: Vec<Value> = paths
                    .iter()
                    .map(|path| match track_map.get(path) {
                        Some(t) => json!({"artist": t.artist, "title": t.title, "status": status_name(t.status), "audio_path": path}),
                        None => json!({"artist": null, "title": null, "status": "missing", "audio_path": path}),
                    })
                    .collect();
                println!("{}", json!({"id": id, "name": name, "tracks": rows}));
            } else {
                println!("playlist {id} ({name}): {} track(s)", paths.len());
                for path in &paths {
                    match track_map.get(path) {
                        Some(t) => println!(
                            "{} — {} [{}] {}",
                            t.artist,
                            t.title,
                            status_name(t.status),
                            path
                        ),
                        None => println!("(not in library) {path}"),
                    }
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        "add" => {
            let Some(reference) = cli.positionals.get(1) else {
                return Err("playlist add needs <id|name> <file...>".to_string());
            };
            if cli.positionals.len() < 3 {
                return Err("playlist add needs at least one audio file".to_string());
            }
            let (id, name) = resolve_playlist(db, reference)?;
            let (mut added, mut failures) = (0usize, 0usize);
            for file in &cli.positionals[2..] {
                match resolve_track(db, file) {
                    Ok(track) => {
                        let _ = db.upsert_tracks(std::slice::from_ref(&track));
                        match db.playlist_add_track(id, &track.audio_path) {
                            Ok(()) => added += 1,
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
                println!(
                    "{}",
                    json!({"playlist": name, "added": added, "failed": failures})
                );
            } else {
                println!("added {added} track(s) to playlist {name}");
            }
            Ok(if failures > 0 {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
        "remove" => {
            let Some(reference) = cli.positionals.get(1) else {
                return Err("playlist remove needs <id|name> <file...>".to_string());
            };
            if cli.positionals.len() < 3 {
                return Err("playlist remove needs at least one audio file".to_string());
            }
            let (id, name) = resolve_playlist(db, reference)?;
            let (mut removed, mut missing) = (0usize, 0usize);
            for file in &cli.positionals[2..] {
                let before = db.playlist_tracks(id).unwrap_or_default();
                let mut hit = false;
                for candidate in [file.clone(), canonical_string(Path::new(file))] {
                    if before.contains(&candidate) {
                        let _ = db.playlist_remove_track(id, &candidate);
                        hit = true;
                    }
                }
                if hit {
                    removed += 1;
                } else {
                    missing += 1;
                    eprintln!("{file}: not in playlist {name}");
                }
            }
            if cli.json {
                println!(
                    "{}",
                    json!({"playlist": name, "removed": removed, "missing": missing})
                );
            } else {
                println!("removed {removed} track(s) from playlist {name}");
            }
            Ok(if missing > 0 {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
        "delete" | "rm" => {
            let Some(reference) = cli.positionals.get(1) else {
                return Err("playlist delete needs <id|name>".to_string());
            };
            let (id, name) = resolve_playlist(db, reference)?;
            let was_dry = cli.dry_run;
            if !was_dry {
                db.delete_playlist(id).map_err(|e| e.to_string())?;
            }
            if cli.json {
                println!("{}", json!({"deleted": !was_dry, "id": id, "name": name}));
            } else if was_dry {
                println!("would delete playlist {id} ({name})");
            } else {
                println!("deleted playlist {id} ({name})");
            }
            Ok(ExitCode::SUCCESS)
        }
        other => Err(format!(
            "unknown playlist action '{other}' (list|create|create-from|import|export|show|add|remove|delete)"
        )),
    }
}

fn run_queue(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let action = cli
        .positionals
        .first()
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "list".to_string());
    match action.as_str() {
        "list" | "ls" | "show" => {
            let paths = db.queue_paths().map_err(|e| e.to_string())?;
            let track_map = db.get_tracks_map().unwrap_or_default();
            if cli.json {
                let rows: Vec<Value> = paths
                    .iter()
                    .enumerate()
                    .map(|(index, path)| match track_map.get(path) {
                        Some(t) => json!({"position": index + 1, "artist": t.artist, "title": t.title, "status": status_name(t.status), "audio_path": path}),
                        None => json!({"position": index + 1, "artist": null, "title": null, "status": "missing", "audio_path": path}),
                    })
                    .collect();
                println!("{}", json!({"queue": rows}));
            } else if paths.is_empty() {
                println!("play queue is empty");
            } else {
                for (index, path) in paths.iter().enumerate() {
                    match track_map.get(path) {
                        Some(t) => println!(
                            "{}. {} — {} [{}]",
                            index + 1,
                            t.artist,
                            t.title,
                            status_name(t.status)
                        ),
                        None => println!("{}. (not in library) {path}", index + 1),
                    }
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        "add" => {
            if cli.positionals.len() < 2 {
                return Err("queue add needs at least one audio file".to_string());
            }
            let (mut added, mut failures) = (0usize, 0usize);
            for file in &cli.positionals[1..] {
                match resolve_track(db, file) {
                    Ok(track) => {
                        let _ = db.upsert_tracks(std::slice::from_ref(&track));
                        match db.queue_push(&track.audio_path) {
                            Ok(()) => added += 1,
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
                println!("{}", json!({"added": added, "failed": failures}));
            } else {
                println!("queued {added} track(s)");
            }
            Ok(if failures > 0 {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
        "remove" | "rm" => {
            if cli.positionals.len() < 2 {
                return Err("queue remove needs at least one audio file".to_string());
            }
            let (mut removed, mut missing) = (0usize, 0usize);
            for file in &cli.positionals[1..] {
                let before = db.queue_paths().unwrap_or_default();
                let mut hit = false;
                for candidate in [file.clone(), canonical_string(Path::new(file))] {
                    if before.contains(&candidate) {
                        let _ = db.queue_remove(&candidate);
                        hit = true;
                    }
                }
                if hit {
                    removed += 1;
                } else {
                    missing += 1;
                    eprintln!("{file}: not in queue");
                }
            }
            if cli.json {
                println!("{}", json!({"removed": removed, "missing": missing}));
            } else {
                println!("removed {removed} track(s) from queue");
            }
            Ok(if missing > 0 {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
        "clear" => {
            if !cli.dry_run {
                db.queue_clear().map_err(|e| e.to_string())?;
            }
            if cli.json {
                println!("{}", json!({"cleared": !cli.dry_run}));
            } else {
                println!(
                    "{}",
                    if cli.dry_run {
                        "would clear play queue"
                    } else {
                        "play queue cleared"
                    }
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        "pop" => {
            let popped = if cli.dry_run {
                db.queue_paths()
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .next()
            } else {
                db.queue_pop_front().map_err(|e| e.to_string())?
            };
            if cli.json {
                println!("{}", json!({"popped": popped}));
            } else {
                println!("{}", popped.as_deref().unwrap_or("(queue empty)"));
            }
            Ok(ExitCode::SUCCESS)
        }
        other => Err(format!(
            "unknown queue action '{other}' (list|add|remove|clear|pop)"
        )),
    }
}

fn run_duplicates(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let applying = cli.apply && !cli.dry_run;
    if cli.apply {
        let dest = cli.dest.as_deref().map(Path::new);
        let resolutions = db
            .resolve_duplicates(cli.dry_run, dest)
            .map_err(|e| e.to_string())?;
        let moved_total: usize = resolutions.iter().map(|r| r.moved.len()).sum();
        // Fingerprint-content pass over whatever remains (or would remain).
        let planned: HashSet<String> = resolutions
            .iter()
            .flat_map(|r| r.moved.iter().map(|(from, _)| from.clone()))
            .collect();
        let fingerprints = db.fingerprint_map().unwrap_or_default();
        let records: Vec<(String, String, u32)> = fingerprints
            .values()
            .filter(|record| {
                !record.fingerprint.is_empty() && !planned.contains(&record.audio_path)
            })
            .map(|record| {
                (
                    record.audio_path.clone(),
                    record.fingerprint.clone(),
                    record.duration_secs,
                )
            })
            .collect();
        let content_groups = content_duplicate_groups(&records, 0.9);
        let content_extras: Vec<String> = content_groups
            .iter()
            .flat_map(|group| group.extras.clone())
            .collect();
        let content_moved = db
            .resolve_content_duplicates(&content_extras, cli.dry_run)
            .map_err(|e| e.to_string())?;
        let content_total = content_moved.len();
        if cli.json {
            println!(
                "{}",
                json!({"dry_run": cli.dry_run, "groups": resolutions.len(), "moved": moved_total, "content_moved": content_total, "resolutions": resolutions.iter().map(|r| json!({"keeper": r.keeper, "moved": r.moved})).collect::<Vec<_>>(), "content": content_moved})
            );
        } else if cli.dry_run {
            println!(
                "would move {moved_total} duplicate file(s) in {} group(s)",
                resolutions.len()
            );
            for resolution in &resolutions {
                println!("keep: {}", resolution.keeper);
                for (from, to) in &resolution.moved {
                    println!("  move: {from} -> {to}");
                }
            }
        } else {
            println!(
                "moved {moved_total} duplicate file(s) to _Duplicates ({} group(s))",
                resolutions.len()
            );
        }
        if !cli.json && content_total > 0 {
            println!(
                "{} fingerprint-content duplicate(s) {}",
                content_total,
                if cli.dry_run { "would move" } else { "moved" }
            );
            for (from, to) in &content_moved {
                println!("  move: {from} -> {to}");
            }
        }
        return Ok(ExitCode::SUCCESS);
    }
    let _ = applying;
    let groups = db.duplicate_groups().map_err(|e| e.to_string())?;
    let fingerprints = db.fingerprint_map().unwrap_or_default();
    let records: Vec<(String, String, u32)> = fingerprints
        .values()
        .filter(|record| !record.fingerprint.is_empty())
        .map(|record| {
            (
                record.audio_path.clone(),
                record.fingerprint.clone(),
                record.duration_secs,
            )
        })
        .collect();
    let content_groups = content_duplicate_groups(&records, 0.9);
    if cli.json {
        println!(
            "{}",
            json!({"groups": groups.iter().map(|g| json!({"artist": g.artist, "title": g.title, "keeper": g.keeper, "extras": g.extras})).collect::<Vec<_>>(), "content_groups": content_groups.iter().map(|g| json!({"keeper": g.keeper, "extras": g.extras, "similarity": g.similarity})).collect::<Vec<_>>()})
        );
    } else if groups.is_empty() && content_groups.is_empty() {
        println!("no duplicate artist+title groups found");
    } else {
        for group in &groups {
            println!("{} — {}", group.artist, group.title);
            println!("  keep:  {}", group.keeper);
            for extra in &group.extras {
                println!("  extra: {extra}");
            }
        }
        println!(
            "{} group(s) — run `duplicates --apply` to move extras into _Duplicates folders",
            groups.len()
        );
    }
    if !cli.json && !content_groups.is_empty() {
        println!("\nSame audio by fingerprint:");
        for group in &content_groups {
            println!(
                "  keep:  {} ({}% match)",
                group.keeper,
                (group.similarity * 100.0).round() as i32
            );
            for extra in &group.extras {
                println!("  extra: {extra}");
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn bundle_arcname(track: &Track, directories: &[String], seen: &mut HashSet<String>) -> String {
    let mut best: Option<(usize, String)> = None;
    for dir in directories {
        let prefix = format!("{}/", dir.trim_end_matches('/'));
        if let Some(rel) = track.lrc_path.strip_prefix(&prefix) {
            if best.as_ref().is_none_or(|(len, _)| prefix.len() > *len) {
                best = Some((prefix.len(), rel.to_string()));
            }
        }
    }
    let mut name = best.map(|(_, rel)| rel).unwrap_or_else(|| {
        Path::new(&track.lrc_path)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "lyrics.lrc".to_string())
    });
    if !seen.insert(name.clone()) {
        let (stem, ext) = match name.rsplit_once('.') {
            Some((stem, ext)) => (stem.to_string(), format!(".{ext}")),
            None => (name.clone(), String::new()),
        };
        let mut n = 2;
        loop {
            let candidate = format!("{stem}__{n}{ext}");
            if seen.insert(candidate.clone()) {
                name = candidate;
                break;
            }
            n += 1;
        }
    }
    name
}

fn run_bundle(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let action = cli
        .positionals
        .first()
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "export".to_string());
    match action.as_str() {
        "export" => {
            let Some(dest) = cli.positionals.get(1).or(cli.dest.as_ref()) else {
                return Err("bundle export needs a destination .tar path".to_string());
            };
            let dest_path = PathBuf::from(dest);
            let tracks = db.tracks().unwrap_or_default();
            let directories = db.directories().unwrap_or_default();
            let mut seen: HashSet<String> = HashSet::new();
            let mut entries: Vec<(String, PathBuf)> = Vec::new();
            for track in &tracks {
                let source = PathBuf::from(&track.lrc_path);
                if source.is_file() {
                    let arcname = bundle_arcname(track, &directories, &mut seen);
                    entries.push((arcname, source));
                }
            }
            let written = write_tar(&entries, &dest_path)
                .map_err(|e| format!("could not write bundle {dest}: {e}"))?;
            let bytes = std::fs::metadata(&dest_path).map(|m| m.len()).unwrap_or(0);
            if cli.json {
                println!(
                    "{}",
                    json!({"exported": dest, "files": written, "bytes": bytes})
                );
            } else {
                println!("exported {written} lyric file(s) ({bytes} bytes) to {dest}");
            }
            Ok(ExitCode::SUCCESS)
        }
        "import" => {
            let Some(file) = cli.positionals.get(1) else {
                return Err("bundle import needs a .tar file".to_string());
            };
            let dest_dir = match &cli.dest {
                Some(dest) => PathBuf::from(dest),
                None => {
                    let dirs = db.directories().map_err(|e| e.to_string())?;
                    match dirs.first() {
                        Some(first) => PathBuf::from(first),
                        None => {
                            return Err(
                                "no library folders registered — pass --dest <dir>".to_string()
                            )
                        }
                    }
                }
            };
            let handle = std::fs::File::open(file)
                .map_err(|e| format!("could not open bundle {file}: {e}"))?;
            let entries =
                read_tar(handle).map_err(|e| format!("could not read bundle {file}: {e}"))?;
            let (mut written, mut skipped) = (0usize, 0usize);
            for (name, contents) in &entries {
                let Some(safe) = safe_arcname(name) else {
                    skipped += 1;
                    eprintln!("skipping unsafe bundle entry: {name}");
                    continue;
                };
                let out = dest_dir.join(&safe);
                if let Some(parent) = out.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
                }
                std::fs::write(&out, contents)
                    .map_err(|e| format!("could not write {}: {e}", out.display()))?;
                written += 1;
            }
            let existing = db.get_tracks_map().unwrap_or_default();
            let scanned = scan_directory_incremental(&dest_dir, Some(&existing))
                .map_err(|e| format!("rescan of {} failed: {e:?}", dest_dir.display()))?;
            let _ = db.upsert_scan(&scanned.changed_tracks, &scanned.metadata);
            if cli.json {
                println!(
                    "{}",
                    json!({"imported": written, "skipped": skipped, "scanned_tracks": scanned.all_tracks.len(), "to": dest_dir.to_string_lossy()})
                );
            } else {
                println!("imported {written} file(s) into {} (skipped {skipped} unsafe), rescan found {} track(s)", dest_dir.display(), scanned.all_tracks.len());
            }
            Ok(ExitCode::SUCCESS)
        }
        other => Err(format!("unknown bundle action '{other}' (export|import)")),
    }
}

/// `YYYY-MM-DD HH:MM` (UTC) from a unix timestamp, for history/insights.
fn format_unix_date(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}",
        tod / 3600,
        (tod % 3600) / 60
    )
}

fn cli_snapshot(label: &str, paths: &[String]) -> Result<Option<PathBuf>, String> {
    if paths.is_empty() {
        return Ok(None);
    }
    let root = app_data_dir().map_err(|e| e.to_string())?.join("tag-undo");
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    let dir = create_tag_snapshot(&root, label, paths)?;
    lyrics_core::prune_tag_snapshots(&root, 10);
    Ok(Some(dir))
}

fn snapshot_ref(dir: &Option<PathBuf>) -> Option<String> {
    dir.as_ref().and_then(|path| {
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
    })
}

fn patch_changed_fields(patch: &lyrics_core::TagPatch) -> Vec<&'static str> {
    let mut fields: Vec<&'static str> = Vec::new();
    if patch.title.is_some() {
        fields.push("title");
    }
    if patch.artist.is_some() {
        fields.push("artist");
    }
    if patch.album.is_some() {
        fields.push("album");
    }
    if patch.album_artist.is_some() {
        fields.push("album_artist");
    }
    if patch.composer.is_some() {
        fields.push("composer");
    }
    if patch.genre.is_some() {
        fields.push("genre");
    }
    if patch.year.is_some() {
        fields.push("year");
    }
    if patch.track_number.is_some() {
        fields.push("track_number");
    }
    if patch.track_total.is_some() {
        fields.push("track_total");
    }
    if patch.disc_number.is_some() {
        fields.push("disc_number");
    }
    if patch.disc_total.is_some() {
        fields.push("disc_total");
    }
    if patch.comment.is_some() {
        fields.push("comment");
    }
    if patch.compilation.is_some() {
        fields.push("compilation");
    }
    if patch.bpm.is_some() {
        fields.push("bpm");
    }
    if patch.musical_key.is_some() {
        fields.push("musical_key");
    }
    if patch.isrc.is_some() {
        fields.push("isrc");
    }
    if patch.label.is_some() {
        fields.push("label");
    }
    fields
}

/// Measure loudness for `tracks`, group them into albums, and write
/// track+album ReplayGain (gain relative to −14 LUFS, sample peak) into
/// their tags. A tag snapshot is taken first so the write is undoable.
/// Returns `(written, failed)`.
fn write_replaygain_for_tracks(db: &LibraryDb, tracks: &[Track]) -> Result<(usize, usize), String> {
    let mut unique: Vec<Track> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for track in tracks {
        if seen.insert(track.audio_path.clone()) {
            unique.push(track.clone());
        }
    }
    if unique.is_empty() {
        return Ok((0, 0));
    }
    let paths: Vec<String> = unique.iter().map(|t| t.audio_path.clone()).collect();
    let snapshot = cli_snapshot("replaygain-write", &paths)?;
    let undo_ref = snapshot_ref(&snapshot);
    let mut measurements: HashMap<String, LoudnessMeasurement> = HashMap::new();
    let mut failed = 0usize;
    for track in &unique {
        match measure_loudness_detailed(Path::new(&track.audio_path)) {
            Ok(measurement) => {
                let _ = db.set_track_loudness(&track.audio_path, measurement.integrated_lufs);
                measurements.insert(track.audio_path.clone(), measurement);
            }
            Err(error) => {
                failed += 1;
                eprintln!("{}: {error}", track.audio_path);
            }
        }
    }
    // Album grouping by album-artist/artist + album + release id.
    let mut groups: HashMap<String, Vec<String>> = HashMap::new();
    for track in unique
        .iter()
        .filter(|t| measurements.contains_key(&t.audio_path))
    {
        let tags = read_tags(&track.audio_path).unwrap_or_default();
        let artist = if tags.album_artist.trim().is_empty() {
            tags.artist.trim()
        } else {
            tags.album_artist.trim()
        };
        let key = format!(
            "{}\n{}\n{}",
            artist.to_ascii_lowercase(),
            tags.album.trim().to_ascii_lowercase(),
            tags.musicbrainz_release_id.trim()
        );
        groups
            .entry(key)
            .or_default()
            .push(track.audio_path.clone());
    }
    let mut album_values: HashMap<String, (f64, f64)> = HashMap::new();
    for members in groups.values() {
        let member_paths: Vec<PathBuf> = members.iter().map(PathBuf::from).collect();
        if let Ok(album) = measure_album_loudness(&member_paths) {
            let gain = -14.0 - album.integrated_lufs;
            for member in members {
                album_values.insert(member.clone(), (gain, album.peak_linear));
            }
        }
    }
    let mut written = 0usize;
    for track in unique
        .iter()
        .filter(|t| measurements.contains_key(&t.audio_path))
    {
        let measurement = measurements[&track.audio_path];
        let (album_gain, album_peak) = album_values
            .get(&track.audio_path)
            .copied()
            .unwrap_or((-14.0 - measurement.integrated_lufs, measurement.peak_linear));
        let values = ReplayGainValues {
            track_gain_db: Some(-14.0 - measurement.integrated_lufs),
            track_peak: Some(measurement.peak_linear),
            album_gain_db: Some(album_gain),
            album_peak: Some(album_peak),
        };
        match write_replay_gain(&track.audio_path, &values) {
            Ok(()) => {
                written += 1;
                let _ = db.add_history_detailed(
                    &track.audio_path,
                    "replaygain-write",
                    None,
                    &format!(
                        "track {:+.2} dB, album {:+.2} dB",
                        values.track_gain_db.unwrap_or(0.0),
                        album_gain
                    ),
                    None,
                    undo_ref.as_deref(),
                );
            }
            Err(error) => {
                failed += 1;
                eprintln!("{}: {error}", track.audio_path);
            }
        }
    }
    Ok((written, failed))
}

fn run_replaygain(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let action = cli
        .positionals
        .first()
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "scan".to_string());
    match action.as_str() {
        "show" => {
            let files = &cli.positionals[1..];
            if files.is_empty() {
                return Err("replaygain show needs at least one audio file".to_string());
            }
            let mut failures = 0;
            let mut rows: Vec<Value> = Vec::new();
            for file in files {
                let track = match resolve_track(db, file) {
                    Ok(track) => track,
                    Err(error) => {
                        failures += 1;
                        eprintln!("{file}: {error}");
                        continue;
                    }
                };
                let stored = db
                    .track_metadata_map()
                    .unwrap_or_default()
                    .get(&track.audio_path)
                    .and_then(|m| m.loudness_lufs);
                let loudness = match stored {
                    Some(value) => value,
                    None => match measure_loudness(Path::new(&track.audio_path)) {
                        Ok(value) => {
                            let _ = db.set_track_loudness(&track.audio_path, value);
                            value
                        }
                        Err(error) => {
                            failures += 1;
                            eprintln!("{file}: {error}");
                            continue;
                        }
                    },
                };
                rows.push(json!({"file": file, "loudness_lufs": loudness, "gain_db_to_minus14": (-14.0 - loudness)}));
                if !cli.json {
                    println!(
                        "{}: {:.1} LUFS (gain {:+.1} dB to −14 LUFS)",
                        file,
                        loudness,
                        -14.0 - loudness
                    );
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
        "scan" => {
            let dirs: Vec<PathBuf> = if cli.positionals.len() > 1 {
                cli.positionals[1..].iter().map(PathBuf::from).collect()
            } else {
                vec![PathBuf::from(".")]
            };
            let tracks = scan_folders(db, &dirs, cli.json)?;
            let existing = db.track_metadata_map().unwrap_or_default();
            let selected: Vec<&Track> = if cli.limit > 0 {
                tracks.iter().take(cli.limit).collect()
            } else {
                tracks.iter().collect()
            };
            let (mut measured, mut skipped, mut failed) = (0usize, 0usize, 0usize);
            for (index, track) in selected.iter().enumerate() {
                let already = existing
                    .get(&track.audio_path)
                    .and_then(|m| m.loudness_lufs)
                    .is_some();
                if already && !cli.force {
                    skipped += 1;
                    continue;
                }
                match measure_loudness(Path::new(&track.audio_path)) {
                    Ok(lufs) => {
                        let _ = db.set_track_loudness(&track.audio_path, lufs);
                        measured += 1;
                    }
                    Err(error) => {
                        failed += 1;
                        eprintln!("{}: {error}", track.audio_path);
                    }
                }
                if !cli.json && (index + 1) % 100 == 0 {
                    println!("…{} track(s) processed", index + 1);
                }
            }
            let mut tags_written = 0usize;
            if load_settings()
                .map(|s| s.write_replaygain_tags)
                .unwrap_or(false)
                && !cli.dry_run
            {
                let owned: Vec<Track> = selected.iter().map(|t| (*t).clone()).collect();
                match write_replaygain_for_tracks(db, &owned) {
                    Ok((written, write_failed)) => {
                        tags_written = written;
                        failed += write_failed;
                    }
                    Err(error) => eprintln!("writing ReplayGain tags failed: {error}"),
                }
            }
            if cli.json {
                println!(
                    "{}",
                    json!({"scanned": selected.len(), "measured": measured, "skipped": skipped, "failed": failed, "tags_written": tags_written})
                );
            } else {
                println!("replaygain scan done: {measured} measured, {skipped} already measured, {failed} failed, {tags_written} ReplayGain tag(s) written");
            }
            Ok(if failed > 0 {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
        "write" => {
            let files = &cli.positionals[1..];
            if files.is_empty() {
                return Err(
                    "replaygain write needs at least one audio file (or an album folder's files)"
                        .to_string(),
                );
            }
            let mut tracks: Vec<Track> = Vec::new();
            let mut failures = 0usize;
            for file in files {
                let candidate = PathBuf::from(file);
                if candidate.is_dir() {
                    match scan_folders(db, &[candidate], cli.json) {
                        Ok(mut found) => tracks.append(&mut found),
                        Err(error) => {
                            failures += 1;
                            eprintln!("{file}: {error}");
                        }
                    }
                } else {
                    match resolve_track(db, file) {
                        Ok(track) => {
                            let _ = db.upsert_tracks(std::slice::from_ref(&track));
                            tracks.push(track);
                        }
                        Err(error) => {
                            failures += 1;
                            eprintln!("{file}: {error}");
                        }
                    }
                }
            }
            if cli.dry_run {
                println!("would write ReplayGain tags for {} file(s)", tracks.len());
                return Ok(ExitCode::SUCCESS);
            }
            let (written, write_failed) = write_replaygain_for_tracks(db, &tracks)?;
            let failed = failures + write_failed;
            if cli.json {
                println!(
                    "{}",
                    json!({"written": written, "failed": failed, "reference_lufs": -14.0})
                );
            } else {
                println!(
                    "wrote ReplayGain tags (track+album, −14 LUFS reference) for {written} file(s), {failed} failed"
                );
            }
            Ok(if failed > 0 {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
        other => Err(format!(
            "unknown replaygain action '{other}' (scan|show|write)"
        )),
    }
}

fn run_tag_health(cli: &Cli, db: &LibraryDb, tracks: &[Track]) -> Result<ExitCode, String> {
    let metadata = db.track_metadata_map().unwrap_or_default();
    let inputs = load_tag_health_inputs(tracks, &metadata);
    let (stats, issues) = audit_tag_health(&inputs);
    let settings = load_settings().map_err(|e| e.to_string())?;

    if !cli.apply {
        if cli.json {
            let issue_rows: Vec<Value> = issues
                .iter()
                .map(|issue| {
                    json!({
                        "audio_path": issue.audio_path,
                        "title": issue.title,
                        "artist": issue.artist,
                        "album": issue.album,
                        "category": issue.category.as_str(),
                        "field": issue.field,
                        "reason": issue.reason,
                        "is_safe": issue.is_safe,
                        "patch_fields": issue.suggested_patch.as_ref().map(|p| patch_changed_fields(p)).unwrap_or_default(),
                    })
                })
                .collect();
            println!(
                "{}",
                json!({
                    "stats": serde_json::to_value(&stats).unwrap_or(Value::Null),
                    "issues": issue_rows,
                })
            );
        } else {
            println!(
                "tag-health: {} track(s), {} with issues, {} safe fix(es)",
                stats.total_tracks, stats.tracks_with_issues, stats.safe_fixes
            );
            println!(
                "  missing fields {} · invalid {} · inconsistent albums {} · duplicate track # {}",
                stats.missing_fields,
                stats.invalid_fields,
                stats.inconsistent_albums,
                stats.duplicate_track_numbers
            );
            println!(
                "  missing covers {} · mixed covers {} · huge covers {} · low bitrate {} · no loudness {} · unreadable {}",
                stats.missing_covers,
                stats.inconsistent_covers,
                stats.oversized_covers,
                stats.low_bitrates,
                stats.missing_loudness,
                stats.unreadable_audio
            );
            let shown = if cli.limit > 0 {
                issues.iter().take(cli.limit)
            } else {
                issues.iter().take(usize::MAX)
            };
            for issue in shown {
                println!(
                    "[{} · {}] {} — {}",
                    issue.category.display_label(),
                    issue.field,
                    issue.audio_path,
                    issue.reason
                );
            }
        }
        return Ok(ExitCode::SUCCESS);
    }

    if cli.dry_run {
        let safe = issues.iter().filter(|issue| issue.is_safe).count();
        println!("would apply {safe} safe tag-health fix(es) (dry run)");
        return Ok(ExitCode::SUCCESS);
    }

    let mut affected: Vec<String> = Vec::new();
    for issue in issues.iter().filter(|issue| issue.is_safe) {
        if !affected.contains(&issue.audio_path) {
            affected.push(issue.audio_path.clone());
        }
    }
    let snapshot = cli_snapshot("tag-health fixes", &affected)?;
    let undo_ref = snapshot_ref(&snapshot);
    let (mut applied, mut failed, mut skipped) = (0usize, 0usize, 0usize);
    for issue in &issues {
        if !issue.is_safe {
            skipped += 1;
            continue;
        }
        let path = Path::new(&issue.audio_path);
        let attempt: Result<(), String> = match issue.category {
            TagHealthCategory::OversizedCover => {
                optimize_embedded_cover(path, 1000, 85).map(|_| ())
            }
            TagHealthCategory::MissingLoudness => {
                measure_loudness_detailed(path).and_then(|measurement| {
                    let _ = db.set_track_loudness(&issue.audio_path, measurement.integrated_lufs);
                    if settings.write_replaygain_tags {
                        write_replay_gain(
                            path,
                            &ReplayGainValues {
                                track_gain_db: Some(-14.0 - measurement.integrated_lufs),
                                track_peak: Some(measurement.peak_linear),
                                album_gain_db: None,
                                album_peak: None,
                            },
                        )
                        .map_err(|error| error.to_string())
                    } else {
                        Ok(())
                    }
                })
            }
            _ => match &issue.suggested_patch {
                Some(patch) => apply_tag_health_patch(path, patch),
                None => {
                    skipped += 1;
                    continue;
                }
            },
        };
        match attempt {
            Ok(()) => {
                applied += 1;
                let _ = rescan_and_upsert(db, &issue.audio_path);
                let _ = db.add_history_detailed(
                    &issue.audio_path,
                    "tag-health-fix",
                    None,
                    &format!("{} ({})", issue.category.as_str(), issue.field),
                    None,
                    undo_ref.as_deref(),
                );
            }
            Err(error) => {
                failed += 1;
                eprintln!("{}: {error}", issue.audio_path);
            }
        }
    }
    if cli.json {
        println!(
            "{}",
            json!({"applied": applied, "failed": failed, "skipped": skipped, "undo_snapshot": snapshot.as_ref().map(|p| p.to_string_lossy().into_owned())})
        );
    } else {
        println!(
            "tag-health fixes: applied {applied}, failed {failed}, skipped {skipped} unsafe issue(s) (snapshot taken first)"
        );
    }
    Ok(if failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn undo_roots() -> Result<(PathBuf, PathBuf), String> {
    let data = app_data_dir().map_err(|e| e.to_string())?;
    Ok((data.join("tag-undo"), data.join("rename-undo")))
}

fn run_history(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let (tag_root, rename_root) = undo_roots()?;
    let tracks = db.tracks().unwrap_or_default();
    let operations = list_operations(&tag_root, &rename_root, &tracks);
    let action = cli
        .positionals
        .first()
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "list".to_string());
    match action.as_str() {
        "list" | "ls" => {
            let limit = if cli.limit > 0 {
                cli.limit
            } else {
                operations.len()
            };
            let shown: Vec<_> = operations.iter().take(limit).collect();
            if cli.json {
                let rows: Vec<Value> = shown
                    .iter()
                    .enumerate()
                    .map(|(index, op)| {
                        json!({
                            "index": index + 1,
                            "kind": op.kind.as_str(),
                            "label": op.label,
                            "summary": op.summary,
                            "created_unix": op.created_unix,
                            "created": format_unix_date(op.created_unix as i64),
                            "restorable": op.restorable,
                        })
                    })
                    .collect();
                println!("{}", json!({"operations": rows}));
            } else if shown.is_empty() {
                println!("nothing to restore yet (tag snapshots, renames, and lyrics versions will appear here)");
            } else {
                for (index, op) in shown.iter().enumerate() {
                    println!(
                        "{}. [{}] {} — {} · {}",
                        index + 1,
                        op.kind.display_label(),
                        op.label,
                        op.summary,
                        format_unix_date(op.created_unix as i64)
                    );
                }
                println!("restore one with: history restore <n>");
            }
            Ok(ExitCode::SUCCESS)
        }
        "restore" => {
            let Some(spec) = cli.positionals.get(1) else {
                return Err("history restore needs a number from `history list`".to_string());
            };
            let n: usize = spec
                .parse()
                .map_err(|_| format!("history restore needs a number, got '{spec}'"))?;
            let Some(record) = operations.get(n.saturating_sub(1)) else {
                return Err(format!(
                    "no operation #{n} ({} available)",
                    operations.len()
                ));
            };
            if cli.dry_run {
                println!(
                    "would restore: [{}] {} — {}",
                    record.kind.display_label(),
                    record.label,
                    record.summary
                );
                return Ok(ExitCode::SUCCESS);
            }
            let mut tag_entries: Vec<lyrics_core::TagSnapshotEntry> = Vec::new();
            let mut rename_entries: Vec<lyrics_core::RenameUndoEntry> = Vec::new();
            let affected: Vec<String> = match record.kind {
                lyrics_core::OperationKind::TagSnapshot => {
                    if let Ok(snap) = lyrics_core::load_tag_snapshot(Path::new(&record.token)) {
                        tag_entries = snap.entries;
                        tag_entries
                            .iter()
                            .map(|entry| entry.audio_path.clone())
                            .collect()
                    } else {
                        Vec::new()
                    }
                }
                lyrics_core::OperationKind::RenameUndo => {
                    if let Ok(entries) = lyrics_core::load_rename_undo(Path::new(&record.token)) {
                        rename_entries = entries;
                        rename_entries
                            .iter()
                            .map(|entry| entry.old_path.clone())
                            .collect()
                    } else {
                        Vec::new()
                    }
                }
                lyrics_core::OperationKind::LyricsVersion => Vec::new(),
            };
            let summary = restore_operation(record)?;
            for path in &affected {
                let _ = rescan_and_upsert(db, path);
            }
            for entry in &tag_entries {
                persist_tag_write(
                    db,
                    &entry.audio_path,
                    Path::new(&entry.audio_path),
                    &entry.tags,
                    "history-restore",
                    "Restored tag snapshot",
                    None,
                );
            }
            for entry in &rename_entries {
                let old_lrc = Path::new(&entry.old_path).with_extension("lrc");
                let _ = db.rename_track_path(
                    &entry.new_path,
                    &entry.old_path,
                    &old_lrc.to_string_lossy(),
                );
                let _ = rescan_and_upsert(db, &entry.old_path);
            }
            if cli.json {
                println!(
                    "{}",
                    json!({"restored": true, "kind": record.kind.as_str(), "summary": summary})
                );
            } else {
                println!("{summary}");
            }
            Ok(ExitCode::SUCCESS)
        }
        other => Err(format!(
            "unknown history action '{other}' (list|restore <n>)"
        )),
    }
}

fn cover_candidates_for(
    db: &LibraryDb,
    track: &Track,
) -> Result<(Vec<lyrics_core::CoverCandidate>, AudioTags), String> {
    let _ = db;
    let tags = read_tags(&track.audio_path).unwrap_or_default();
    let mut candidates: Vec<lyrics_core::CoverCandidate> = Vec::new();
    if let Some(folder) = lyrics_core::folder_cover_candidate(Path::new(&track.audio_path)) {
        candidates.push(folder);
    }
    let artist = if tags.artist.trim().is_empty() {
        &track.artist
    } else {
        &tags.artist
    };
    let album = if tags.album.trim().is_empty() {
        &track.album
    } else {
        &tags.album
    };
    let token = load_settings().map(|s| s.discogs_token).unwrap_or_default();
    candidates.extend(fetch_cover_candidates(artist, album, &token)?);
    Ok((candidates, tags))
}

fn run_covers_fetch(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let inputs: Vec<String> = cli.positionals.iter().skip(1).cloned().collect();
    let tracks = if inputs.is_empty() {
        db.tracks().map_err(|e| e.to_string())?
    } else {
        expand_audio_tracks(db, &inputs)?
    };
    let album_filter = cli
        .album
        .as_deref()
        .map(lyrics_core::matching::normalize_title)
        .filter(|value| !value.is_empty());
    let artist_filter = cli
        .artist
        .as_deref()
        .map(lyrics_core::matching::normalize_title)
        .filter(|value| !value.is_empty());
    let query_filter = cli
        .query
        .as_deref()
        .map(lyrics_core::matching::normalize_title)
        .filter(|value| !value.is_empty());
    let mut groups: std::collections::BTreeMap<String, Vec<Track>> =
        std::collections::BTreeMap::new();
    for track in tracks {
        if track.album.trim().is_empty() {
            continue;
        }
        if let Some(filter) = &album_filter {
            if !lyrics_core::matching::normalize_title(&track.album).contains(filter) {
                continue;
            }
        }
        if let Some(filter) = &artist_filter {
            if !lyrics_core::matching::normalize_title(&track.artist).contains(filter) {
                continue;
            }
        }
        if let Some(filter) = &query_filter {
            let hay = lyrics_core::matching::normalize_title(&format!(
                "{} {}",
                track.album, track.artist
            ));
            if !hay.contains(filter) {
                continue;
            }
        }
        groups.entry(track.album.clone()).or_default().push(track);
    }
    struct CoverAlbumWork {
        album: String,
        artist: String,
        tracks: Vec<Track>,
    }
    let mut work: Vec<CoverAlbumWork> = Vec::new();
    let mut skipped = 0usize;
    for (album, group) in groups {
        let album_artist = group
            .iter()
            .find_map(|track| {
                let tags = read_tags(&track.audio_path).unwrap_or_default();
                let value = tags.album_artist.trim();
                (!value.is_empty()).then(|| value.to_string())
            })
            .unwrap_or_else(|| most_common_artist(&group));
        if let Some(filter) = &artist_filter {
            let matches_artist = lyrics_core::matching::normalize_title(&album_artist)
                .contains(filter)
                || group.iter().any(|track| {
                    lyrics_core::matching::normalize_title(&track.artist).contains(filter)
                });
            if !matches_artist {
                continue;
            }
        }
        let needs_cover = cli.all
            || group.iter().all(|track| {
                read_tags(&track.audio_path)
                    .map(|tags| tags.cover.is_none())
                    .unwrap_or(true)
                    && folder_cover_art(Path::new(&track.audio_path)).is_none()
            });
        if !needs_cover {
            skipped += 1;
            continue;
        }
        work.push(CoverAlbumWork {
            album,
            artist: album_artist,
            tracks: group,
        });
    }
    let work: Vec<CoverAlbumWork> = work
        .into_iter()
        .skip(cli.offset)
        .take(if cli.limit > 0 { cli.limit } else { usize::MAX })
        .collect();
    let settings = load_settings().unwrap_or_default();
    let credentials = AlbumSourceCredentials::from_settings(&settings);
    let sources = active_cover_sources(&credentials);
    let source_labels: Vec<&str> = sources.iter().map(|s| cover_source_label(s)).collect();
    if work.is_empty() {
        if cli.json {
            println!(
                "{}",
                json!({
                    "dry_run": cli.dry_run,
                    "total_albums": 0,
                    "filled": 0,
                    "not_found": 0,
                    "errors": 0,
                    "skipped": skipped,
                    "files_written": 0,
                    "albums": [],
                })
            );
        } else {
            println!(
                "no albums need covers ({skipped} already have one; sources: {})",
                source_labels.join(", ")
            );
        }
        return Ok(ExitCode::SUCCESS);
    }
    let all_paths: Vec<String> = work
        .iter()
        .flat_map(|item| item.tracks.iter().map(|track| track.audio_path.clone()))
        .collect();
    let snapshot = if cli.dry_run {
        None
    } else {
        cli_snapshot("cover-fetch", &all_paths)?
    };
    let undo_ref = snapshot_ref(&snapshot);
    let mut source_failures: HashMap<&'static str, u32> = HashMap::new();
    let mut filled = 0usize;
    let mut not_found = 0usize;
    let mut errors = 0usize;
    let mut files_written = 0usize;
    let mut rows: Vec<Value> = Vec::new();
    for item in &work {
        let allowed: Vec<&'static str> = sources
            .iter()
            .copied()
            .filter(|source| source_failures.get(source).copied().unwrap_or(0) < 4)
            .collect();
        if allowed.is_empty() {
            errors += 1;
            rows.push(json!({
                "album": item.album,
                "artist": item.artist,
                "status": "error",
                "detail": "every cover source failed earlier in this run",
            }));
            continue;
        }
        let result = fetch_cover_art_sources(&item.artist, &item.album, &credentials, &allowed);
        for attempt in &result.attempts {
            if attempt.outcome.is_ok() {
                source_failures.remove(attempt.source);
            } else {
                *source_failures.entry(attempt.source).or_insert(0) += 1;
            }
        }
        if let Some((source, bytes)) = result.best() {
            let label = cover_source_label(source);
            if cli.dry_run {
                filled += 1;
                rows.push(json!({
                    "album": item.album,
                    "artist": item.artist,
                    "status": "would-fill",
                    "source": label,
                    "bytes": bytes.len(),
                    "files": item.tracks.len(),
                }));
                if !cli.json {
                    println!(
                        "would fill {} — {} from {} ({} bytes, {} file(s))",
                        item.album,
                        item.artist,
                        label,
                        bytes.len(),
                        item.tracks.len()
                    );
                }
            } else {
                let data = bytes.to_vec();
                let mut written = 0usize;
                for track in &item.tracks {
                    if write_tags_patch(
                        &track.audio_path,
                        &lyrics_core::TagPatch::default(),
                        &CoverAction::Replace { data: data.clone() },
                    )
                    .is_ok()
                    {
                        written += 1;
                        let _ = rescan_and_upsert(db, &track.audio_path);
                        let _ = db.add_history_detailed(
                            &track.audio_path,
                            "cover-fetch",
                            None,
                            &format!("{label}: {} — {}", item.artist, item.album),
                            None,
                            undo_ref.as_deref(),
                        );
                    }
                }
                if written > 0 {
                    filled += 1;
                    files_written += written;
                    rows.push(json!({
                        "album": item.album,
                        "artist": item.artist,
                        "status": "filled",
                        "source": label,
                        "files": written,
                    }));
                    if !cli.json {
                        println!(
                            "filled {} — {} from {} ({} file(s))",
                            item.album, item.artist, label, written
                        );
                    }
                } else {
                    errors += 1;
                    rows.push(json!({
                        "album": item.album,
                        "artist": item.artist,
                        "status": "error",
                        "source": label,
                        "detail": "could not embed the cover into any file",
                    }));
                }
            }
        } else if result.all_not_found() {
            not_found += 1;
            rows.push(json!({
                "album": item.album,
                "artist": item.artist,
                "status": "not-found",
                "sources": allowed.iter().map(|source| cover_source_label(source)).collect::<Vec<_>>(),
            }));
            if !cli.json {
                println!("not found: {} — {}", item.album, item.artist);
            }
        } else {
            errors += 1;
            let details: Vec<String> = result
                .attempts
                .iter()
                .filter_map(|attempt| match &attempt.outcome {
                    Err(error) => Some(format!("{}: {error}", cover_source_label(attempt.source))),
                    _ => None,
                })
                .collect();
            rows.push(json!({
                "album": item.album,
                "artist": item.artist,
                "status": "error",
                "detail": details.join(" · "),
            }));
            if !cli.json {
                eprintln!("{} — {}: {}", item.album, item.artist, details.join(" · "));
            }
        }
    }
    if cli.json {
        println!(
            "{}",
            json!({
                "dry_run": cli.dry_run,
                "total_albums": work.len(),
                "filled": filled,
                "not_found": not_found,
                "errors": errors,
                "skipped": skipped,
                "files_written": files_written,
                "sources": source_labels,
                "undo_snapshot": snapshot.as_ref().map(|path| path.to_string_lossy().into_owned()),
                "albums": rows,
            })
        );
    } else {
        println!(
            "cover fetch: {filled} filled, {not_found} not found, {errors} errors, {skipped} already covered ({} file(s) written){}",
            files_written,
            if cli.dry_run { " (dry run)" } else { "" }
        );
    }
    Ok(if errors > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn run_covers(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let first = cli.positionals.first().map(|s| s.to_ascii_lowercase());
    let action = match first.as_deref() {
        Some("apply") => "apply",
        Some("optimize") => "optimize",
        Some("extract") => "extract",
        Some("fetch") | Some("missing") | Some("album") => "fetch",
        Some("list") | Some("ls") | None => "list",
        Some(_) => "list",
    };
    match action {
        "fetch" => run_covers_fetch(cli, db),
        "apply" => {
            let (Some(file), Some(spec)) = (cli.positionals.get(1), cli.positionals.get(2)) else {
                return Err("covers apply needs <file> <candidate-number>".to_string());
            };
            let n: usize = spec
                .parse()
                .map_err(|_| format!("candidate number must be a number, got '{spec}'"))?;
            let track = resolve_track(db, file)?;
            let _ = db.upsert_tracks(std::slice::from_ref(&track));
            let (candidates, _) = cover_candidates_for(db, &track)?;
            let Some(candidate) = candidates.get(n.saturating_sub(1)) else {
                return Err(format!(
                    "candidate {n} out of range ({} available)",
                    candidates.len()
                ));
            };
            if cli.dry_run {
                println!(
                    "would apply cover #{} [{}] {}",
                    n, candidate.source, candidate.label
                );
                return Ok(ExitCode::SUCCESS);
            }
            let snapshot = cli_snapshot("cover-manager", std::slice::from_ref(&track.audio_path))?;
            replace_embedded_cover(&track.audio_path, &candidate.bytes)?;
            let _ = rescan_and_upsert(db, &track.audio_path);
            let _ = db.add_history_detailed(
                &track.audio_path,
                "cover-apply",
                None,
                &format!("{}: {}", candidate.source, candidate.label),
                None,
                snapshot_ref(&snapshot).as_deref(),
            );
            println!(
                "applied cover #{} [{}] {} to {}",
                n, candidate.source, candidate.label, track.audio_path
            );
            Ok(ExitCode::SUCCESS)
        }
        "extract" => {
            let Some(file) = cli.positionals.get(1) else {
                return Err("covers extract needs <file> [out path]".to_string());
            };
            let track = resolve_track(db, file)?;
            let bytes = read_cover_bytes(&track.audio_path)
                .or_else(|| folder_cover_art(Path::new(&track.audio_path)));
            let Some(bytes) = bytes.filter(|b| !b.is_empty()) else {
                return Err(format!("no cover art in {}", track.audio_path));
            };
            let extension = match sniff_image_mime(&bytes) {
                Some("image/png") => "png",
                Some("image/webp") => "webp",
                Some("image/gif") => "gif",
                Some("image/bmp") => "bmp",
                _ => "jpg",
            };
            let destination = cli
                .positionals
                .get(2)
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    Path::new(&track.audio_path)
                        .parent()
                        .unwrap_or_else(|| Path::new("."))
                        .join(format!("cover.{extension}"))
                });
            if cli.dry_run {
                println!(
                    "would extract {} bytes of cover art to {}",
                    bytes.len(),
                    destination.display()
                );
                return Ok(ExitCode::SUCCESS);
            }
            std::fs::write(&destination, &bytes)
                .map_err(|e| format!("could not write {}: {e}", destination.display()))?;
            println!(
                "extracted {} bytes of cover art to {}",
                bytes.len(),
                destination.display()
            );
            Ok(ExitCode::SUCCESS)
        }
        "optimize" => {
            let files: Vec<String> = cli.positionals.iter().skip(1).cloned().collect();
            if files.is_empty() {
                return Err("covers optimize needs at least one audio file".to_string());
            }
            let mut tracks: Vec<Track> = Vec::new();
            let mut failed = 0usize;
            for file in &files {
                match resolve_track(db, file) {
                    Ok(track) => tracks.push(track),
                    Err(error) => {
                        failed += 1;
                        eprintln!("{file}: {error}");
                    }
                }
            }
            if cli.dry_run {
                println!("would optimize covers for {} file(s)", tracks.len());
                return Ok(ExitCode::SUCCESS);
            }
            let paths: Vec<String> = tracks.iter().map(|t| t.audio_path.clone()).collect();
            let snapshot = cli_snapshot("cover-optimize", &paths)?;
            let undo_ref = snapshot_ref(&snapshot);
            let mut rows: Vec<Value> = Vec::new();
            let mut total_saved: u64 = 0;
            for track in &tracks {
                match optimize_embedded_cover(&track.audio_path, 1000, 85) {
                    Ok(saved) => {
                        if let Some(saved) = saved {
                            total_saved += saved;
                            let _ = rescan_and_upsert(db, &track.audio_path);
                            let _ = db.add_history_detailed(
                                &track.audio_path,
                                "cover-optimize",
                                None,
                                &format!("saved {}", lyrics_core::format_size(saved)),
                                None,
                                undo_ref.as_deref(),
                            );
                        }
                        rows.push(
                            json!({"file": track.audio_path, "saved_bytes": saved.unwrap_or(0)}),
                        );
                    }
                    Err(error) => {
                        failed += 1;
                        eprintln!("{}: {error}", track.audio_path);
                    }
                }
            }
            if cli.json {
                println!(
                    "{}",
                    json!({"results": rows, "total_saved_bytes": total_saved, "failed": failed})
                );
            } else {
                println!(
                    "optimized {} cover(s), saved {} total",
                    rows.len(),
                    lyrics_core::format_size(total_saved)
                );
            }
            Ok(if failed > 0 {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
        _ => {
            let file_index = if matches!(first.as_deref(), Some("list") | Some("ls")) {
                1
            } else {
                0
            };
            let Some(file) = cli.positionals.get(file_index) else {
                return Err("covers needs an audio file (see --help)".to_string());
            };
            let track = resolve_track(db, file)?;
            let (candidates, tags) = cover_candidates_for(db, &track)?;
            if cli.json {
                let rows: Vec<Value> = candidates
                    .iter()
                    .enumerate()
                    .map(|(index, candidate)| {
                        json!({
                            "index": index + 1,
                            "source": candidate.source,
                            "label": candidate.label,
                            "artist": candidate.artist,
                            "album": candidate.album,
                            "year": candidate.year,
                            "info": candidate.info.as_ref().map(|info| json!({
                                "mime_type": info.mime_type,
                                "size_bytes": info.size_bytes,
                                "width": info.width,
                                "height": info.height,
                                "picture_type": info.picture_type,
                            })),
                        })
                    })
                    .collect();
                println!(
                    "{}",
                    json!({
                        "file": track.audio_path,
                        "embedded_cover": tags.cover.as_ref().map(|c| c.display_text()),
                        "candidates": rows,
                    })
                );
            } else {
                match &tags.cover {
                    Some(cover) => println!("embedded: {}", cover.display_text()),
                    None => println!("embedded: none"),
                }
                if candidates.is_empty() {
                    println!("no cover candidates found");
                }
                for (index, candidate) in candidates.iter().enumerate() {
                    println!(
                        "{}. [{}] {}{}",
                        index + 1,
                        candidate.source,
                        candidate.label,
                        match &candidate.info {
                            Some(info) => format!(" — {}", info.display_text()),
                            None => String::new(),
                        }
                    );
                }
                println!("apply one with: covers apply <file> <n>");
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn run_release_tag(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    if cli.positionals.is_empty() {
        return Err("release-tag needs at least one audio file".to_string());
    }
    let mut tracks: Vec<Track> = Vec::new();
    let mut locals: Vec<MusicBrainzReleaseLocalTrack> = Vec::new();
    for file in &cli.positionals {
        let track = resolve_track(db, file)?;
        let _ = db.upsert_tracks(std::slice::from_ref(&track));
        let tags = read_tags(&track.audio_path).unwrap_or_default();
        locals.push(MusicBrainzReleaseLocalTrack {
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
        });
        tracks.push(track);
    }
    let release = match &cli.release_id {
        Some(id) => fetch_musicbrainz_release(id)?,
        None => {
            let artist = cli
                .artist
                .clone()
                .unwrap_or_else(|| locals.first().map(|l| l.artist.clone()).unwrap_or_default());
            let album = cli
                .album
                .clone()
                .unwrap_or_else(|| locals.first().map(|l| l.album.clone()).unwrap_or_default());
            let summaries = search_musicbrainz_releases(&artist, &album)?;
            if summaries.is_empty() {
                return Err(format!(
                    "no MusicBrainz release found for '{artist} — {album}'"
                ));
            }
            if summaries.len() > 1 {
                eprintln!("multiple releases match; pick one with --release-id:");
                for (index, summary) in summaries.iter().enumerate() {
                    eprintln!(
                        "  {}. {} [{}]",
                        index + 1,
                        summary.display_text(),
                        summary.id
                    );
                }
                return Err("ambiguous release — rerun with --release-id <id>".to_string());
            }
            fetch_musicbrainz_release(&summaries[0].id)?
        }
    };
    let plan = plan_musicbrainz_release(&release, &locals);
    let matched: Vec<_> = plan
        .iter()
        .filter(|m| m.release_track_index.is_some())
        .collect();
    if !cli.apply || cli.dry_run {
        if cli.json {
            let rows: Vec<Value> = plan
                .iter()
                .map(|m| {
                    json!({
                        "path": locals[m.local_index].path,
                        "matched": m.release_track_index.is_some(),
                        "score": m.score,
                        "summary": m.summary,
                    })
                })
                .collect();
            println!(
                "{}",
                json!({
                    "release": {"id": release.summary.id, "title": release.summary.title, "artist": release.summary.artist},
                    "matched": matched.len(),
                    "total": locals.len(),
                    "matches": rows,
                })
            );
        } else {
            println!(
                "release: {} [{}] — {} track(s), {} matched of {}",
                release.summary.display_text(),
                release.summary.id,
                release.tracks.len(),
                matched.len(),
                locals.len()
            );
            for m in &plan {
                println!("  {}", m.summary);
            }
            if !cli.apply {
                println!("apply with --apply (confident matches only)");
            }
        }
        return Ok(ExitCode::SUCCESS);
    }
    let paths: Vec<String> = matched
        .iter()
        .map(|m| locals[m.local_index].path.clone())
        .collect();
    let snapshot = cli_snapshot("release-tag", &paths)?;
    let undo_ref = snapshot_ref(&snapshot);
    let cover_bytes: Option<Vec<u8>> = if cli.fetch_cover {
        let found = fetch_cover_art(&release.summary.artist, &release.summary.title)?;
        Some(found.ok_or("no cover art found for this release on MusicBrainz")?)
    } else {
        None
    };
    let mut applied = 0usize;
    let mut failed = 0usize;
    for m in &matched {
        let path = &locals[m.local_index].path;
        let cover = match &cover_bytes {
            Some(data) => CoverAction::Replace { data: data.clone() },
            None => CoverAction::Keep,
        };
        match write_tags_patch(path, &m.patch, &cover) {
            Ok(_) => {
                applied += 1;
                let _ = rescan_and_upsert(db, path);
                let _ = db.add_history_detailed(
                    path,
                    "release-tag",
                    None,
                    &m.summary,
                    None,
                    undo_ref.as_deref(),
                );
            }
            Err(error) => {
                failed += 1;
                eprintln!("{path}: {error}");
            }
        }
    }
    println!("applied release tags to {applied} file(s), {failed} failed");
    Ok(if failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn run_organize(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let Some(root_spec) = cli
        .dest
        .clone()
        .or_else(|| cli.positionals.first().cloned())
    else {
        return Err("organize needs a root folder (or --dest <root>)".to_string());
    };
    let Some(template) = &cli.template else {
        return Err(
            "organize needs --template, e.g. --template '{album-artist}/{album}/{track} - {title}'"
                .to_string(),
        );
    };
    let root_input = PathBuf::from(&root_spec);
    let root = std::fs::canonicalize(&root_input).unwrap_or(root_input);
    let tracks = db.tracks().map_err(|e| e.to_string())?;
    let mut items: Vec<OrganizeItem> = Vec::new();
    for track in &tracks {
        if !Path::new(&track.audio_path).starts_with(&root) {
            continue;
        }
        let tags = read_tags(&track.audio_path).unwrap_or_else(|_| AudioTags {
            title: track.title.clone(),
            artist: track.artist.clone(),
            album: track.album.clone(),
            ..Default::default()
        });
        items.push(OrganizeItem {
            old_path: PathBuf::from(&track.audio_path),
            tags,
        });
    }
    if items.is_empty() {
        return Err(format!("no library tracks under {}", root.display()));
    }
    let plan = plan_organize(&items, &root, template);
    let movable = plan
        .iter()
        .filter(|p| p.error.is_none() && p.old_path != p.new_path)
        .count();
    if !cli.apply || cli.dry_run {
        if cli.json {
            let rows: Vec<Value> = plan
                .iter()
                .map(|p| json!({"old": p.old_path.to_string_lossy(), "new": p.new_path.to_string_lossy(), "error": p.error}))
                .collect();
            println!(
                "{}",
                json!({"root": root.to_string_lossy(), "template": template, "files": items.len(), "movable": movable, "plan": rows})
            );
        } else {
            println!(
                "organize preview: {} file(s) under {}, {} would move",
                items.len(),
                root.display(),
                movable
            );
            for p in &plan {
                match &p.error {
                    Some(error) => println!("  ERROR {}: {error}", p.old_path.display()),
                    None => {
                        if p.old_path != p.new_path {
                            println!("  {} -> {}", p.old_path.display(), p.new_path.display());
                        }
                    }
                }
            }
            if !cli.apply {
                println!("apply with --apply (undoable via history restore / Undo Rename)");
            }
        }
        return Ok(ExitCode::SUCCESS);
    }
    let (moved, failures) = lyrics_core::apply_organize_plan(&plan);
    let mut undo_ref: Option<String> = None;
    if !moved.is_empty() {
        let undo_root = app_data_dir()
            .map_err(|e| e.to_string())?
            .join("rename-undo");
        std::fs::create_dir_all(&undo_root).map_err(|e| e.to_string())?;
        if let Ok(dir) = save_rename_undo(&undo_root, &moved) {
            undo_ref = dir
                .file_name()
                .map(|name| name.to_string_lossy().into_owned());
        }
    }
    for (old, new) in &moved {
        let new_lrc = Path::new(new).with_extension("lrc");
        let _ = db.rename_track_path(old, new, &new_lrc.to_string_lossy());
        let _ = db.add_history_detailed(
            new,
            "organize",
            None,
            &format!("{old} -> {new}"),
            None,
            undo_ref.as_deref(),
        );
    }
    if cli.json {
        println!(
            "{}",
            json!({"moved": moved.len(), "failed": failures.len(), "undo_ref": undo_ref})
        );
    } else {
        println!(
            "organized: moved {} file(s), {} failed{}",
            moved.len(),
            failures.len(),
            undo_ref
                .as_ref()
                .map(|r| format!(" (undo manifest {r})"))
                .unwrap_or_default()
        );
        for failure in &failures {
            eprintln!("{failure}");
        }
    }
    Ok(if failures.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn run_insights(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let tracks = db.tracks().map_err(|e| e.to_string())?;
    let metadata = db.track_metadata_map().unwrap_or_default();
    let favorites: HashSet<String> = db
        .favorite_paths()
        .unwrap_or_default()
        .into_iter()
        .collect();
    let events = db.play_events().unwrap_or_default();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|age| age.as_secs() as i64)
        .unwrap_or(0);
    let insights = compute_insights(&tracks, &metadata, &favorites, &events, now);
    if cli.json {
        println!("{}", serde_json::to_value(&insights).unwrap_or(Value::Null));
        return Ok(ExitCode::SUCCESS);
    }
    let track_by_path: HashMap<&str, &Track> =
        tracks.iter().map(|t| (t.audio_path.as_str(), t)).collect();
    println!(
        "{} track(s) · {} play(s) · {} track(s) played · {} never played",
        insights.total_tracks,
        insights.total_plays,
        insights.unique_tracks_played,
        insights.never_played
    );
    println!(
        "last 30 days: {} play(s) · active days: {} · current streak: {} day(s) · ≈{:.0} min of audio",
        insights.plays_last_30_days,
        insights.active_days,
        insights.current_streak_days,
        insights.estimated_minutes
    );
    let section = |title: &str, rows: &[lyrics_core::InsightRank]| {
        if rows.is_empty() {
            return;
        }
        println!("\n{title}:");
        for row in rows {
            println!("  {} play(s) · {}", row.plays, row.label);
        }
    };
    section("Top tracks", &insights.top_tracks);
    section("Top artists", &insights.top_artists);
    section("Top albums", &insights.top_albums);
    section("Top genres", &insights.top_genres);
    section("Top decades", &insights.top_decades);
    if !insights.forgotten_favorites.is_empty() {
        println!("\nForgotten favorites (favorited, never played):");
        for path in &insights.forgotten_favorites {
            match track_by_path.get(path.as_str()) {
                Some(track) => println!("  {} — {}", track.artist, track.title),
                None => println!("  {path}"),
            }
        }
    }
    if !insights.unplayed_albums.is_empty() {
        println!("\nUnplayed albums:");
        for album in &insights.unplayed_albums {
            println!("  {album}");
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn run_media_report(cli: &Cli, db: &LibraryDb, tracks: &[Track]) -> Result<ExitCode, String> {
    let metadata = db.track_metadata_map().unwrap_or_default();
    let inputs = load_media_server_inputs(tracks, &metadata);
    let report = media_server_report(&inputs);
    if let Some(destination) = &cli.export_path {
        let body = serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_string());
        std::fs::write(destination, body)
            .map_err(|e| format!("could not write {destination}: {e}"))?;
        println!(
            "wrote media-server report for {} track(s) to {destination}",
            report.total
        );
        return Ok(ExitCode::SUCCESS);
    }
    if cli.json {
        println!("{}", serde_json::to_value(&report).unwrap_or(Value::Null));
        return Ok(ExitCode::SUCCESS);
    }
    println!(
        "media-server readiness: {}/{} ready",
        report.ready, report.total
    );
    println!(
        "  missing tags {} · missing covers {} · no lyrics {} · plain lyrics {} · no ReplayGain {}",
        report.missing_tags,
        report.missing_covers,
        report.missing_lyrics,
        report.plain_lyrics,
        report.missing_replay_gain
    );
    let shown = if cli.limit > 0 {
        report.issues.iter().take(cli.limit)
    } else {
        report.issues.iter().take(usize::MAX)
    };
    for issue in shown {
        println!(
            "{} — {}: {}",
            issue.artist,
            issue.title,
            issue.problems.join("; ")
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn run_autosync(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let Some(file) = cli.positionals.first() else {
        return Err("autosync needs an audio file path".to_string());
    };
    let track = resolve_track(db, file)?;
    let _ = db.upsert_tracks(std::slice::from_ref(&track));
    let settings = load_settings().map_err(|e| e.to_string())?;

    let sidecar = PathBuf::from(&track.lrc_path);
    let plain_text = if sidecar.is_file() {
        std::fs::read_to_string(&sidecar)
            .map_err(|e| format!("could not read {}: {e}", sidecar.display()))?
    } else if let Some(embedded) = embedded_lyrics(Path::new(&track.audio_path)) {
        embedded
    } else {
        return Err(format!(
            "no lyrics found for {file} (no .lrc sidecar or embedded lyrics)"
        ));
    };
    let plain = plain_lines_from_text(&plain_text);
    if plain.is_empty() {
        return Err("the lyrics file has no usable lines".to_string());
    }
    let reference_text = match &cli.reference {
        Some(reference) => std::fs::read_to_string(reference)
            .map_err(|e| format!("could not read reference {reference}: {e}"))?,
        None => {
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
            let synced: Vec<&ScoredCandidate> = scored
                .iter()
                .filter(|c| c.candidate.synced.is_some())
                .collect();
            let Some(selected) = synced.get(cli.rank.saturating_sub(1)) else {
                return Err(format!(
                    "no timed provider candidate at rank {} ({} available)",
                    cli.rank,
                    synced.len()
                ));
            };
            selected
                .candidate
                .synced
                .clone()
                .expect("filtered to synced candidates")
        }
    };
    let reference_lines = lyrics_core::parse_lines(&reference_text);
    if reference_lines.len() < 3 {
        return Err("the reference lyrics have too few timestamps to transfer".to_string());
    }
    let mut metadata = lyrics_core::parse_metadata(&plain_text);
    if metadata.title.is_none() {
        metadata.title = Some(track.title.clone());
    }
    if metadata.artist.is_none() {
        metadata.artist = Some(track.artist.clone());
    }
    if metadata.album.is_none() && !track.album.trim().is_empty() {
        metadata.album = Some(track.album.clone());
    }
    let offset_seconds = cli.offset_ms.unwrap_or(0) as f64 / 1000.0;
    let result = if let Some(anchors_spec) = &cli.anchors {
        let mut anchors: Vec<(usize, f64)> = Vec::new();
        for token in anchors_spec.split(',') {
            let token = token.trim();
            if token.is_empty() {
                continue;
            }
            let (index, secs) = token
                .split_once(':')
                .ok_or_else(|| format!("anchor '{token}' must look like lineIndex:seconds"))?;
            anchors.push((
                index
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| format!("anchor index '{index}' is not a number"))?,
                secs.trim()
                    .parse::<f64>()
                    .map_err(|_| format!("anchor seconds '{secs}' is not a number"))?,
            ));
        }
        let matches = align_plain_lines(&plain, &reference_lines);
        let pairs: Vec<(f64, f64)> = anchors
            .iter()
            .filter_map(|(plain_index, target_secs)| {
                matches
                    .iter()
                    .find(|(matched_plain, _, _)| matched_plain == plain_index)
                    .map(|(_, ref_index, _)| {
                        (reference_lines[*ref_index].timestamp_seconds, *target_secs)
                    })
            })
            .collect();
        if pairs.len() < 2 {
            return Err(
                "need at least 2 --anchors that line up with the reference lyrics".to_string(),
            );
        }
        let (scale, fit_offset) = fit_affine_transfer(&pairs);
        let adjusted: Vec<lyrics_core::LrcLine> = reference_lines
            .iter()
            .map(|line| lyrics_core::LrcLine {
                timestamp_seconds: line.timestamp_seconds * scale + fit_offset,
                text: line.text.clone(),
                words: Vec::new(),
            })
            .collect();
        auto_sync_lines(&plain, &adjusted, &metadata, None, offset_seconds)
    } else {
        auto_sync_lines(
            &plain,
            &reference_lines,
            &metadata,
            track.duration_seconds,
            offset_seconds,
        )
    };
    if cli.dry_run {
        if cli.json {
            let preview: Vec<Value> = result
                .lines
                .iter()
                .take(10)
                .map(|line| json!({"timestamp_seconds": line.timestamp_seconds, "text": line.text}))
                .collect();
            println!(
                "{}",
                json!({
                    "file": file,
                    "matched": result.matched,
                    "total": result.total,
                    "confidence": result.confidence,
                    "scale": result.scale,
                    "offset_seconds": result.offset_seconds,
                    "preview": preview,
                })
            );
        } else {
            println!(
                "autosync preview: matched {}/{} lines (confidence {:.0}%), tempo scale {:.3}, offset {:+.2}s",
                result.matched,
                result.total,
                result.confidence * 100.0,
                result.scale,
                result.offset_seconds
            );
            for line in result.lines.iter().take(10) {
                println!("[{:06.2}] {}", line.timestamp_seconds, line.text);
            }
            println!("(dry run — nothing written; drop --dry-run to save)");
        }
        return Ok(ExitCode::SUCCESS);
    }
    let updated = write_lyrics_for_track(db, &track, &result.lrc_text, None, &settings)?;
    let _ = db.add_history(
        &updated.audio_path,
        "autosync",
        None,
        &format!(
            "matched {}/{} lines, confidence {:.0}%",
            result.matched,
            result.total,
            result.confidence * 100.0
        ),
    );
    if cli.json {
        println!(
            "{}",
            json!({
                "file": file,
                "written": updated.lrc_path,
                "matched": result.matched,
                "total": result.total,
                "confidence": result.confidence,
                "scale": result.scale,
                "offset_seconds": result.offset_seconds,
            })
        );
    } else {
        println!(
            "auto-synced {} (matched {}/{} lines, confidence {:.0}%) -> {}",
            file,
            result.matched,
            result.total,
            result.confidence * 100.0,
            updated.lrc_path
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn expand_audio_tracks(db: &LibraryDb, inputs: &[String]) -> Result<Vec<Track>, String> {
    let mut files: Vec<PathBuf> = Vec::new();
    for input in inputs {
        let path = PathBuf::from(input);
        if path.is_dir() {
            let start = files.len();
            lyrics_core::collect_audio_paths(&path, &mut files)
                .map_err(|error| format!("could not read {}: {error:?}", path.display()))?;
            files[start..].sort();
        } else if path.is_file() {
            files.push(path);
        } else {
            return Err(format!("audio file or folder not found: {input}"));
        }
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut tracks: Vec<Track> = Vec::new();
    for file in files {
        let file_string = file.to_string_lossy().into_owned();
        match resolve_track(db, &file_string) {
            Ok(track) => {
                if seen.insert(track.audio_path.clone()) {
                    tracks.push(track);
                }
            }
            Err(error) => eprintln!("{file_string}: {error}"),
        }
    }
    Ok(tracks)
}

fn most_common_artist(tracks: &[Track]) -> String {
    let mut counts: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for track in tracks {
        let artist = track.artist.trim();
        if !artist.is_empty() {
            *counts.entry(artist).or_insert(0) += 1;
        }
    }
    counts
        .into_iter()
        .max_by_key(|(_, count)| *count)
        .map(|(artist, _)| artist.to_string())
        .unwrap_or_default()
}

fn tag_patch_json(patch: &lyrics_core::TagPatch) -> Value {
    let mut map = serde_json::Map::new();
    if let Some(value) = &patch.title {
        map.insert("title".to_string(), json!(value));
    }
    if let Some(value) = &patch.artist {
        map.insert("artist".to_string(), json!(value));
    }
    if let Some(value) = &patch.album {
        map.insert("album".to_string(), json!(value));
    }
    if let Some(value) = &patch.album_artist {
        map.insert("album_artist".to_string(), json!(value));
    }
    if let Some(value) = &patch.composer {
        map.insert("composer".to_string(), json!(value));
    }
    if let Some(value) = &patch.genre {
        map.insert("genre".to_string(), json!(value));
    }
    if let Some(value) = &patch.comment {
        map.insert("comment".to_string(), json!(value));
    }
    if let Some(value) = patch.year {
        map.insert("year".to_string(), json!(value));
    }
    if let Some(value) = patch.track_number {
        map.insert("track_number".to_string(), json!(value));
    }
    if let Some(value) = patch.track_total {
        map.insert("track_total".to_string(), json!(value));
    }
    if let Some(value) = patch.disc_number {
        map.insert("disc_number".to_string(), json!(value));
    }
    if let Some(value) = patch.disc_total {
        map.insert("disc_total".to_string(), json!(value));
    }
    if let Some(value) = patch.compilation {
        map.insert("compilation".to_string(), json!(value));
    }
    if let Some(value) = patch.bpm {
        map.insert("bpm".to_string(), json!(value));
    }
    if let Some(value) = &patch.musical_key {
        map.insert("musical_key".to_string(), json!(value));
    }
    if let Some(value) = &patch.isrc {
        map.insert("isrc".to_string(), json!(value));
    }
    if let Some(value) = &patch.label {
        map.insert("label".to_string(), json!(value));
    }
    if let Some(value) = &patch.musicbrainz_track_id {
        map.insert("musicbrainz_track_id".to_string(), json!(value));
    }
    if let Some(value) = &patch.musicbrainz_release_id {
        map.insert("musicbrainz_release_id".to_string(), json!(value));
    }
    if let Some(value) = &patch.musicbrainz_artist_id {
        map.insert("musicbrainz_artist_id".to_string(), json!(value));
    }
    if let Some(value) = &patch.musicbrainz_album_artist_id {
        map.insert("musicbrainz_album_artist_id".to_string(), json!(value));
    }
    if let Some(value) = &patch.acoustid_id {
        map.insert("acoustid_id".to_string(), json!(value));
    }
    Value::Object(map)
}

fn run_rating(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let mut files: Vec<String> = cli.positionals.clone();
    let rating = match cli.rating {
        Some(rating) => rating,
        None => {
            let Some(last) = files.pop() else {
                return Err("rating needs audio files and a value 0-5".to_string());
            };
            last.trim()
                .parse::<i32>()
                .ok()
                .filter(|n| (0..=5).contains(n))
                .ok_or("rating needs a value 0-5 (e.g. rating song.flac 4)")?
        }
    };
    if files.is_empty() {
        return Err("rating needs at least one audio file".to_string());
    }
    let mut failures = 0usize;
    let mut rows: Vec<Value> = Vec::new();
    for file in &files {
        match resolve_track(db, file) {
            Ok(track) => {
                let _ = db.upsert_tracks(std::slice::from_ref(&track));
                match db.set_rating(&track.audio_path, rating) {
                    Ok(()) => {
                        rows.push(
                            json!({"file": file, "audio_path": track.audio_path, "rating": rating}),
                        );
                        if !cli.json {
                            println!("rated {rating}/5 — {} — {}", track.artist, track.title);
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

fn run_undo_rename(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let root = app_data_dir()
        .map_err(|e| e.to_string())?
        .join("rename-undo");
    let Some(dir) = latest_rename_undo(&root) else {
        return Err("no rename to undo".to_string());
    };
    let entries = load_rename_undo(&dir)?;
    if entries.is_empty() {
        delete_rename_undo(&dir);
        return Err("the newest rename manifest is empty".to_string());
    }
    if cli.dry_run {
        if cli.json {
            println!(
                "{}",
                json!({"dry_run": true, "manifest": dir.to_string_lossy(), "files": entries.len()})
            );
        } else {
            println!(
                "would move {} file(s) back from {}",
                entries.len(),
                dir.display()
            );
        }
        return Ok(ExitCode::SUCCESS);
    }
    let record = OperationRecord {
        kind: OperationKind::RenameUndo,
        label: "File rename".to_string(),
        created_unix: 0,
        summary: format!("{} file(s) renamed", entries.len()),
        token: dir.to_string_lossy().into_owned(),
        restorable: true,
    };
    let summary = restore_operation(&record)?;
    for entry in &entries {
        let old_lrc = Path::new(&entry.old_path).with_extension("lrc");
        let _ = db.rename_track_path(&entry.new_path, &entry.old_path, &old_lrc.to_string_lossy());
        let _ = rescan_and_upsert(db, &entry.old_path);
        let _ = db.add_history(
            &entry.old_path,
            "undo-rename",
            None,
            &format!("{} -> {}", entry.new_path, entry.old_path),
        );
    }
    if cli.json {
        println!(
            "{}",
            json!({"restored": true, "moved": entries.len(), "summary": summary})
        );
    } else {
        println!("{summary}");
    }
    Ok(ExitCode::SUCCESS)
}

fn directory_stats(path: &Path) -> (usize, u64) {
    let mut files = 0usize;
    let mut bytes = 0u64;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            if let Ok(meta) = entry.metadata() {
                if meta.is_file() {
                    files += 1;
                    bytes += meta.len();
                }
            }
        }
    }
    (files, bytes)
}

fn prune_old_backups(backups: &Path, keep: usize) -> (usize, u64) {
    let Ok(entries) = std::fs::read_dir(backups) else {
        return (0, 0);
    };
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_file() {
                return None;
            }
            let meta = entry.metadata().ok()?;
            Some((meta.modified().ok()?, meta.len(), path))
        })
        .collect();
    files.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut removed = 0usize;
    let mut freed = 0u64;
    for (_, size, path) in files.into_iter().skip(keep) {
        if std::fs::remove_file(&path).is_ok() {
            removed += 1;
            freed += size;
        }
    }
    (removed, freed)
}

fn cover_cache_keep_set(store: &lyrics_core::ThumbnailStore, tracks: &[Track]) -> HashSet<String> {
    tracks
        .iter()
        .map(|track| {
            let stamp = track.mtime.unwrap_or(0.0) as u64;
            let full_stamp = lyrics_core::artwork_stamp(Path::new(&track.audio_path), stamp);
            store.entry_filename(&track.audio_path, full_stamp)
        })
        .collect()
}

fn run_cache(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let action = cli
        .positionals
        .first()
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "stats".to_string());
    let tracks = db.tracks().unwrap_or_default();
    let data_dir = app_data_dir().map_err(|e| e.to_string())?;
    match action.as_str() {
        "stats" | "list" | "show" => {
            let covers = lyrics_core::ThumbnailStore::default_location()
                .map(|store| store.cache_stats())
                .unwrap_or((0, 0));
            let waveforms = lyrics_core::WaveformStore::default_location()
                .map(|store| store.cache_stats())
                .unwrap_or((0, 0));
            let backups = directory_stats(&data_dir.join("backups"));
            let updates = directory_stats(&data_dir.join("updates"));
            let musicbrainz_cache = data_dir.join("musicbrainz_cache.json").is_file();
            if cli.json {
                println!(
                    "{}",
                    json!({
                        "cover_cache": {"files": covers.0, "bytes": covers.1},
                        "waveform_cache": {"files": waveforms.0, "bytes": waveforms.1},
                        "backups": {"files": backups.0, "bytes": backups.1},
                        "updates": {"files": updates.0, "bytes": updates.1},
                        "musicbrainz_cache": musicbrainz_cache,
                    })
                );
            } else {
                println!(
                    "cover cache:      {} file(s) ({})",
                    covers.0,
                    lyrics_core::format_size(covers.1)
                );
                println!(
                    "waveform cache:   {} file(s) ({})",
                    waveforms.0,
                    lyrics_core::format_size(waveforms.1)
                );
                println!(
                    "backups:          {} file(s) ({})",
                    backups.0,
                    lyrics_core::format_size(backups.1)
                );
                println!(
                    "update downloads: {} file(s) ({})",
                    updates.0,
                    lyrics_core::format_size(updates.1)
                );
                println!(
                    "musicbrainz cache: {}",
                    if musicbrainz_cache { "present" } else { "none" }
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        "prune-covers" | "prune" => {
            let Some(store) = lyrics_core::ThumbnailStore::default_location() else {
                return Err("cover cache unavailable".to_string());
            };
            let keep = cover_cache_keep_set(&store, &tracks);
            let (before_files, before_bytes) = store.cache_stats();
            if cli.dry_run {
                if cli.json {
                    println!(
                        "{}",
                        json!({"dry_run": true, "kept": keep.len(), "before_files": before_files, "before_bytes": before_bytes})
                    );
                } else {
                    println!(
                        "would prune stale cover-cache entries ({} file(s), {} cached, {} kept)",
                        before_files,
                        lyrics_core::format_size(before_bytes),
                        keep.len()
                    );
                }
                return Ok(ExitCode::SUCCESS);
            }
            let (removed, freed) = store.prune_except(&keep);
            if cli.json {
                println!(
                    "{}",
                    json!({
                        "kept": keep.len(),
                        "removed": removed,
                        "freed_bytes": freed,
                        "remaining_files": before_files.saturating_sub(removed),
                        "remaining_bytes": before_bytes.saturating_sub(freed),
                    })
                );
            } else {
                println!(
                    "Cover cache: kept {} entr{} · pruned {} stale ({}) · now {} ({})",
                    keep.len(),
                    if keep.len() == 1 { "y" } else { "ies" },
                    removed,
                    lyrics_core::format_size(freed),
                    before_files.saturating_sub(removed),
                    lyrics_core::format_size(before_bytes.saturating_sub(freed))
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        "clean" => {
            let mut freed_total = 0u64;
            let mut parts: Vec<String> = Vec::new();
            let mut parts_json: Vec<Value> = Vec::new();

            if let Some(store) = lyrics_core::ThumbnailStore::default_location() {
                let keep = cover_cache_keep_set(&store, &tracks);
                let (removed, freed) = if cli.dry_run {
                    (0, 0)
                } else {
                    store.prune_except(&keep)
                };
                freed_total += freed;
                parts.push(format!(
                    "covers: {} stale ({})",
                    removed,
                    lyrics_core::format_size(freed)
                ));
                parts_json
                    .push(json!({"part": "covers", "removed": removed, "freed_bytes": freed}));
            }
            if let Some(store) = lyrics_core::WaveformStore::default_location() {
                let keep: HashSet<String> = tracks
                    .iter()
                    .map(|track| {
                        let stamp = track.mtime.unwrap_or(0.0) as u64;
                        store.entry_filename(&track.audio_path, stamp)
                    })
                    .collect();
                let (removed, freed) = if cli.dry_run {
                    (0, 0)
                } else {
                    store.prune_except(&keep)
                };
                freed_total += freed;
                parts.push(format!(
                    "waveforms: {} stale ({})",
                    removed,
                    lyrics_core::format_size(freed)
                ));
                parts_json
                    .push(json!({"part": "waveforms", "removed": removed, "freed_bytes": freed}));
            }
            match if cli.dry_run {
                Ok(0usize)
            } else {
                db.purge_expired_lyrics_cache()
            } {
                Ok(removed) => {
                    parts.push(format!("lyrics cache: {removed} expired row(s)"));
                    parts_json.push(json!({"part": "lyrics_cache", "removed": removed}));
                }
                Err(error) => parts.push(format!("lyrics cache: could not purge ({error})")),
            }
            let (removed, freed) = if cli.dry_run {
                (0, 0)
            } else {
                prune_old_backups(&data_dir.join("backups"), 3)
            };
            freed_total += freed;
            parts.push(format!(
                "backups: {} old ({})",
                removed,
                lyrics_core::format_size(freed)
            ));
            parts_json.push(json!({"part": "backups", "removed": removed, "freed_bytes": freed}));
            let mb_cleared = !cli.dry_run && lyrics_core::clear_musicbrainz_cache();
            if mb_cleared {
                parts.push("musicbrainz cache: cleared".to_string());
            }
            parts_json.push(json!({"part": "musicbrainz_cache", "cleared": mb_cleared}));

            if cli.json {
                println!(
                    "{}",
                    json!({
                        "dry_run": cli.dry_run,
                        "freed_bytes": freed_total,
                        "parts": parts_json,
                    })
                );
            } else if cli.dry_run {
                println!("cache clean dry run — nothing deleted (use without --dry-run to apply)");
            } else {
                println!(
                    "Cache cleaned — freed {} · {}",
                    lyrics_core::format_size(freed_total),
                    parts.join(" · ")
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        other => Err(format!(
            "unknown cache action '{other}' (stats|prune-covers|clean)"
        )),
    }
}

fn run_albums(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let tracks = db.tracks().unwrap_or_default();
    let mut groups: std::collections::BTreeMap<String, Vec<Track>> =
        std::collections::BTreeMap::new();
    for track in tracks {
        groups.entry(track.album.clone()).or_default().push(track);
    }
    let query = cli
        .query
        .clone()
        .unwrap_or_else(|| cli.positionals.join(" "));
    let needle = lyrics_core::matching::normalize_title(&query);
    let artist_filter = cli
        .artist
        .as_deref()
        .map(lyrics_core::matching::normalize_title)
        .filter(|value| !value.is_empty());
    let mut rows: Vec<Value> = Vec::new();
    for (album, group) in groups {
        let artist = most_common_artist(&group);
        if !needle.is_empty() {
            let hay = lyrics_core::matching::normalize_title(&format!("{album} {artist}"));
            if !hay.contains(&needle) {
                continue;
            }
        }
        if let Some(filter) = &artist_filter {
            if !lyrics_core::matching::normalize_title(&artist).contains(filter) {
                continue;
            }
        }
        let has_cover = group.iter().any(|track| {
            read_tags(&track.audio_path)
                .map(|tags| tags.cover.is_some())
                .unwrap_or(false)
                || folder_cover_art(Path::new(&track.audio_path)).is_some()
        });
        if cli.no_cover && has_cover {
            continue;
        }
        let count =
            |status: LyricsStatus| group.iter().filter(|track| track.status == status).count();
        rows.push(json!({
            "album": album,
            "artist": artist,
            "tracks": group.len(),
            "synced": count(LyricsStatus::Synced),
            "plain": count(LyricsStatus::Plain),
            "missing": count(LyricsStatus::Missing),
            "suspicious": count(LyricsStatus::Suspicious),
            "has_cover": has_cover,
        }));
    }
    if cli.json {
        println!("{}", json!({"albums": rows, "count": rows.len()}));
    } else if rows.is_empty() {
        println!("no albums match");
    } else {
        for row in &rows {
            println!(
                "{} — {} ({} track(s) · synced {} · plain {} · missing {} · cover {})",
                row["album"].as_str().unwrap_or(""),
                row["artist"].as_str().unwrap_or(""),
                row["tracks"],
                row["synced"],
                row["plain"],
                row["missing"],
                if row["has_cover"].as_bool().unwrap_or(false) {
                    "yes"
                } else {
                    "no"
                }
            );
        }
        println!("{} album(s)", rows.len());
    }
    Ok(ExitCode::SUCCESS)
}

fn run_artists(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let tracks = db.tracks().unwrap_or_default();
    let favorites: HashSet<String> = db
        .favorite_paths()
        .unwrap_or_default()
        .into_iter()
        .collect();
    let mut groups: std::collections::BTreeMap<String, Vec<Track>> =
        std::collections::BTreeMap::new();
    for track in tracks {
        groups.entry(track.artist.clone()).or_default().push(track);
    }
    let query = cli
        .query
        .clone()
        .unwrap_or_else(|| cli.positionals.join(" "));
    let needle = lyrics_core::matching::normalize_title(&query);
    let mut rows: Vec<Value> = Vec::new();
    for (artist, group) in groups {
        if !needle.is_empty() && !lyrics_core::matching::normalize_title(&artist).contains(&needle)
        {
            continue;
        }
        let albums: HashSet<&str> = group
            .iter()
            .map(|track| track.album.as_str())
            .filter(|album| !album.trim().is_empty())
            .collect();
        let count =
            |status: LyricsStatus| group.iter().filter(|track| track.status == status).count();
        let favorites_count = group
            .iter()
            .filter(|track| favorites.contains(&track.audio_path))
            .count();
        rows.push(json!({
            "artist": artist,
            "tracks": group.len(),
            "albums": albums.len(),
            "synced": count(LyricsStatus::Synced),
            "plain": count(LyricsStatus::Plain),
            "missing": count(LyricsStatus::Missing),
            "suspicious": count(LyricsStatus::Suspicious),
            "favorites": favorites_count,
        }));
    }
    if cli.json {
        println!("{}", json!({"artists": rows, "count": rows.len()}));
    } else if rows.is_empty() {
        println!("no artists match");
    } else {
        for row in &rows {
            println!(
                "{} ({} track(s) · {} album(s) · synced {} · plain {} · missing {})",
                row["artist"].as_str().unwrap_or(""),
                row["tracks"],
                row["albums"],
                row["synced"],
                row["plain"],
                row["missing"]
            );
        }
        println!("{} artist(s)", rows.len());
    }
    Ok(ExitCode::SUCCESS)
}

fn run_missing_tracks(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let tracks = if cli.positionals.is_empty() {
        db.tracks().map_err(|e| e.to_string())?
    } else {
        scan_folders(db, &dirs_or_dot(cli), cli.json)?
    };
    let album_filter = cli
        .album
        .as_deref()
        .map(lyrics_core::matching::normalize_title)
        .filter(|value| !value.is_empty());
    let artist_filter = cli
        .artist
        .as_deref()
        .map(lyrics_core::matching::normalize_title)
        .filter(|value| !value.is_empty());
    let query_filter = cli
        .query
        .as_deref()
        .map(lyrics_core::matching::normalize_title)
        .filter(|value| !value.is_empty());
    let mut groups: std::collections::BTreeMap<String, Vec<Track>> =
        std::collections::BTreeMap::new();
    for track in tracks {
        if track.album.trim().is_empty() {
            continue;
        }
        if let Some(filter) = &album_filter {
            if !lyrics_core::matching::normalize_title(&track.album).contains(filter) {
                continue;
            }
        }
        if let Some(filter) = &artist_filter {
            if !lyrics_core::matching::normalize_title(&track.artist).contains(filter) {
                continue;
            }
        }
        if let Some(filter) = &query_filter {
            let hay = lyrics_core::matching::normalize_title(&format!(
                "{} {} {}",
                track.album, track.artist, track.title
            ));
            if !hay.contains(filter) {
                continue;
            }
        }
        groups.entry(track.album.clone()).or_default().push(track);
    }
    let settings = load_settings().unwrap_or_default();
    let credentials = AlbumSourceCredentials::from_settings(&settings);
    let mut health = missing_tracks::CatalogHealth::new();
    let mut throttle = missing_tracks::Throttle::new(cli.delay_ms);
    let mut entries: Vec<missing_tracks::MissingTrackEntry> = Vec::new();
    let mut album_rows: Vec<Value> = Vec::new();
    let mut failures = 0usize;
    let mut processed = 0usize;
    let mut skipped = 0usize;
    for (album, group) in groups {
        if cli.offset > 0 && skipped < cli.offset {
            skipped += 1;
            continue;
        }
        if cli.limit > 0 && processed >= cli.limit {
            break;
        }
        processed += 1;
        let artist = most_common_artist(&group);
        let context = missing_tracks::release_lookup_context(&group);
        match missing_tracks::fetch_best_album_release(
            &artist,
            &album,
            &context,
            true,
            &credentials,
            &mut health,
            &mut throttle,
        ) {
            Ok(chosen) => {
                let missing = missing_tracks::missing_entries_for_album(
                    &album,
                    &chosen.release,
                    &context.locals,
                );
                album_rows.push(json!({
                    "album": album,
                    "artist": artist,
                    "release": chosen.release.summary.display_text(),
                    "release_id": chosen.release.summary.id,
                    "catalog": chosen.source,
                    "local_tracks": context.locals.len(),
                    "release_tracks": chosen.release.tracks.len(),
                    "missing": missing.len(),
                    "status": if missing.is_empty() { "complete" } else { "missing" },
                }));
                if !cli.json && cli.export_path.is_none() {
                    println!(
                        "{} — {}: {} missing of {} on {} [{}]",
                        album,
                        artist,
                        missing.len(),
                        chosen.release.tracks.len(),
                        chosen.source,
                        chosen.release.summary.display_text()
                    );
                    for entry in &missing {
                        println!("  {} — {}", entry.display_title, entry.detail);
                        println!("    {}", entry.youtube_url);
                    }
                }
                entries.extend(missing);
            }
            Err(error) => {
                failures += 1;
                album_rows.push(json!({
                    "album": album,
                    "artist": artist,
                    "error": error,
                }));
                if !cli.json {
                    eprintln!("{album} — {artist}: {error}");
                }
            }
        }
    }
    for disabled in health.take_newly_disabled() {
        if !cli.json {
            eprintln!("{disabled} unavailable — skipped for the rest of this scan");
        }
    }
    let exported_at = format!("{} UTC", format_unix_date(timestamp_secs() as i64));
    let export_format = cli
        .format
        .clone()
        .map(|value| value.to_ascii_lowercase())
        .or_else(|| {
            cli.export_path.as_deref().and_then(|path| {
                Path::new(path)
                    .extension()
                    .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
                    .filter(|ext| matches!(ext.as_str(), "csv" | "txt" | "html" | "htm" | "json"))
            })
        })
        .or_else(|| {
            if cli.export_path.is_some() {
                Some("txt".to_string())
            } else {
                None
            }
        });
    if let Some(destination) = &cli.export_path {
        let format = export_format.as_deref().unwrap_or("txt");
        let body = match format {
            "csv" => missing_tracks::missing_tracks_csv(&entries),
            "txt" | "text" => missing_tracks::missing_tracks_txt(&entries, &exported_at),
            "html" | "htm" => missing_tracks::missing_tracks_html(&entries, &exported_at),
            "json" => missing_tracks::missing_tracks_json(&entries, &exported_at),
            other => return Err(format!("unknown --format '{other}' (csv|txt|html|json)")),
        };
        if let Some(parent) = Path::new(destination).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
            }
        }
        std::fs::write(destination, body)
            .map_err(|error| format!("could not write {destination}: {error}"))?;
        if cli.json {
            println!(
                "{}",
                json!({
                    "exported": destination,
                    "format": format,
                    "albums": album_rows,
                    "total_missing": entries.len(),
                    "failed_albums": failures,
                })
            );
        } else {
            println!(
                "wrote {} missing track(s) from {} album(s) to {destination} ({format})",
                entries.len(),
                processed
            );
        }
    } else if cli.json {
        println!(
            "{}",
            json!({
                "albums": album_rows,
                "missing": entries,
                "total_missing": entries.len(),
                "failed_albums": failures,
            })
        );
    } else {
        println!(
            "{} album(s) checked · {} missing track(s){}",
            processed,
            entries.len(),
            if failures > 0 {
                format!(" · {failures} album(s) failed")
            } else {
                String::new()
            }
        );
    }
    Ok(if failures > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn run_autotag(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    if cli.positionals.is_empty() {
        return Err("autotag needs at least one audio file or folder".to_string());
    }
    let mut tracks = expand_audio_tracks(db, &cli.positionals)?;
    if cli.limit > 0 {
        tracks.truncate(cli.limit);
    }
    if tracks.is_empty() {
        return Err("no audio files found to auto-tag".to_string());
    }
    let delay = cli.delay_ms.unwrap_or(1100);
    let mut pending: Vec<(String, lyrics_core::MusicBrainzMatch)> = Vec::new();
    let mut unmatched = 0usize;
    let mut lookup_failed = 0usize;
    let mut rows: Vec<Value> = Vec::new();
    for (index, track) in tracks.iter().enumerate() {
        let file_tags = read_tags(&track.audio_path).unwrap_or_default();
        let pick = |tag_value: &str, fallback: &str| {
            if tag_value.trim().is_empty() {
                fallback.to_string()
            } else {
                tag_value.trim().to_string()
            }
        };
        let artist = pick(&file_tags.artist, &track.artist);
        let title = pick(&file_tags.title, &track.title);
        let album = pick(&file_tags.album, &track.album);
        match lookup_musicbrainz_match(&artist, &title, &album) {
            Ok(Some(found)) => {
                let differs = lyrics_core::matching::normalize_title(&found.title)
                    != lyrics_core::matching::normalize_title(&track.title)
                    || lyrics_core::matching::normalize_title(&found.artist)
                        != lyrics_core::matching::normalize_title(&track.artist);
                rows.push(json!({
                    "path": track.audio_path,
                    "matched": true,
                    "current_artist": artist,
                    "current_title": title,
                    "suggested_artist": found.artist,
                    "suggested_title": found.title,
                    "suggested_album": found.album,
                    "suggested_album_artist": found.album_artist,
                    "year": found.year,
                    "track_number": found.track_number,
                    "track_total": found.track_total,
                    "recording_id": found.recording_id,
                    "release_id": found.release_id,
                    "artist_id": found.artist_id,
                    "album_artist_id": found.album_artist_id,
                    "differs": differs,
                }));
                pending.push((track.audio_path.clone(), found));
            }
            Ok(None) => {
                unmatched += 1;
                rows.push(json!({"path": track.audio_path, "matched": false}));
            }
            Err(error) => {
                if error.contains("Enter a title") {
                    unmatched += 1;
                    rows.push(json!({"path": track.audio_path, "matched": false}));
                } else {
                    lookup_failed += 1;
                    eprintln!("{}: {error}", track.audio_path);
                    rows.push(json!({"path": track.audio_path, "matched": false, "error": error}));
                }
            }
        }
        if delay > 0 && index + 1 < tracks.len() {
            std::thread::sleep(std::time::Duration::from_millis(delay));
        }
    }
    if !cli.apply || cli.dry_run {
        if cli.json {
            println!(
                "{}",
                json!({
                    "dry_run": cli.dry_run,
                    "matched": pending.len(),
                    "unmatched": unmatched,
                    "failed": lookup_failed,
                    "results": rows,
                })
            );
        } else {
            for row in &rows {
                if row["matched"].as_bool().unwrap_or(false) {
                    println!(
                        "{}: {} — {} ({}){}",
                        row["path"].as_str().unwrap_or(""),
                        row["suggested_artist"].as_str().unwrap_or(""),
                        row["suggested_title"].as_str().unwrap_or(""),
                        row["suggested_album"].as_str().unwrap_or(""),
                        if row["differs"].as_bool().unwrap_or(false) {
                            "  ⚠ tags differ"
                        } else {
                            ""
                        }
                    );
                }
            }
            println!(
                "matched {} of {} track(s) ({unmatched} unmatched, {lookup_failed} failed){}",
                pending.len(),
                tracks.len(),
                if cli.apply {
                    " (dry run)"
                } else {
                    " — apply with --apply"
                }
            );
        }
        return Ok(if lookup_failed > 0 {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        });
    }
    if pending.is_empty() {
        if cli.json {
            println!(
                "{}",
                json!({"applied": 0, "failed": 0, "unmatched": unmatched, "lookup_failed": lookup_failed, "results": []})
            );
        } else {
            println!(
                "MusicBrainz matched none of the {} track(s) ({unmatched} unmatched, {lookup_failed} failed)",
                tracks.len()
            );
        }
        return Ok(ExitCode::SUCCESS);
    }
    let paths: Vec<String> = pending.iter().map(|(path, _)| path.clone()).collect();
    let snapshot = cli_snapshot("autotag-musicbrainz", &paths)?;
    let undo_ref = snapshot_ref(&snapshot);
    let mut applied = 0usize;
    let mut failed = 0usize;
    let mut results: Vec<Value> = Vec::new();
    for (path, found) in &pending {
        let attempt = (|| -> Result<(), String> {
            let mut tags = read_tags(path).map_err(|error| error.to_string())?;
            if !found.title.is_empty() {
                tags.title = found.title.clone();
            }
            if !found.artist.is_empty() {
                tags.artist = found.artist.clone();
            }
            if !found.album.is_empty() {
                tags.album = found.album.clone();
            }
            if !found.album_artist.is_empty() {
                tags.album_artist = found.album_artist.clone();
            }
            if found.year.is_some() {
                tags.year = found.year;
            }
            if found.track_number.is_some() {
                tags.track_number = found.track_number;
            }
            if found.track_total.is_some() {
                tags.track_total = found.track_total;
            }
            let track_id = if !found.recording_id.is_empty() {
                found.recording_id.clone()
            } else {
                found.track_id.clone()
            };
            if !track_id.is_empty() {
                tags.musicbrainz_track_id = track_id;
            }
            if !found.release_id.is_empty() {
                tags.musicbrainz_release_id = found.release_id.clone();
            }
            if !found.artist_id.is_empty() {
                tags.musicbrainz_artist_id = found.artist_id.clone();
            }
            if !found.album_artist_id.is_empty() {
                tags.musicbrainz_album_artist_id = found.album_artist_id.clone();
            }
            write_tags(path, &tags, &CoverAction::Keep).map_err(|error| error.to_string())?;
            Ok(())
        })();
        match attempt {
            Ok(()) => {
                applied += 1;
                let _ = rescan_and_upsert(db, path);
                let _ = db.add_history_detailed(
                    path,
                    "autotag-musicbrainz",
                    None,
                    &format!("{} — {}", found.artist, found.title),
                    None,
                    undo_ref.as_deref(),
                );
                results.push(json!({"path": path, "applied": true, "artist": found.artist, "title": found.title}));
            }
            Err(error) => {
                failed += 1;
                eprintln!("{path}: {error}");
                results.push(json!({"path": path, "applied": false, "error": error}));
            }
        }
    }
    if cli.json {
        println!(
            "{}",
            json!({
                "applied": applied,
                "failed": failed,
                "unmatched": unmatched,
                "lookup_failed": lookup_failed,
                "undo_snapshot": snapshot.as_ref().map(|path| path.to_string_lossy().into_owned()),
                "results": results,
            })
        );
    } else {
        println!(
            "applied MusicBrainz tags to {applied} track(s), {failed} failed, {unmatched} unmatched{}",
            if lookup_failed > 0 {
                format!(", {lookup_failed} lookup error(s)")
            } else {
                String::new()
            }
        );
    }
    Ok(if failed > 0 || lookup_failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn run_filename_tags(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    if cli.positionals.is_empty() {
        return Err("filename-tags needs at least one audio file or folder".to_string());
    }
    let mut tracks = expand_audio_tracks(db, &cli.positionals)?;
    if cli.limit > 0 {
        tracks.truncate(cli.limit);
    }
    if tracks.is_empty() {
        return Err("no audio files found".to_string());
    }
    let mut pending: Vec<(String, lyrics_core::TagPatch)> = Vec::new();
    let mut rows: Vec<Value> = Vec::new();
    for track in &tracks {
        let patch = filename_tag_patch(Path::new(&track.audio_path));
        if patch.is_empty() {
            rows.push(json!({
                "path": track.audio_path,
                "patch": null,
                "error": "file name has no recognizable title",
            }));
            continue;
        }
        rows.push(json!({
            "path": track.audio_path,
            "patch": tag_patch_json(&patch),
            "fields": patch_changed_fields(&patch),
        }));
        pending.push((track.audio_path.clone(), patch));
    }
    if !cli.apply || cli.dry_run {
        if cli.json {
            println!(
                "{}",
                json!({
                    "dry_run": cli.dry_run,
                    "matched": pending.len(),
                    "total": tracks.len(),
                    "results": rows,
                })
            );
        } else {
            for row in &rows {
                match row["patch"].as_object() {
                    Some(_) => println!(
                        "{}: would fill {}",
                        row["path"].as_str().unwrap_or(""),
                        row["fields"]
                            .as_array()
                            .map(|fields| fields
                                .iter()
                                .filter_map(|field| field.as_str())
                                .collect::<Vec<_>>()
                                .join(", "))
                            .unwrap_or_default()
                    ),
                    None => println!(
                        "{}: {}",
                        row["path"].as_str().unwrap_or(""),
                        row["error"].as_str().unwrap_or("no recognizable fields")
                    ),
                }
            }
            println!(
                "{} of {} file(s) have filename tags{}",
                pending.len(),
                tracks.len(),
                if cli.apply {
                    " (dry run)"
                } else {
                    " — apply with --apply"
                }
            );
        }
        return Ok(ExitCode::SUCCESS);
    }
    if pending.is_empty() {
        if cli.json {
            println!("{}", json!({"applied": 0, "failed": 0, "results": rows}));
        } else {
            println!("no file names had recognizable tags");
        }
        return Ok(ExitCode::SUCCESS);
    }
    let paths: Vec<String> = pending.iter().map(|(path, _)| path.clone()).collect();
    let snapshot = cli_snapshot("filename-to-tags", &paths)?;
    let undo_ref = snapshot_ref(&snapshot);
    let mut applied = 0usize;
    let mut failed = 0usize;
    let mut results: Vec<Value> = Vec::new();
    for (path, patch) in &pending {
        match write_tags_patch(path, patch, &CoverAction::Keep) {
            Ok(_) => {
                applied += 1;
                let _ = rescan_and_upsert(db, path);
                let fields = patch_changed_fields(patch).join(", ");
                let _ = db.add_history_detailed(
                    path,
                    "filename-to-tags",
                    None,
                    &format!("fields: {fields}"),
                    None,
                    undo_ref.as_deref(),
                );
                results.push(
                    json!({"path": path, "applied": true, "fields": patch_changed_fields(patch)}),
                );
            }
            Err(error) => {
                failed += 1;
                eprintln!("{path}: {error}");
                results.push(json!({"path": path, "applied": false, "error": error.to_string()}));
            }
        }
    }
    if cli.json {
        println!(
            "{}",
            json!({
                "applied": applied,
                "failed": failed,
                "undo_snapshot": snapshot.as_ref().map(|path| path.to_string_lossy().into_owned()),
                "results": results,
            })
        );
    } else {
        println!("filled tags from file names on {applied} track(s), {failed} failed");
    }
    Ok(if failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn run_rename(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let Some(template) = &cli.template else {
        return Err("rename needs --template, e.g. --template '{track} - {title}'".to_string());
    };
    if cli.positionals.is_empty() {
        return Err("rename needs at least one audio file or folder".to_string());
    }
    let mut tracks = expand_audio_tracks(db, &cli.positionals)?;
    if cli.limit > 0 {
        tracks.truncate(cli.limit);
    }
    if tracks.is_empty() {
        return Err("no audio files found".to_string());
    }
    let paths: Vec<PathBuf> = tracks
        .iter()
        .map(|track| PathBuf::from(&track.audio_path))
        .collect();
    let plan = plan_batch_rename(&paths, template, &|path| {
        read_tags(path).map_err(|error| error.to_string())
    });
    let rows: Vec<Value> = plan
        .iter()
        .map(|item| {
            json!({
                "old": item.old_path.to_string_lossy(),
                "new": item.new_path.to_string_lossy(),
                "unchanged": item.new_path == item.old_path,
                "error": item.error,
            })
        })
        .collect();
    if !cli.apply || cli.dry_run {
        if cli.json {
            println!(
                "{}",
                json!({
                    "dry_run": cli.dry_run,
                    "template": template,
                    "files": plan.len(),
                    "renamable": plan
                        .iter()
                        .filter(|item| item.error.is_none() && item.new_path != item.old_path)
                        .count(),
                    "plan": rows,
                })
            );
        } else {
            for item in &plan {
                let old_name = item
                    .old_path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let new_name = item
                    .new_path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if let Some(error) = &item.error {
                    println!("{old_name}: ⚠ {error}");
                } else if item.new_path == item.old_path {
                    println!("{old_name} (unchanged)");
                } else {
                    println!("{old_name} → {new_name}");
                }
            }
            println!(
                "{} file(s), {} would rename{}",
                plan.len(),
                plan.iter()
                    .filter(|item| item.error.is_none() && item.new_path != item.old_path)
                    .count(),
                if cli.apply {
                    " (dry run)"
                } else {
                    " — apply with --apply"
                }
            );
        }
        return Ok(ExitCode::SUCCESS);
    }
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut renamed = 0usize;
    let mut failed = 0usize;
    let mut results: Vec<Value> = Vec::new();
    for item in &plan {
        if item.error.is_some() || item.new_path == item.old_path {
            continue;
        }
        let Some(stem) = item
            .new_path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
        else {
            failed += 1;
            results.push(json!({"old": item.old_path.to_string_lossy(), "renamed": false, "error": "target has no file name"}));
            continue;
        };
        let old_string = item.old_path.to_string_lossy().into_owned();
        match rename_audio_file(&item.old_path, &stem) {
            Ok(new_path) => {
                let new_string = new_path.to_string_lossy().into_owned();
                let new_lrc = new_path.with_extension("lrc");
                let _ = db.rename_track_path(&old_string, &new_string, &new_lrc.to_string_lossy());
                let _ = db.add_history(
                    &new_string,
                    "rename",
                    None,
                    &format!("{old_string} -> {new_string}"),
                );
                pairs.push((old_string.clone(), new_string.clone()));
                renamed += 1;
                results.push(json!({"old": old_string, "new": new_string, "renamed": true}));
            }
            Err(error) => {
                failed += 1;
                eprintln!("{old_string}: {error}");
                results.push(json!({"old": old_string, "renamed": false, "error": error}));
            }
        }
    }
    let mut undo_ref: Option<String> = None;
    if !pairs.is_empty() {
        let undo_root = app_data_dir()
            .map_err(|e| e.to_string())?
            .join("rename-undo");
        std::fs::create_dir_all(&undo_root).map_err(|e| e.to_string())?;
        if let Ok(dir) = save_rename_undo(&undo_root, &pairs) {
            undo_ref = dir
                .file_name()
                .map(|name| name.to_string_lossy().into_owned());
        }
    }
    if cli.json {
        println!(
            "{}",
            json!({
                "renamed": renamed,
                "failed": failed,
                "undo_manifest": undo_ref,
                "results": results,
            })
        );
    } else {
        println!(
            "renamed {renamed} file(s), {failed} failed{}",
            undo_ref
                .as_ref()
                .map(|r| format!(" (undo manifest {r})"))
                .unwrap_or_default()
        );
    }
    Ok(if failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn run(cli: Cli) -> Result<ExitCode, String> {
    let started = Instant::now();
    match cli.command.as_str() {
        "doctor" => run_doctor(&cli),
        "providers" => {
            let settings = load_settings().map_err(|e| e.to_string())?;
            let chosen = open_database()
                .and_then(|db| db.provider_download_counts().map_err(|e| e.to_string()))
                .unwrap_or_default();
            let report = providers_report(&settings, cli.json, &chosen);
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
        "tags" => {
            let db = open_database()?;
            run_tags(&cli, &db)
        }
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
        "playlist" => {
            let db = open_database()?;
            run_playlist(&cli, &db)
        }
        "queue" => {
            let db = open_database()?;
            run_queue(&cli, &db)
        }
        "duplicates" => {
            let db = open_database()?;
            run_duplicates(&cli, &db)
        }
        "bundle" => {
            let db = open_database()?;
            run_bundle(&cli, &db)
        }
        "replaygain" => {
            let db = open_database()?;
            run_replaygain(&cli, &db)
        }
        "smart-playlists" => {
            let db = open_database()?;
            run_smart_playlists(&cli, &db)
        }
        "translate" => {
            let db = open_database()?;
            run_translate(&cli, &db)
        }
        "backup" => run_backup(&cli),
        "restore" => run_restore(&cli),
        "export-tags" => {
            let db = open_database()?;
            run_export_tags(&cli, &db)
        }
        "undo-tags" => {
            let db = open_database()?;
            run_undo_tags(&cli, &db)
        }
        "fingerprints" => {
            let db = open_database()?;
            run_fingerprints(&cli, &db)
        }
        "health" => {
            let db = open_database()?;
            let tracks = if cli.approve || cli.positionals.is_empty() {
                db.tracks().unwrap_or_default()
            } else {
                scan_folders(&db, &dirs_or_dot(&cli), cli.json)?
            };
            run_health(&cli, &db, &tracks)
        }
        "tag-health" => {
            let db = open_database()?;
            let tracks = if cli.positionals.is_empty() {
                db.tracks().unwrap_or_default()
            } else {
                scan_folders(&db, &dirs_or_dot(&cli), cli.json)?
            };
            run_tag_health(&cli, &db, &tracks)
        }
        "media-report" => {
            let db = open_database()?;
            let tracks = if cli.positionals.is_empty() {
                db.tracks().unwrap_or_default()
            } else {
                scan_folders(&db, &dirs_or_dot(&cli), cli.json)?
            };
            run_media_report(&cli, &db, &tracks)
        }
        "history" => {
            let db = open_database()?;
            run_history(&cli, &db)
        }
        "covers" => {
            let db = open_database()?;
            run_covers(&cli, &db)
        }
        "release-tag" => {
            let db = open_database()?;
            run_release_tag(&cli, &db)
        }
        "organize" => {
            let db = open_database()?;
            run_organize(&cli, &db)
        }
        "insights" => {
            let db = open_database()?;
            run_insights(&cli, &db)
        }
        "autosync" => {
            let db = open_database()?;
            run_autosync(&cli, &db)
        }
        "missing-tracks" => {
            let db = open_database()?;
            run_missing_tracks(&cli, &db)
        }
        "autotag" => {
            let db = open_database()?;
            run_autotag(&cli, &db)
        }
        "filename-tags" => {
            let db = open_database()?;
            run_filename_tags(&cli, &db)
        }
        "rename" => {
            let db = open_database()?;
            run_rename(&cli, &db)
        }
        "undo-rename" => {
            let db = open_database()?;
            run_undo_rename(&cli, &db)
        }
        "rating" => {
            let db = open_database()?;
            run_rating(&cli, &db)
        }
        "cache" => {
            let db = open_database()?;
            run_cache(&cli, &db)
        }
        "albums" => {
            let db = open_database()?;
            run_albums(&cli, &db)
        }
        "artists" => {
            let db = open_database()?;
            run_artists(&cli, &db)
        }
        "play" => {
            let db = open_database()?;
            play::run_play(&cli, &db)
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
                    if cli.by_folder {
                        run_status_by_folder(&cli, &tracks, &dirs_or_dot(&cli))
                    } else if cli.json {
                        println!("{}", status_counts(&tracks));
                        Ok(ExitCode::SUCCESS)
                    } else {
                        print_status(&tracks);
                        Ok(ExitCode::SUCCESS)
                    }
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

/// Parse `key=value` rule tokens for `smart-playlists create`.
fn parse_smart_rules(tokens: &[String]) -> Result<lyrics_core::SmartRules, String> {
    let mut rules = lyrics_core::SmartRules::default();
    let truthy = |v: &str| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on");
    for token in tokens {
        let Some((key, value)) = token.split_once('=') else {
            return Err(format!(
                "expected key=value rule, got '{token}' (genre= artist= album= decade= from= to= bitrate= status= plays= favorites=1 lossless=1 word=1 rating=)"
            ));
        };
        match key.to_ascii_lowercase().as_str() {
            "genre" => rules.genre_contains = value.to_string(),
            "artist" => rules.artist_contains = value.to_string(),
            "album" => rules.album_contains = value.to_string(),
            "decade" => {
                rules.decade = value
                    .parse()
                    .map_err(|_| format!("decade '{value}' is not a number"))?
            }
            "from" | "year-from" => {
                rules.year_from = value
                    .parse()
                    .map_err(|_| format!("from '{value}' is not a number"))?
            }
            "to" | "year-to" => {
                rules.year_to = value
                    .parse()
                    .map_err(|_| format!("to '{value}' is not a number"))?
            }
            "bitrate" | "min-bitrate" => {
                rules.min_bitrate_kbps = value
                    .parse()
                    .map_err(|_| format!("bitrate '{value}' is not a number"))?
            }
            "status" => rules.status = value.to_string(),
            "plays" | "max-plays" => {
                rules.max_plays = value
                    .parse()
                    .map_err(|_| format!("plays '{value}' is not a number"))?
            }
            "favorites" | "favourite" => rules.favorites_only = truthy(value),
            "lossless" => rules.lossless_only = truthy(value),
            "word" | "word-synced" => rules.word_only = truthy(value),
            "rating" | "min-rating" => {
                rules.min_rating = value
                    .parse()
                    .map_err(|_| format!("rating '{value}' is not a number"))?
            }
            other => return Err(format!("unknown smart rule '{other}'")),
        }
    }
    Ok(rules)
}

fn smart_evaluate(db: &LibraryDb, rules: &lyrics_core::SmartRules) -> Result<Vec<String>, String> {
    let tracks = db.tracks().map_err(|e| e.to_string())?;
    let metadata = db.track_metadata_map().unwrap_or_default();
    let favorites: std::collections::HashSet<String> = db
        .favorite_paths()
        .unwrap_or_default()
        .into_iter()
        .collect();
    let play_counts = db.play_counts().unwrap_or_default();
    let ratings = db.ratings_map().unwrap_or_default();
    Ok(lyrics_core::evaluate_smart(
        &tracks,
        &metadata,
        &favorites,
        &play_counts,
        &ratings,
        rules,
    ))
}

fn run_smart_playlists(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    let action = cli
        .positionals
        .first()
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "list".to_string());
    match action.as_str() {
        "list" | "ls" => {
            let lists = db.list_smart_playlists().map_err(|e| e.to_string())?;
            if cli.json {
                let rows: Vec<Value> = lists
                    .iter()
                    .map(|p| {
                        let count = smart_evaluate(db, &p.rules).map(|v| v.len()).unwrap_or(0);
                        json!({"id": p.id, "name": p.name, "rules": p.rules.describe(), "track_count": count})
                    })
                    .collect();
                println!("{}", json!({"smart_playlists": rows}));
            } else if lists.is_empty() {
                println!(
                    "no smart playlists (create one with: smart-playlists create <name> [rules])"
                );
            } else {
                for p in &lists {
                    let count = smart_evaluate(db, &p.rules).map(|v| v.len()).unwrap_or(0);
                    println!(
                        "{}\t⚡ {} — {} ({} track(s))",
                        p.id,
                        p.name,
                        p.rules.describe(),
                        count
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        "create" => {
            let Some(name) = cli.positionals.get(1) else {
                return Err("smart-playlists create needs a name".to_string());
            };
            let rules = parse_smart_rules(&cli.positionals[2..])?;
            let id = db
                .create_smart_playlist(name, &rules)
                .map_err(|e| e.to_string())?;
            let count = smart_evaluate(db, &rules).map(|v| v.len()).unwrap_or(0);
            if cli.json {
                println!(
                    "{}",
                    json!({"id": id, "name": name, "rules": rules.describe(), "track_count": count})
                );
            } else {
                println!(
                    "created ⚡ {name} ({}) — {count} track(s) match",
                    rules.describe()
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        "delete" | "remove" => {
            let Some(name) = cli.positionals.get(1) else {
                return Err("smart-playlists delete needs a name".to_string());
            };
            let Some(info) = db.smart_playlist_by_name(name).map_err(|e| e.to_string())? else {
                return Err(format!("no smart playlist named '{name}'"));
            };
            db.delete_smart_playlist(info.id)
                .map_err(|e| e.to_string())?;
            println!("deleted ⚡ {name}");
            Ok(ExitCode::SUCCESS)
        }
        "show" => {
            let Some(name) = cli.positionals.get(1) else {
                return Err("smart-playlists show needs a name".to_string());
            };
            let Some(info) = db.smart_playlist_by_name(name).map_err(|e| e.to_string())? else {
                return Err(format!("no smart playlist named '{name}'"));
            };
            let paths = smart_evaluate(db, &info.rules)?;
            if cli.json {
                println!(
                    "{}",
                    json!({"id": info.id, "name": info.name, "rules": info.rules.describe(), "track_count": paths.len(), "tracks": paths})
                );
            } else {
                println!("⚡ {} — {}", info.name, info.rules.describe());
                println!("{} track(s)", paths.len());
            }
            Ok(ExitCode::SUCCESS)
        }
        "tracks" => {
            let Some(name) = cli.positionals.get(1) else {
                return Err("smart-playlists tracks needs a name".to_string());
            };
            let Some(info) = db.smart_playlist_by_name(name).map_err(|e| e.to_string())? else {
                return Err(format!("no smart playlist named '{name}'"));
            };
            let paths = smart_evaluate(db, &info.rules)?;
            let tracks = db.tracks().map_err(|e| e.to_string())?;
            let by_path: std::collections::HashMap<&str, &Track> =
                tracks.iter().map(|t| (t.audio_path.as_str(), t)).collect();
            if cli.json {
                println!("{}", json!({"tracks": paths}));
            } else {
                for path in &paths {
                    match by_path.get(path.as_str()) {
                        Some(t) => println!("{} — {}\t{}", t.artist, t.title, path),
                        None => println!("{path}"),
                    }
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        other => Err(format!(
            "unknown smart-playlists action '{other}' (list|create|delete|show|tracks)"
        )),
    }
}

fn run_translate(cli: &Cli, db: &LibraryDb) -> Result<ExitCode, String> {
    if cli.positionals.is_empty() {
        return Err(
            "translate needs at least one audio file or folder (and optional language, e.g. es)"
                .to_string(),
        );
    }
    let mut inputs: Vec<String> = cli.positionals.clone();
    let mut lang = cli.translation_lang.clone();
    if lang.is_none() && inputs.len() >= 2 {
        let last = inputs.last().cloned().unwrap_or_default();
        let path = Path::new(&last);
        let looks_like_lang = !path.exists()
            && !last.is_empty()
            && last.len() <= 12
            && last
                .chars()
                .all(|c| c.is_ascii_alphabetic() || c == '-' || c == '_')
            && !last.contains('/')
            && !last.contains('\\');
        if looks_like_lang {
            lang = Some(last);
            inputs.pop();
        }
    }
    let lang = lang
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .or_else(|| {
            load_settings()
                .ok()
                .map(|settings| settings.translation_lang.trim().to_string())
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| "es".to_string());
    if lang.contains('/') || lang.contains('\\') || lang == "." || lang == ".." {
        return Err(format!("invalid translation language '{lang}'"));
    }
    let mut tracks = expand_audio_tracks(db, &inputs)?;
    if let Some(album) = &cli.album {
        let needle = lyrics_core::matching::normalize_title(album);
        if !needle.is_empty() {
            tracks.retain(|track| {
                lyrics_core::matching::normalize_title(&track.album).contains(&needle)
            });
        }
    }
    if let Some(artist) = &cli.artist {
        let needle = lyrics_core::matching::normalize_title(artist);
        if !needle.is_empty() {
            tracks.retain(|track| {
                lyrics_core::matching::normalize_title(&track.artist).contains(&needle)
            });
        }
    }
    if let Some(query) = &cli.query {
        let needle = lyrics_core::matching::normalize_title(query);
        if !needle.is_empty() {
            tracks.retain(|track| {
                let hay = format!(
                    "{} {} {} {}",
                    track.artist, track.title, track.album, track.audio_path
                );
                lyrics_core::matching::normalize_title(&hay).contains(&needle)
            });
        }
    }
    if cli.offset > 0 {
        tracks = tracks.into_iter().skip(cli.offset).collect();
    }
    if cli.limit > 0 {
        tracks.truncate(cli.limit);
    }
    if tracks.is_empty() {
        return Err("no matching audio tracks found to translate".to_string());
    }
    let mut translated_count = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;
    let mut rows: Vec<Value> = Vec::new();
    for track in &tracks {
        let file = track.audio_path.clone();
        let contents = std::fs::read_to_string(&track.lrc_path)
            .ok()
            .filter(|contents| !contents.trim().is_empty())
            .or_else(|| embedded_lyrics(Path::new(&file)));
        let Some(contents) = contents else {
            skipped += 1;
            rows.push(json!({
                "track": file,
                "lang": lang,
                "status": "skipped",
                "reason": "no lyrics",
            }));
            if !cli.json {
                println!("skipped {file}: no lyrics");
            }
            continue;
        };
        let lines = lyrics_core::parse_lines(&contents);
        if lines.is_empty() {
            skipped += 1;
            rows.push(json!({
                "track": file,
                "lang": lang,
                "status": "skipped",
                "reason": "no lyric lines",
            }));
            if !cli.json {
                println!("skipped {file}: no lyric lines");
            }
            continue;
        }
        let texts: Vec<String> = lines.iter().map(|line| line.text.clone()).collect();
        let translated = match lyrics_core::translate_lines(&texts, "auto", &lang)
            .or_else(|_| lyrics_core::translate_lines(&texts, "en", &lang))
        {
            Ok(translated) => translated,
            Err(error) => {
                failed += 1;
                let message = format!("translation failed: {error}");
                eprintln!("{file}: {message}");
                rows.push(json!({
                    "track": file,
                    "lang": lang,
                    "status": "error",
                    "error": message,
                }));
                continue;
            }
        };
        let sidecar = lyrics_core::translation_sidecar_path_for_lang(Path::new(&file), &lang);
        if cli.dry_run {
            translated_count += 1;
            rows.push(json!({
                "track": file,
                "lang": lang,
                "status": "would-write",
                "sidecar": sidecar.to_string_lossy(),
                "lines": translated.len(),
            }));
            if !cli.json {
                println!(
                    "would translate {} line(s) to '{lang}' -> {} (dry run)",
                    translated.len(),
                    sidecar.display()
                );
            }
            continue;
        }
        match lyrics_core::write_translation_sidecar_for_lang(
            Path::new(&file),
            &lines,
            &translated,
            &lang,
        ) {
            Ok(path) => {
                translated_count += 1;
                let _ = db.add_history(
                    &file,
                    "translate",
                    None,
                    &format!("{lang}: {} line(s) -> {}", translated.len(), path.display()),
                );
                rows.push(json!({
                    "track": file,
                    "lang": lang,
                    "status": "translated",
                    "sidecar": path.to_string_lossy(),
                    "lines": translated.len(),
                }));
                if !cli.json {
                    println!(
                        "translated {} line(s) to '{lang}' -> {}",
                        translated.len(),
                        path.display()
                    );
                }
            }
            Err(error) => {
                failed += 1;
                eprintln!("{file}: {error}");
                rows.push(json!({
                    "track": file,
                    "lang": lang,
                    "status": "error",
                    "error": error,
                }));
            }
        }
    }
    if cli.json {
        println!(
            "{}",
            json!({
                "lang": lang,
                "dry_run": cli.dry_run,
                "translated": translated_count,
                "skipped": skipped,
                "failed": failed,
                "results": rows,
            })
        );
    } else if tracks.len() > 1 {
        println!(
            "translation '{lang}': {translated_count} translated, {skipped} skipped, {failed} failed{}",
            if cli.dry_run { " (dry run)" } else { "" }
        );
    }
    Ok(if failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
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
