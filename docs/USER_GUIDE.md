# Synced Lyrics GUI — User Guide

A complete guide to the desktop app and the bundled `synced-lyrics-cli`
headless tool. Everything below applies to v1.8.0+.

- [Installing](#installing)
- [First run: adding music](#first-run-adding-music)
- [How scanning understands your folders](#how-scanning-understands-your-folders)
- [Finding tracks](#finding-tracks)
- [Downloading lyrics](#downloading-lyrics)
- [Providers reference](#providers-reference)
- [Comparing candidates (chooser)](#comparing-candidates-chooser)
- [Editing lyrics and timing offsets](#editing-lyrics-and-timing-offsets)
- [Health dashboard](#health-dashboard)
- [Player](#player)
- [Keyboard shortcuts](#keyboard-shortcuts)
- [Headless CLI](#headless-cli)
- [Your data, backups, and privacy](#your-data-backups-and-privacy)
- [Troubleshooting](#troubleshooting)

---

## Installing

Download the package for your platform from the
[GitHub Releases](https://github.com/Sandeep2062/Synced-Lyrics-GUI/releases) page:

| Platform | Installer | Portable |
| :--- | :--- | :--- |
| Windows | `Synced-Lyrics-windows-x86_64-setup.exe` | `Synced-Lyrics-windows-x86_64-portable.zip` |
| macOS | `Synced-Lyrics-macos.dmg` | `Synced-Lyrics-macos-portable.tar.gz` |
| Linux | `.deb`, `.rpm`, or `.AppImage` | `Synced-Lyrics-linux-x86_64-portable.tar.gz` |

Every package also contains **`synced-lyrics-cli`** next to the GUI binary
(use it for scripting/cron — see [Headless CLI](#headless-cli)).

**Portable mode:** put a `portable.dat` file (or a `data/` folder) next to the
executable, or set `SYNCED_LYRICS_PORTABLE=1`. All settings, the library
database, and logs then live beside the app — handy for a USB drive.

Upgrading installs in place: your settings, library database, favorites, and
play history are kept. The in-app updater (Settings → Check for Updates)
verifies the SHA-256 digest of downloads before installing anything.

---

## First run: adding music

1. On first launch the **Manage Directories** dialog opens by itself.
2. Add each music root folder (for example `D:\Music`, `~/Music`, or a shared
   disk's `Music` folder). Sub-folders are scanned recursively — organise your
   library however you like (see below).
3. Click **Done**. Tracks appear in the **Tracks** tab. Covers are extracted
   from tags or folder art (`cover.jpg`, `folder.jpg`, …) in the background.
4. After that, new files copied into a watched folder are picked up
   automatically (live folder watcher, ~1.5 s debounce) — no manual refresh.

**Open with:** you can also launch the app with files/folders on the command
line — `lyrics-desktop ~/Music/song.flac` or a folder path. Folders join the
library and the first audio file starts playing. In a file manager, use
*Open with Synced Lyrics* on audio files.

Optional: turn on **Scan library on startup** in Settings to re-check folders
every launch (incremental: unchanged files are skipped by modification time).

---

## How scanning understands your folders

The scanner is built for real-world local libraries, not one blessed layout:

- **Any depth/shape works:** `Artist/Album/01. Artist - Title.flac`,
  `Album/01 Title.mp3`, flat dumps of singles, `Artist/Album/CD2/…`, etc.
- **Metadata priority:** embedded tags first; if a tag field is missing, the
  filename is parsed (`Artist - Title`, `01. Artist - Title`, `Title (Artist)`,
  underscores, `–`/`—` dashes all work), then folder names fill the gaps
  (`Artist/Album/` → artist + album) for untagged files.
- **Lyrics found next to the audio:** a same-stem `.lrc` sidecar in any letter
  case (`Song.LRC`), a same-stem `.txt` whose contents look like lyrics
  (counted as plain), or lyrics embedded in the audio tags themselves
  (USLT / Vorbis `LYRICS` / MP4 `©lyr`). `.lrc.bak` backups are ignored.
- **Symlinked folders are followed** (each real folder is walked once, so
  link cycles can't hang a scan). Hidden folders (`.thumbnails`, trash/OS
  junk) are skipped.
- **Formats:** MP3, FLAC, M4A/AAC/MP4/M4B, OGG/Opus, WAV, WMA, AIFF, APE,
  WavPack, ALAC, WebM.
- Unchanged files are not re-read: rescans diff by `mtime`, so adding a few
  songs to a 50,000-track library is near-instant.

Tips for best matches:

- Accurate **Title/Artist tags** help most. If they're absent, filenames like
  `Artist - Title.ext` or `01. Artist - Title.ext` inside `Artist/Album/`
  folders work very well.
- Production noise (`(Prod. by …)`, `(feat. …)`, `[Official Video]`,
  `(Remastered 2011)`) is stripped from search queries automatically.
- Mistagged files can be fixed later with **Identify** (row action or in the
  lyrics panel) — it suggests corrected tags from the filename/LRCLib and
  only writes on your approval.

---

## Finding tracks

- **Search** (`Ctrl+F` focuses it): fuzzy and Unicode-aware — diacritics are
  folded (`beyonce` finds *Beyoncé*), token order doesn't matter, small typos
  still match.
- **Filter chips:** All · Missing · Plain · Synced · Audit (suspicious) ·
  Favorites · Recent · Duplicates (same normalized artist+title more than
  once — e.g. FLAC + MP3 copies) · Word-Sync (word-timed lyrics) · Lossless
  (FLAC/WAV-class formats or ≥800 kbps).
- **Sort** by title/artist/album/duration/status/year/genre/bitrate/file
  size/plays, ascending/descending. Year/genre/bitrate/size are captured from
  tags at scan time (untagged files simply sort as unknown).
- **Playlist menu:** restrict the list (and playback queue) to a saved
  playlist, or create one from the current filter (“+ New playlist from
  current filter” in the Playlist menu). Playlists are managed in the
  database — `synced-lyrics-cli playlist import/export …` (M3U) works too.
- **Duplicates resolver:** with the Duplicates filter on, the banner button
  moves extra copies into `_Duplicates` folders (keeping the best copy —
  lossless format, synced lyrics, higher bitrate/size) instead of deleting
  anything.
- **Source menu** (next to search): restrict fetches to one provider or
  *All Enabled*. Providers you turned off in Settings appear greyed out with
  `(off)` and cannot be selected.
- **Favorites:** hover a row (or the player-bar heart) to heart a track.
  The Favorites filter shows only those.
- **Row actions** (hover): play, add to play queue, fetch lyrics, compare
  providers, edit, delete lyrics, favorite. Right-click opens the same
  actions as a context menu.
- **Manual play queue:** “Add to play queue” (row button) queues tracks that
  play next — before the filtered-list advance — and persists across
  sessions. Manage it headlessly with `synced-lyrics-cli queue …`.

---

## Downloading lyrics

The header **Download** button opens the batch dialog for the current scope
(whole library, or one album/artist when started from those pages).

Download modes:

| Mode | What it does |
| :--- | :--- |
| **Missing Only** | Only tracks with no lyrics at all. |
| **Smart Update** | Missing + plain + suspicious in one pass (fills, upgrades, repairs). |
| **Upgrade Plain → Synced** | Plain tracks only; keeps the plain file if no synced version exists (`KEPT PLAIN`). |
| **Fix Suspicious** | Only audit-flagged tracks. |
| **Replace All** | Re-downloads everything (bypasses the cache). |
| **Upgrade to Word-Synced** | Line-timed/plain tracks only; overwrites *only* when a word-timed (karaoke) candidate is found — already-word tracks are skipped without spending quota. |

During a run you get live per-provider status, rejection reasons
(`artist mismatch`, `score 62% < 75%`, `bad timing audit`), elapsed/ETA
timers, pause/resume/cancel, and a desktop notification when it finishes.
Clicking a `NOT FOUND`/`KEPT PLAIN`/`ERROR` row opens the chooser for manual
picking. A run can be resumed after a crash (jobs persist in the database).

Safety & quota behaviour:

- **Backups:** with *Backup lyrics before overwrite* on (default), every
  replaced `.lrc` is first saved as `.lrc.bak`.
- **Cache:** positive answers and clean "nobody has this" answers are cached
  per provider for the Settings *Cache period* (7/14/30 days or Always), so
  re-running a batch doesn't re-spend provider quota. Network failures are
  never cached. *Replace* actions always ask live.
- **Rate limits are respected, not bypassed:** per-provider limiters pause a
  provider when upstream says `429`/`Retry-After` (including daily quotas) and
  the batch continues with the others. Remaining quota is shown live in
  Settings, the batch dialog, and the chooser.
- **Fast path:** in bulk runs, once a fast synced provider returns a
  high-confidence synced match, slower fallbacks are skipped for that track.

---

## Providers reference

Three synced-first chains run in parallel; synced always beats plain, then
candidates are ranked by match score, timing agreement between providers,
audit quality, and duration fit.

| Provider | Lyrics | Auth | Notes |
| :--- | :--- | :--- | :--- |
| **LRCLib** | Synced + plain, some word-timed | None | Can point at a **self-hosted instance** (Settings → LRCLib Instance URL) to remove public-instance limits entirely. |
| **LRCmux** | Synced, word-timed | None | Aggregator (Deezer/KuGou/YouTube Music sources). ~60 req/min. |
| **BetterLyrics** | Synced, word-timed (TTML) | None | ~60 req/min. |
| **AMLL** | Synced, word-timed (TTML) | None | Hand-timed database. ~60 req/min. |
| **Unison** | Synced (TTML/LRC) + plain | None | Community uploads. ~60 req/min. |
| **QQ Music** | Synced, word-timed (QRC) | None | Strong CJK catalogue. ~60 req/min. |
| **Musixmatch** | Synced + plain | **API key required (paid plan for full lyrics)** | Only queried when enabled *and* a key is set. Free developer plan is evaluation-only (30% lyrics preview). ~40 req/min. |
| **NetEase** | Synced + plain | None | Strong international/Asian catalogue. ~90 req/min. |
| **Megalobiz** | Synced | None | Community LRC; **1,000/day** cap — pauses automatically at the cap. |
| **Genius** | Plain only | Optional token | Fallback plain text; improves with a free Client Access Token. |

Settings toggles are authoritative everywhere: disable a provider and it is
excluded from batch runs, the chooser, the Tracks source menu (greyed
`(off)`), the CLI, and the provider pills — and any menu currently selecting
it falls back to *All Enabled* when you save.

**Prefer word-synced lyrics** (Settings, on by default): karaoke/word-timed
candidates win near-ties against plain line-timed ones of comparable match
quality, in both automatic picks and the chooser's default selection.

API keys/tokens are stored in your **OS keyring**, never in `settings.json`.

---

## Comparing candidates (chooser)

**Search lyrics / Compare providers** on any track queries every enabled
provider live and shows per-provider progress (searching → found / not
found / rate-limited / error), match score, duration, and a preview.
You can audition a candidate against the audio (Space) before committing.
Picking **Use These Lyrics** writes only that candidate (with optional tag
embedding and `.lrc.bak` backup). Word-timed candidates are badged
`word-synced`.

---

## Editing lyrics and timing offsets

- **Editor** (row action): line-by-line timestamping with playhead stamping
  while scrubbing the audio, per-line nudges, and bulk shifts; freeform
  plain-text editing too.
- **Offset toolbar** (under the lyrics / Now Playing, appears when a track's
  offset is non-zero): `[` −100 ms, `]` +100 ms, `{`/`}` ∓500 ms, `0` reset.
  **Shift+S** writes the offset into the `.lrc`
  file. Offsets persist per track in the database.

---

## Editing audio tags

**Edit Tags…** (right-click a track, or the tag button in its row) opens an
Mp3tag-style editor for that one file: Title, Artist, Album, Album Artist,
Composer, Genre, Year, Track (`7/12`), Disc (`1/2`), Comment, Compilation,
plus the embedded cover art (choose a replacement image or remove it; the
info line shows size/dimensions/type like Mp3tag does).

- Saving writes the fields into the file's ID3/Vorbis/MP4 tags and leaves
  every other tag (embedded lyrics, ReplayGain, ids) untouched.
- **Clearing a field removes that tag** on save. The library row then falls
  back to the filename heuristics, exactly like a rescan would.
- **From filename** prefills Title/Artist/Album/Track from the file name
  (the same parser Identify uses) when tags are missing or wrong.
- **Rename file** renders a template (`{track} - {title}`, `{artist} -
  {album} ({year})`, …) from the fields on screen and renames the audio
  file plus its `.lrc` companion, refusing to overwrite anything. The
  library, favorites, playlists and queue follow the new path.
- **Fetch cover from MusicBrainz…** looks the release up by the Artist +
  Album on screen and embeds its front cover.

**Batch editing (Mp3tag-style):** Ctrl/Cmd+click toggles tracks in the
multi-selection (selected rows are tinted; Shift+click selects the range
from the last clicked track, right-click → *Select All Tracks* covers the
filtered list). Right-clicking a selected track → **Edit Tags…** opens the
batch editor over the whole selection: a field shows the common value when
all files agree and stays blank — `(keep)` — otherwise. Only fields you
actually edit are applied: an edited blank clears that tag on every file,
untouched fields keep each file's own value. Cover replace/remove/fetch
applies to all selected files; per-file failures are reported by name.

**Album/artist entry points:** right-click an album card → *Edit Tags for
All Tracks…* (or *Edit Tags (Album)* / *(Artist)* on the detail pages)
opens the same batch editor over the whole album/artist; tag buttons in
album/artist detail rows edit single tracks.

**Batch converters (in the batch editor):** *Filename → Tags (all)*
retags every selected file from its file name; *Rename all…* plans a
Tags → Filename run from the template and shows a preview — collisions
flagged — before anything moves.

**Missing covers:** the Albums grid's *No cover only* filter lists albums
without artwork; *Fetch missing covers* (or *Fetch Album Cover* on one
album) opens a live batch dialog — percentage, elapsed/ETA, current album,
Filled/Not found/Errors/Left counters, a per-source activity log, and
Pause/Resume/Stop — and embeds the cover into every track of each album.
Closing the dialog keeps the fetch running in the background (a floating
pill above the player bar brings it back; it can run alongside a batch
lyrics download). Each album is queried in parallel across
MusicBrainz/Cover Art Archive, iTunes and Deezer, plus Spotify, Last.fm
and Discogs when those keys are configured in Settings; a source that
keeps failing is skipped for the rest of the run.

**Embedded lyrics:** the editor shows an *Embedded synced/plain lyrics ·
size* line when the tags carry lyrics, with *Extract to .lrc* (writes the
same-stem sidecar, refusing to overwrite a different one) and *Embed
sidecar* (writes the `.lrc` into the tags).

**MusicBrainz IDs & AcoustID:** the editor also carries MusicBrainz
Track/Release/Artist/Album-Artist MBIDs and the AcoustID. (Known limit:
the recording MBID does not round-trip through MP3 yet — Lofty 0.22 drops
ID3 UFID writes; FLAC/Vorbis/MP4 are unaffected.) *Look up MusicBrainz
tags…* fills the fields from a recording search; *Identify by fingerprint
(AcoustID)…* runs `fpcalc` (Chromaprint must be installed) and an AcoustID
lookup — add a free AcoustID API key in Settings first — then fills the
fields for you to review and Save.

**Duplicates cleanup:** with the Duplicates filter on, *Resolve
duplicates…* now previews every group (highest-bitrate keeper, extras and
their `_Duplicates` destinations) and only moves files on confirm.

**Library tag export:** *Export Tags…* in the Tracks toolbar writes every
track's full tag set to a CSV or JSON file (chosen by the save dialog's
extension); `synced-lyrics-cli export-tags [--json] [--format csv|json] [--export <path>]`
does the same headless.

**Undo Tags:** every batch save, Filename → Tags conversion, AcoustID
apply, and embedded-lyrics removal first snapshots the affected files'
tags + covers (last 10 kept in the data dir's `tag-undo/`). *Undo Tags*
(Tracks toolbar, or `synced-lyrics-cli undo-tags`) restores the newest
snapshot. Renames have their own undo (`undo-rename` / Restore Center).

**Batch AcoustID identification:** multi-select tracks (Ctrl/Cmd+click),
then *Identify (AcoustID)…* on the Tracks toolbar fingerprints each file
(via `fpcalc`), previews the MusicBrainz recording each one matches
(flagging where tags differ), and applies on confirm. Every fingerprint
is cached in the library database, which powers two more views: Health
flags confident fingerprint/tag disagreements as wrong-song issues, and
the duplicates cleanup also groups *same audio by fingerprint* (not just
same artist+title) — keepers are the largest files, extras move to
`_Duplicates` like the title groups. Headless: `synced-lyrics-cli identify
--acoustid <file|dir...>` previews matches and `--apply` writes them with
a snapshot.

**Fingerprint without a key:** right-click a track (or a multi-selection)
→ *Fingerprint (fpcalc, no key)…* caches fingerprints locally without any
AcoustID lookup — enough for the same-audio duplicate groups.
`synced-lyrics-cli fingerprints scan [files…]` does the same headless
(no files = whole library). Fingerprinting needs the `fpcalc` binary
(Chromaprint): `chromaprint-tools` on Fedora, `libchromaprint-tools` on
Debian/Ubuntu, `chromaprint` on macOS Homebrew.

**Auto-tag (MusicBrainz):** right-click → *Auto-tag (MusicBrainz)…* looks
every selected track up by its current title/artist/album, previews the
matches (flagging tag changes), and applies on confirm — handy for
untagged or mistagged files. No API key needed (rate-limited to ~1
request/second by design). Headless: `synced-lyrics-cli autotag
<file|dir...> [--apply]`.

**Undo Rename:** batch and single renames record their `(old, new)` pairs;
*Undo Rename* (Tracks toolbar) moves files and their `.lrc` companions
back, refusing collisions. Headless: `synced-lyrics-cli filename-tags
<file|dir...> [--apply]`, `rename <file|dir...> --template '…' [--apply]`,
and `undo-rename`.

**Discogs covers:** the tag editor's *Fetch cover from Discogs…* fills
cover art (and parsed artist/album/year) from Discogs — add a free token
in Settings first. Headless: `synced-lyrics-cli tags <file>
--fetch-discogs-cover`.

**Album completeness (missing-track search):** *Find missing tracks* on an
album card (or *Scan missing tracks* for the whole library) looks up the
album's tracklist and lists the release tracks no local file matched, with
one-click YouTube search per missing song. It tries MusicBrainz first and
falls back to Deezer, iTunes, QQ Music and JioSaavn automatically — no API
keys required. Optional free keys in Settings unlock extra fallback catalogs,
each used only when its field is filled in:

| Catalog | Where to get the key (Settings → Custom API Keys) | Paid account? |
| --- | --- | --- |
| Discogs | discogs.com → Settings → Developers → Generate new token | Free |
| Last.fm | last.fm/api/account/create (Last.fm Pro required since 1 Dec 2026) | **Yes — Last.fm Pro** |
| Genius | genius.com/api-clients → Create an API client → Generate Access Token | Free |
| Musixmatch | developer.musixmatch.com → Apps → Create an app (paid plan for full lyrics) | **Yes — paid plan** |
| Spotify | developer.spotify.com/dashboard → Create app → Client ID + Client Secret | **Yes — Spotify Premium** |

Keys are stored in the OS credential store (or the settings file when no
store is available), never appear in logs, diagnostics, cache keys or error
messages, and are only sent over HTTPS to their own API host. The dialog
footer lists the catalogs active for the current scan.

While the whole-library scan runs, the dialog shows live progress, elapsed
time and ETA, a per-album lookup table, and a stats strip (Complete / Missing
/ Not found / Errors / Left). **Pause/Resume** holds the scan between albums,
**Stop** ends it early and keeps the results checked so far, and closing the
dialog (X or Esc) minimizes it to a floating pill above the player bar so the
scan keeps running while you listen. When it finishes, the dialog switches to
the **Results** list of missing tracks grouped by album (each row has a
one-click YouTube search) with a summary line, and **View scan log** toggles
back to the per-album lookup table. The results header has **Export** chips
for **CSV** (spreadsheet with album, artist, track, detail, catalog, search
query and YouTube search URL), **TXT** (grouped list plus a plain
`Artist - Title` search list for download tools), **HTML** (a styled report
that prints/saves as PDF from the browser) and **JSON**. Headless:
`synced-lyrics-cli missing-tracks [dir…] [--album/--artist/--query]
[--export report.html --format csv|txt|html|json]`.

Catalogs that need a paid account are marked in Settings with an amber
**Paid account required** badge and a note under the field, visible even when
the detailed guide is hidden:

- **Spotify**: the Web API requires Spotify Premium on the app owner's
  account — free Spotify accounts are blocked from the Web API.
- **Last.fm**: since 1 December 2026, creating a new API key and every
  non-scrobbling method (including album lookups) require Last.fm Pro on the
  key owner's account; free keys only work for scrobbling.
- **Musixmatch**: the free developer plan is evaluation-only and returns only
  30% of each song's lyrics; full lyrics need a paid Musixmatch plan (Basic
  from about $49/month).

Saving Settings checks every configured key against its provider with a
lightweight API call and shows ✓ verified or ✗ with the reason (invalid key,
rate limit, etc.), including when a key is valid but lacks the paid plan
required for album lookups (e.g. Last.fm error 33 → "requires Last.fm Pro").

**BPM, key, ISRC, label:** the editor also carries BPM, Musical Key,
ISRC, and Label fields (ID3 `TBPM`/`TKEY`/`TSRC`/`TPUB`, Vorbis
`BPM`/`INITIALKEY`/`ISRC`/`LABEL`, MP4 equivalents). They work in batch
patches, `--set bpm=128 --set musical-key=8A --set isrc=.. --set
label=..`, rename templates (`{bpm}`, `{musical-key}`, `{isrc}`,
`{label}`), and tag exports.

**Compare cover candidates…** opens the cover manager: folder artwork
plus MusicBrainz and Discogs front covers side by side (source, size,
dimensions). *Use cover* stages the pick into the editor — Save embeds
it. *Shrink oversized cover* downscales an embedded image larger than
1000px in place (snapshot first). Headless:
`synced-lyrics-cli covers <file>` lists candidates, `covers apply <file>
<n>` embeds one, `covers optimize <files…>` shrinks oversized covers, and
`covers fetch [dir|file…] [--all] [--dry-run]` fills missing album covers
across the configured/keyless cover sources.

**Match album to a MusicBrainz release…** (tag editor, album batch
mode) searches releases for the album, takes the best release, and
matches every local track to its tracklist by disc/track number, title,
artist, and duration. The preview shows each pairing; applying writes
album/artist fields, MBIDs, label, and track/disc numbers everywhere
(snapshot first, Undo Tags reverses). Headless:
`synced-lyrics-cli release-tag <files…> [--release-id <id> | --artist ..
--album ..] [--apply] [--fetch-cover]`.

**Write ReplayGain tags…** measures the selection (album-grouped) and,
after preview, embeds track+album gain/peak into the tags relative to
−14 LUFS — so other players normalize too, not just this app. A tag
snapshot is taken first. Requirements: none beyond decode time. The
same write is available from the track context menu, and Settings →
*Write ReplayGain tags* makes `replaygain scan` embed what it measures.
Headless: `synced-lyrics-cli replaygain write <files…|folder>`.

**Tag & Audio Health** (Health tab → *Tag & Audio Health…*, or
`synced-lyrics-cli tag-health [dirs…] [--apply]`) audits tags and audio
facts library-wide: missing title/artist/album/album-artist/year/
genre/track fields, implausible years/BPMs and track>total values,
album-inconsistent album-artist/year/genre, duplicate track numbers,
missing or mixed-album or oversized (>1000px / >1.5MB) covers, low
lossy bitrates, missing loudness, and unreadable files. Safe local
fixes (majority/filename tag fills, cover shrink, loudness measure —
plus ReplayGain tag writing when enabled) are previewed and applied
with a snapshot; network fixes stay manual.

**Restore Center** (*Restore…* on the Tracks toolbar, or
`synced-lyrics-cli history [list|restore <n>]`) lists every undoable
operation newest-first: tag snapshots, rename/organize manifests, and
timestamped lyrics versions (each overwrite now archives a labelled
version next to the `.lrc`, keeping the newest 20 per file). Restoring
a tag snapshot or rename first snapshots/saves a way back; restoring a
lyrics version archives the current file first.

**Organize…** (Tracks toolbar) plans moving the whole library under a
folder template (`{album-artist}/{album}/{track} - {title}`) with
collision/LRC checks per file, previews every move, then moves audio +
`.lrc` together and records a rename-undo manifest (Undo Rename /
Restore Center reverses). Headless:
`synced-lyrics-cli organize <root> --template '…' [--apply]`.

**Watched-folder automation:** Settings → *Performance & Scanning* can
auto-download missing lyrics, fetch covers (MusicBrainz/iTunes/Deezer),
and measure loudness (optionally writing ReplayGain tags) for newly scanned files,
and an optional *Inbox folder* is watched/scanned like a library folder
so dropped songs get processed automatically, then organized with the
tools above.

**Guided auto-sync:** in the lyrics editor (Synced toolbar →
*Auto-sync*), plain lines are timed by aligning them monotonically to
the best timed provider candidate and interpolating unmatched lines.
Headless: `synced-lyrics-cli autosync <file> [--reference <timed.lrc>]
[--anchors 0:12.0,40:150.0] [--dry-run]` — anchors fit tempo scale +
offset for a different-length reference performance.

**Import Playlist…** (Tracks toolbar) accepts Spotify/YouTube Music
CSV/JSON exports and text/M3U files: entries are fuzzy-matched against
the library (artist/title/duration, version-aware), matched and
unmatched/ambiguous entries are listed for review, and *Create
playlist* adds only confident matches. Headless:
`synced-lyrics-cli playlist import <file>` does the same, with fuzzy
fallback for unresolved `.m3u` entries too; `playlist create-from <name>
[find filters]` saves the current library filter as a playlist.

**Insights & media-server report:** *Insights* (Tracks toolbar)
summarizes play history — totals, streaks, top tracks/artists/albums/
genres/decades, forgotten favorites, unplayed albums
(`synced-lyrics-cli insights [--json]`). `synced-lyrics-cli
media-report [dirs…] [--json] [--export report.json]` judges every
track for Plex/Jellyfin/Navidrome: complete tags, embedded cover,
synced lyrics, and ReplayGain/loudness coverage.
- From your file manager you can also reach the editor directly:
  Windows Explorer → *Edit Tags with Synced Lyrics* (installer-registered;
  on Windows 11 it may sit under **Show more options…**), Linux → the
  *Edit Tags with Synced Lyrics* desktop action / Open With, macOS → Finder
  *Open With → Synced Lyrics*. All of these launch the app with
  `--edit-tags <file>`.

The same read/write is scriptable headless (see CLI section): `tags <file>`
prints the tags, `--set track=7/12 --cover new.jpg` edits them.

---

## Health dashboard

The **Health** tab audits the whole library:

- Metric cards (Synced/Plain/Missing/Suspicious/Wrong song/Offset/Length) act
  as filters.
- **Review safe fixes** previews a unified diff for every proposed repair
  before anything touches disk; apply all, or a single row. Repairs are
  resumable after a crash.
- Suspicious reasons are spelled out (wrong song, offset, ends too early,
  out-of-order lines…). If a warning is a false positive, **approve** the
  track's audit — it stays approved across rescans.

---

## Player

- Playback via the built-in engine (Rodio/Symphonia): queue drawer (`Q`),
  shuffle/repeat (Off/All/One), click-to-seek waveform, click a lyric line to
  jump, media keys / MPRIS / SMTC integration, mini-player (`P` / `Ctrl+P` or
  the player-bar button), fullscreen Now Playing stage (`F`).
- **Mini-player:** opens a separate always-on-top window and hides the main
  window so the two never overlap; closing the mini-player (its × button or
  the tray menu) brings the main window back.
- **System tray:** Settings → *Performance & Scanning* has *System tray icon*,
  *Close button hides to tray* and *Minimize to tray* toggles (all on by
  default). The tray menu offers Show/Hide window, Open/Close mini-player,
  Play/Pause, Next/Previous track and Quit; left-clicking the tray icon
  toggles the main window. Works on Linux (StatusNotifierItem), Windows
  (notification area) and macOS (menu bar).
- **Speed pill:** 0.5×–2×, remembered across sessions.
- **Crossfade pill (`F…`):** 0 s = gapless (next track is preloaded so there
  is no gap); 2–12 s equal-power crossfades.
- **Sleep pill (`Sleep`/`Z 15m`…):** cycles Off → 15/30/45/60/90 minutes of
  playback, then pauses → End of track. Remembered across sessions.
- **Manual queue:** tracks added with the row queue button (or
  `synced-lyrics-cli queue add`) play before the filtered-list advance and
  persist across sessions; the gapless preloader already holds the queued
  track, so handovers stay gapless.
- **ReplayGain** (Settings → Appearance & Lyrics Files): when on, playback
  is normalized to −14 LUFS using per-track loudness measured by
  `synced-lyrics-cli replaygain scan <dirs…>` (stored in the library DB;
  tracks without a measurement play at your normal volume).
- Volume/mute, repeat and shuffle persist across sessions.

---

## Keyboard shortcuts

Press **`?`** (or the header `?` button) in the app for this list anytime.

| Key | Action |
| :--- | :--- |
| `Space` | Play / pause |
| `S` | Stop |
| `N` / `.` / `Ctrl+Right` | Next track |
| `B` / `,` / `Ctrl+Left` | Previous track |
| `Left` / `Right` | Back / forward 10 s |
| `Up` / `Down` | Volume up / down |
| `M` | Mute |
| `L` | Lyrics drawer |
| `Q` | Queue drawer |
| `P` / `Ctrl+P` | Mini-player |
| `F` | Fullscreen Now Playing |
| `Ctrl+F` | Focus track search |
| `1`–`6` | Switch tabs: Tracks, Albums, Artists, Health, Settings, Logs |
| `?` | This shortcuts list |
| `[` / `]` | Lyrics offset −100 ms / +100 ms |
| `{` / `}` | Lyrics offset −500 ms / +500 ms |
| `0` | Reset lyrics offset |
| `Shift+S` | Write offset to the `.lrc` file |
| `Esc` | Close panel / overlay / exit fullscreen |

---

## Headless CLI

`synced-lyrics-cli` shares the GUI's library, settings (incl. keyring), cache
and quotas. Run `synced-lyrics-cli --help` for the full option list.

```bash
# Scan + fill missing lyrics for a folder tree
synced-lyrics-cli download --mode missing ~/Music

# One provider only, more parallelism, machine-readable summary
synced-lyrics-cli download --provider lrclib --workers 8 --json ~/Music

# Status counts without a GUI
synced-lyrics-cli status ~/Music

# Diagnostics: DB integrity, counts, quotas, log locations
synced-lyrics-cli doctor --json

# Providers + live quota/cooldown state
synced-lyrics-cli providers

# Chooser-style search for one song (prints the best lyrics with --text best)
synced-lyrics-cli search --artist "Cold Hart" --title Anxiety --text best

# Library search: filters incl. favorite / recent / duplicate
synced-lyrics-cli find cold hart --status missing
synced-lyrics-cli find --status duplicate --limit 20

# Suggest corrected tags for mistagged files (add --apply to write them)
synced-lyrics-cli identify "~/Music/song (1).mp3"
synced-lyrics-cli identify --apply "~/Music/song (1).mp3"

# Show / edit a file's full tag set (add --json for machine-readable output)
synced-lyrics-cli tags "~/Music/01. Song.mp3"
synced-lyrics-cli tags "~/Music/01. Song.mp3" --set track=1/12 --set album-artist="Nils Frahm"
synced-lyrics-cli tags "~/Music/01. Song.mp3" --cover ~/cover.jpg   # or --remove-cover / --fetch-cover
synced-lyrics-cli tags "~/Music/01. Song.mp3" --rename-template '{track} - {title}'
# Batch tag edits (dirs/globs), lyrics tag moves, lookups, snapshots
synced-lyrics-cli tags ~/Music/Album --set genre=Rock
synced-lyrics-cli tags ~/Music/Album --remove-embedded-lyrics
synced-lyrics-cli tags ~/Music/Album --musicbrainz --dry-run
synced-lyrics-cli tags ~/Music/Album --acoustid --apply
synced-lyrics-cli undo-tags
synced-lyrics-cli export-tags --format json --export ~/tags.json

# Batch identification / tagging / renaming (preview, then --apply)
synced-lyrics-cli identify --acoustid ~/Music/Album
synced-lyrics-cli identify --acoustid --apply ~/Music/Album
synced-lyrics-cli autotag ~/Music/Album --apply
synced-lyrics-cli filename-tags ~/Music/Album --apply
synced-lyrics-cli rename ~/Music/Album --template '{track} - {title}' --apply
synced-lyrics-cli undo-rename

# Health audit without the GUI; --apply fixes safe issues in place
# (timing offsets rewritten locally, missing/wrong-song re-downloaded)
synced-lyrics-cli health ~/Music
synced-lyrics-cli health --apply --dry-run ~/Music
synced-lyrics-cli health --apply --offset-only ~/Music
synced-lyrics-cli health --approve "~/Music/Artist/Album/01. Song.flac"

# Print a track's current lyrics (sidecar or embedded tags), optionally with translation
synced-lyrics-cli show "~/Music/Artist/Album/01. Song.flac"
synced-lyrics-cli show "~/Music/Artist/Album/01. Song.flac" --lang es

# One file: fetch best lyrics, or apply a specific provider candidate
synced-lyrics-cli fetch "~/Music/Artist/Album/01. Song.flac" --dry-run
synced-lyrics-cli fetch "~/Music/Artist/Album/01. Song.flac"
synced-lyrics-cli apply "~/Music/Artist/Album/01. Song.flac" --provider lrcmux --rank 1

# Favorites, ratings, deleting lyrics, writing your own lyrics, timing shifts
synced-lyrics-cli favorite "~/Music/Artist/Album/01. Song.flac"
synced-lyrics-cli favorite --unset "~/Music/Artist/Album/01. Song.flac"
synced-lyrics-cli rating "~/Music/Artist/Album/01. Song.flac" 5
synced-lyrics-cli delete-lyrics --dry-run "~/Music/Artist/Album/01. Song.flac"
synced-lyrics-cli write "~/Music/Artist/Album/01. Song.flac" --lyrics-file ~/my-lyrics.lrc
synced-lyrics-cli offset "~/Music/Artist/Album/01. Song.flac" -250
synced-lyrics-cli offset "~/Music/Artist/Album/01. Song.flac" -250 --rewrite

# Auto-translate lyrics (one file or a folder/album; MyMemory free API)
synced-lyrics-cli translate "~/Music/Artist/Album/01. Song.flac" --lang es
synced-lyrics-cli translate ~/Music/Album --lang es --json

# Terminal playback with synced lyric lines (queue/shuffle/repeat/volume/speed)
synced-lyrics-cli play "~/Music/Artist/Album/01. Song.flac" --lyrics
synced-lyrics-cli play --playlist favourites --shuffle --repeat all --volume 0.8
synced-lyrics-cli play --queue --duration 30 --no-record-play

# Library folders + settings without opening the GUI
synced-lyrics-cli directories list
synced-lyrics-cli directories add ~/Music
synced-lyrics-cli directories remove ~/Music-olddir
synced-lyrics-cli settings show
synced-lyrics-cli settings get prefer_word_sync
synced-lyrics-cli settings set lrclib.enabled false
synced-lyrics-cli settings set musixmatch_api_key -          # reads stdin
synced-lyrics-cli settings set lastfm_api_key -              # catalog keys too
synced-lyrics-cli settings verify                           # live-check configured keys
synced-lyrics-cli cache stats                               # covers/waveforms/lyrics cache
synced-lyrics-cli cache clean --dry-run

# Logs tail / export, and update check
synced-lyrics-cli logs --lines 100
synced-lyrics-cli logs --export ~/logs-export.txt
synced-lyrics-cli update

# Playlists (M3U import/export, save a find filter), manual queue, duplicates, lyrics bundle
synced-lyrics-cli playlist import ~/playlists/favs.m3u
synced-lyrics-cli playlist export favourites ~/favs.m3u
synced-lyrics-cli playlist show favourites
synced-lyrics-cli playlist create-from "Road Trip" --status synced --genre rock --min-rating 4
synced-lyrics-cli queue add "~/Music/Artist/Album/01. Song.flac"
synced-lyrics-cli queue list
synced-lyrics-cli duplicates            # list groups (keeper marked)
synced-lyrics-cli duplicates --apply   # move extras into _Duplicates/
synced-lyrics-cli bundle export ~/lyrics-bundle.tar
synced-lyrics-cli bundle import ~/lyrics-bundle.tar --dest ~/Music

# Per-folder coverage + richer find filters/sorts (fuzzy text, ratings, playlists)
synced-lyrics-cli status --by-folder /mnt/data/Music
synced-lyrics-cli find --genre rock --year 1990s --sort plays --desc
synced-lyrics-cli find --status word-synced --min-bitrate 1000
synced-lyrics-cli find --status rated --min-rating 4 --sort rating --desc
synced-lyrics-cli find --album Anxiety --playlist favourites --json
synced-lyrics-cli albums --no-cover
synced-lyrics-cli artists

# Measure loudness for ReplayGain playback (stores LUFS in the library DB)
synced-lyrics-cli replaygain scan ~/Music
synced-lyrics-cli replaygain show "~/Music/Artist/Album/01. Song.flac"
# ...or embed ReplayGain gain/peak into the tags themselves (snapshot first)
synced-lyrics-cli replaygain write ~/Music/Artist/Album/*.flac --dry-run
synced-lyrics-cli replaygain write ~/Music/Artist/Album/*.flac

# Tag & audio audit (missing/invalid tags, covers, bitrates, loudness)
synced-lyrics-cli tag-health ~/Music
synced-lyrics-cli tag-health ~/Music --apply          # safe local fixes only

# Restore Center: tag snapshots, renames, lyrics versions
synced-lyrics-cli history
synced-lyrics-cli history restore 1

# Cover candidates / shrink oversized embedded covers / batch missing-cover fetch
synced-lyrics-cli covers "~/Music/Artist/Album/01. Song.flac"
synced-lyrics-cli covers apply "~/Music/Artist/Album/01. Song.flac" 1
synced-lyrics-cli covers optimize "~/Music/Artist/Album/01. Song.flac"
synced-lyrics-cli covers fetch ~/Music --album Anxiety --dry-run

# Whole-album MusicBrainz release tagging (picker when ambiguous)
synced-lyrics-cli release-tag ~/Music/Artist/Album/*.flac --dry-run
synced-lyrics-cli release-tag ~/Music/Artist/Album/*.flac --apply

# Organize the library into folders by template (preview, then --apply)
synced-lyrics-cli organize ~/Music --template '{album-artist}/{album}/{track} - {title}'
synced-lyrics-cli organize ~/Music --template '{album-artist}/{album}/{track} - {title}' --apply

# Guided plain-lyrics auto-sync (timed reference or best provider candidate)
synced-lyrics-cli autosync "~/Music/Artist/Album/01. Song.flac" --dry-run
synced-lyrics-cli autosync "~/Music/Artist/Album/01. Song.flac" --reference ~/ref.lrc

# Online playlist exports (Spotify/YouTube CSV/JSON) fuzzy-matched to the library
synced-lyrics-cli playlist import ~/Downloads/Playlist1.csv

# Listening insights + media-server readiness report
synced-lyrics-cli insights
synced-lyrics-cli media-report --json ~/Music

# Album completeness (missing tracks) + report export
synced-lyrics-cli missing-tracks ~/Music --json
synced-lyrics-cli missing-tracks --album Anxiety --export ~/missing.html --format html

# Library database backup / restore
synced-lyrics-cli backup ~/backups/
synced-lyrics-cli restore ~/backups/library-1734000000.sqlite3 --yes
```

The CLI covers every terminal-scriptable feature of the GUI. The remaining
GUI-only surfaces are inherently interactive/desktop: the visual lyrics/tag
editors, tray icon, mini-player, themes, folder watcher, OS media keys, and
the in-app update installer (the CLI's `update` only checks for a release).

Exit codes: `0` ok · `1` failures (downloads with errors, unreadable files,
fatal errors) · `2` bad command line. Most commands accept `--json` for
scripts. Example cron line (nightly top-up of missing lyrics):

```
17 3 * * * /usr/bin/synced-lyrics-cli download --mode missing /mnt/data/Music >> ~/.local/share/synced-lyrics/cli.log 2>&1
```

---

## Your data, backups, and privacy

Data directory (override with `SYNCED_LYRICS_DATA_DIR`):

| OS | Location |
| :--- | :--- |
| Linux | `$XDG_DATA_HOME/synced-lyrics` (default `~/.local/share/synced-lyrics`) |
| Windows | `%APPDATA%\SyncedLyrics` |
| macOS | `~/Library/Application Support/SyncedLyrics` |

Contents:

| File | What it is |
| :--- | :--- |
| `library.sqlite3` (+ `-wal`/`-shm`) | Tracks, statuses, offsets, favorites, history, caches, resumable jobs. |
| `settings.json` | Preferences. API keys are **not** in here (OS keyring). |
| `provider_limits.json` | Persisted per-provider quota/cooldown state. |
| `app.log` / `app.log.bak` | Timestamped diagnostics (rotates at 10 MB). Level via `RUST_LOG=error|warn|info|debug`. |
| `panic.log` / `.bak` | Crash reports with backtraces (rotates at 10 MB). |
| `backups/` | Created by **Settings → Backup Library** and `synced-lyrics-cli backup`. |

Backing up: click **Backup Library** (Settings → About) or run
`synced-lyrics-cli backup`. This writes one consistent `library-<timestamp>.sqlite3`
(use `VACUUM INTO`, so it's safe while the app runs — don't copy the live
`.sqlite3`/`-wal` files by hand). Restore with `synced-lyrics-cli restore
<file> --yes` (it saves the current DB next to it as `library-pre-restore-…`
first). Your `.lrc` files and audio are never part of the database backup —
back those up with your normal file backup.

Support: **Settings → Copy Diagnostics** puts a report on the clipboard
(version, DB integrity, counts, provider toggles/quotas, log tails). It
contains paths and log lines, but **no API keys** — safe to paste into an
issue. **Open Data Folder** jumps straight to the files above. The **Logs**
tab shows Missing/Suspicious lists, play/download history, and rejected
batch results, and **Export** writes them (plus the `app.log` tail) to
`logs-export-<timestamp>.txt` in the data dir.

---

## Troubleshooting

- **"No matching lyrics found"** — Check tags/filenames (see scanning tips),
  try **Identify** on the row, then search manually in the chooser with
  corrected title/artist fields. Remote-only tracks (live/bootleg/cover
  versions) may genuinely have no synced lyrics; plain is kept as-is.
- **A provider shows `(off)` / is missing from menus** — you disabled it (or,
  for Musixmatch, no API key is set) in Settings. Re-enable it there; menus
  update immediately.
- **Daily limit reached** — that provider is paused until its reset
  countdown (shown in Settings/batch). Other providers keep working. Use the
  cache period + self-hosted LRCLib to avoid public caps on huge libraries.
- **Startup log says `Audio playback error: Cannot open file (os error 2)`** —
  the restored previous track was moved/deleted since last session. Harmless;
  press play on any track.
- **Something looks wrong in the library** — run
  `synced-lyrics-cli doctor --json` (checks DB integrity), then rescan the
  folder (Refresh). If integrity fails, restore the newest backup with
  `synced-lyrics-cli restore … --yes`.
- **Where are the logs?** `app.log` next to the database (see table above),
  or **Settings → Open Data Folder**. For verbose provider/audio traces:
  `RUST_LOG=debug lyrics-desktop`.
- **Lyrics exist but show as Missing** — make sure the sidecar shares the
  audio file's exact stem (`Song.flac` ↔ `Song.lrc`), or embed lyrics in the
  audio tags (Settings → *Embed Lyrics in Audio Tags* for future downloads).

---

*Building from source, packaging, and development: see the
[README](https://github.com/Sandeep2062/Synced-Lyrics-GUI#readme).*
