# 🎵 Synced Lyrics GUI

<div align="center">

<img src="assets/icon.png" alt="Synced Lyrics GUI Logo" width="80" height="80" />

### Fast, Minimalist Native Desktop Lyrics Manager & Karaoke Player

[![GitHub Release](https://img.shields.io/github/v/release/Sandeep2062/Synced-Lyrics-GUI?color=8b5cf6&style=flat-square)](https://github.com/Sandeep2062/Synced-Lyrics-GUI/releases)
[![License: CC BY-NC 4.0](https://img.shields.io/badge/License-CC%20BY--NC%204.0-lightgrey.svg?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-2021_Edition-orange.svg?style=flat-square)](https://www.rust-lang.org/)
[![GUI: Slint](https://img.shields.io/badge/GUI-Slint_1.9-7c3aed.svg?style=flat-square)](https://slint.dev/)
[![Platforms](https://img.shields.io/badge/Platforms-Windows_%7C_macOS_%7C_Linux-22c55e.svg?style=flat-square)](#-installers--pre-built-binaries)
[![Build Status](https://img.shields.io/github/actions/workflow/status/Sandeep2062/Synced-Lyrics-GUI/rust.yml?branch=main&style=flat-square)](https://github.com/Sandeep2062/Synced-Lyrics-GUI/actions)

*A blazing-fast, lightweight native desktop application built with **Rust** and **Slint** featuring dark & light themes for discovering, auditing, editing, embedding, and playing time-synchronized (`.lrc`) and plain-text lyrics for your local music collection.*

[**Features**](#features) • [**App Showcase**](#app-showcase) • [**How It Works**](#how-it-works) • [**Getting Started**](#getting-started) • [**User Guide**](docs/USER_GUIDE.md) • [**Git & Contribution Guide**](#git-workflow) • [**Releases**](#releases)

</div>

---

<a id="app-showcase"></a>
## 📸 App Showcase

<div align="center">
  <img src="assets/screenshot.png" alt="Synced Lyrics GUI Main Library" width="100%" />
  <p><em>Layered dark theme with WCAG AA contrast, instant search & status filters (including Audit), 144-bar waveform scrubbing, Shuffle & Repeat, and integrated playback.</em></p>
</div>

<br/>

### Interface Highlights

| Fullscreen Now Playing Stage | Synchronized Karaoke Drawer |
| :---: | :---: |
| <img src="assets/screenshot-now-playing.png" alt="Fullscreen Now Playing Stage" width="100%" /> | <img src="assets/screenshot-lyrics.png" alt="Synchronized Lyrics Drawer" width="100%" /> |
| *Immersive stage with cover-tinted ambient backdrop, 144-bar waveform scrubber, and centered auto-scrolling lyrics.* | *Real-time auto-scrolling synced lyrics, active line highlighting, click-to-seek, and offset fine-tuning.* |

| Lyrics Health Dashboard | Live Batch Download & Rejection Reasons |
| :---: | :---: |
| <img src="assets/screenshot-health.png" alt="Lyrics Health Dashboard" width="100%" /> | <img src="assets/screenshot-batch.png" alt="Live Batch Download Dashboard" width="100%" /> |
| *Library-wide audit for wrong-song, timing offset, and length issues with diff previews before touching disk.* | *Per-provider status, explicit rejection reasons (`artist mismatch`, low score, bad timing), and clickable rows to open the provider chooser.* |

| Compare Lyrics Across Providers | Synced Lyrics Editor |
| :---: | :---: |
| <img src="assets/screenshot-chooser.png" alt="Compare Lyrics Across Providers" width="100%" /> | <img src="assets/screenshot-editor.png" alt="Synced Lyrics Editor" width="100%" /> |
| *Query every enabled provider live, compare match scores and durations side by side, and audition synced or plain candidates before saving.* | *Line-by-line timestamping with live audio scrubbing, one-click playhead stamping, per-line nudges, and bulk timing shifts.* |

| Multi-Provider Settings | Album Grid |
| :---: | :---: |
| <img src="assets/screenshot-settings.png" alt="Settings View" width="100%" /> | <img src="assets/screenshot-albums.png" alt="Albums Grid" width="100%" /> |
| *Toggle providers (LRCLib, Musixmatch, NetEase, Megalobiz, Genius, LRCmux, BetterLyrics, AMLL, Unison, QQ Music), switch Dark/Light themes, embed lyrics in tags, and back up / diagnose your library.* | *Browse your collection by albums and artists with automatic cover extraction and sync completion badges.* |

| Tag Editor |
| :---: |
| <img src="assets/screenshot-tags.png" alt="Mp3tag-Style Tag Editor" width="100%" /> |
| *Right-click any track → Edit Tags…: the full Mp3tag field set plus cover art, From-filename prefill, rename-from-tags templates, MusicBrainz cover fetch — and Ctrl/Cmd+click multi-select batch editing where only touched fields change.* |

| Crisp Light Mode |
| :---: |
| <img src="assets/screenshot-light.png" alt="Light Mode Theme" width="100%" /> |
| *Full WCAG AA light palette toggleable live from Settings and persisted across sessions.* |

---

<a id="features"></a>
## ✨ Features

- 🎨 **Dark & Light Themes**: Native desktop GUI built using [Slint](https://slint.dev/) with a high-contrast layered dark palette (`#0D1117` canvas) and a full light theme, switchable live in Settings and persisted across sessions. Fluid 60fps performance, zero webview, zero electron bloat, and a small memory footprint: **~71 MB private / ~126 MB working set when idle** (measured on Windows with a 10-track library, flat over 50 s of idle time; CPU stays under 1 % of a single core).
- 🎤 **Karaoke Player & Lyrics Viewer**:
  - Built-in native audio engine powered by [Rodio](https://github.com/RustAudio/rodio) and [Symphonia](https://github.com/pdeljanov/Symphonia).
  - Smooth auto-scrolling lyrics with cubic-bezier easing, active line highlighting, word-level karaoke transitions, and click-to-seek playback.
  - Manual-scroll pause: browsing away pauses auto-scroll and displays a floating "Jump to current" recovery pill.
  - Fullscreen Now Playing Stage (`F`): immersive visual stage with 144-bar RMS/peak waveform scrubber, large cover art, and synced lyrics.
  - Floating Mini-Player Mode (`P` / `Ctrl+P` or the player-bar button): a separate always-on-top window with cover, transport controls, and real-time active lyric ticker. Turning it on hides the main window; closing it brings the main window back.
  - **System tray** (Linux StatusNotifierItem, Windows notification area, macOS menu bar): show/hide window, mini-player, play/pause, next/previous and quit from the tray; close-to-tray and minimize-to-tray toggles in Settings.
  - Slide-Out Play Queue Drawer (`Q`): view upcoming tracks with track numbers, durations, Shuffle/Repeat toggles, and click-to-play.
  - **Shuffle & Repeat (`Off` / `All` / `One`)**: accessible from both the player bar and queue drawer, persisted across sessions.
  - **Playback speed, crossfade & sleep timer**: speed pill (0.5×–2×); crossfade pill (0 s = gapless preloaded advance, 2–12 s equal-power fades); sleep pill (15–90 min of playback or end-of-track, then pause). All persisted across sessions.
  - Interactive 144-bar audio waveform scrubber cached in SQLite across sessions.
  - Per-Track Offset Toolbar: appears under the lyrics only once a track has a non-zero offset, so it never covers a lyric line. Adjust timing on-the-fly (`[`/`]` or `-`/`+` for `±100ms`, `{`/`}` for `±500ms`, `0` to reset) and write directly to `.lrc` with one click (`Shift+S`).
  - Persistent volume and mute state saved to disk across app sessions, plus system-wide **Global Media Keys** (Windows `RegisterHotKey`, Linux MPRIS via `zbus`, macOS `MPRemoteCommandCenter`).
  - Comprehensive keyboard navigation (`Space` play/pause, `S` stop, `Left`/`Right` 10s skip, `N`/`B` or `,`/`.` or `Ctrl+Left`/`Right` prev/next track, `Up`/`Down` volume, `M` mute, `L` lyrics drawer, `Q` queue, `P` / `Ctrl+P` mini player, `F` fullscreen, `Ctrl+F` focus search, `1`–`6` switch tabs (Tracks…Logs), `?` shows the shortcuts cheat sheet, `Esc` dismisses).
- 🏷️ **Mp3tag-Style Tag Editor**:
  - Right-click any track (or use its tag button) → **Edit Tags…**: Title, Artist, Album, Album Artist, Composer, Genre, Year, Track/Disc (number/total), Comment, Compilation, and embedded cover art (replace/remove, with the size/type info line) — written to the file's ID3/Vorbis/MP4 tags via Lofty, preserving embedded lyrics and every other tag. Clearing a field clears that tag.
  - **Batch editing**: Ctrl/Cmd+click (Shift for ranges) multi-selects tracks; Edit Tags then applies only the fields you touched — untouched fields keep each file's values, an edited blank clears everywhere. **From filename** prefills fields from the file name, **Rename file** applies a `{track} - {title}` template to the file + its `.lrc`, and **Fetch cover from MusicBrainz** fills missing artwork automatically.
  - **Album/Artist tag editing**: right-click an album card (or use *Edit Tags (Album)* / *(Artist)* in the detail page) to batch-edit every track at once; per-track tag buttons live in album/artist detail rows too.
  - **Batch converters & missing covers**: in batch mode, *Filename → Tags (all)* retags a whole selection from its file names and *Rename all…* previews a Tags → Filename run (collisions flagged) before anything moves. Albums has a *No cover only* filter and *Fetch missing covers*, which runs as a background job with its own progress dialog (percentage, elapsed/ETA, current album, Filled/Not found/Errors/Left counters, per-source activity log, Pause/Resume/Stop) and a floating pill when minimized. Each album is queried in parallel across MusicBrainz/Cover Art Archive, iTunes and Deezer — plus Spotify, Last.fm and Discogs when their keys are configured — and sources that keep failing are skipped for the rest of the run.
  - **Embedded-lyrics actions** in the tag editor: see the embedded-lyrics size/sync line, *Extract to .lrc*, or *Embed sidecar* into the tags.
  - **MusicBrainz IDs & fingerprint ID**: Track/Release/Artist/Album-Artist MBID and AcoustID fields (note: the recording MBID does not round-trip through MP3 yet — Lofty 0.22 drops ID3 UFID writes; Vorbis/MP4 are unaffected). **Look up MusicBrainz tags…** fills fields from a recording search; **Identify by fingerprint (AcoustID)** fingerprints via `fpcalc` (Chromaprint) and fills tags from the match — needs a free AcoustID key in Settings.
  - **Duplicates cleanup with preview**: the Duplicates filter's *Resolve duplicates…* shows keeper (highest bitrate) vs. extras; confirming moves extras into `_Duplicates` folders.
  - **Library tag export**: *Export Tags…* (Tracks toolbar) dumps every track's full tag set as CSV/JSON; `synced-lyrics-cli export-tags` does the same headless.
  - **Undo Tags**: batch saves, Filename → Tags, AcoustID applies, and embedded-lyrics removal snapshot tags+covers first (last 10 kept) — *Undo Tags* / `synced-lyrics-cli undo-tags` restores them.
  - **Batch fingerprint ID**: multi-select → *Identify (AcoustID)…* fingerprints (`fpcalc`) and previews MusicBrainz matches before applying. Cached fingerprints power Health wrong-song mismatch flags (Health fixes now search by the fingerprint-matched recording) and same-audio-by-fingerprint duplicate groups in the cleanup preview. Right-click → *Fingerprint (no key)* caches fingerprints keylessly (`synced-lyrics-cli fingerprints scan` too), and *Auto-tag (MusicBrainz)…* batch-fixes untagged/mistagged selections with a preview.
  - **Undo Rename** (Tracks toolbar) reverses the last tag-editor rename, files + `.lrc` together.
  - **Discogs covers**: *Fetch cover from Discogs…* in the tag editor (free token in Settings; `tags --fetch-discogs-cover` headless).
  - **Extra tag fields**: BPM, musical key, ISRC, and label in the editor, batch patches, `tags --set`, filename templates, and CSV/JSON export.
  - **Cover manager**: *Compare cover candidates…* in the tag editor lists folder art + MusicBrainz + Discogs candidates to stage, and shrinks oversized embedded covers in place (`covers` CLI for candidates/apply/optimize).
  - **Release-level tagging**: *Match album to a MusicBrainz release…* matches a whole album to one release's tracklist (disc/track/title/duration), previewing album fields, MBIDs, label, and track/disc numbers (`release-tag` CLI with a release picker).
  - **Write ReplayGain tags**: measure and embed track+album gain/peak (relative to −14 LUFS) into the files themselves, snapshot-first (`replaygain write`, context menu, tag-editor button) — or let Settings do it during loudness scans.
  - **Library organizer**: *Organize…* moves the whole library into a folder template (`{album-artist}/{album}/{track} - {title}`) with a collision-checked preview; moves are undoable (`organize` CLI mirrors it).
  - **Restore Center**: every tag snapshot, rename, and timestamped lyrics version in one list (*Restore…* toolbar / `history` CLI) — restoring is itself undoable.
  - **Tag & Audio Health** (Health tab button / `tag-health`): missing or invalid tags, inconsistent album fields, duplicate track numbers, missing/mixed/huge covers, low bitrates, and missing loudness — with previewed safe fixes.
  - **Album completeness (missing-track search)**: *Find missing tracks* on an album (or *Scan missing tracks* library-wide) diffs your files against the album's tracklist from MusicBrainz, with automatic fallbacks to Deezer, iTunes, QQ Music and JioSaavn — no keys needed. The whole-library scan runs as a background job with the same dialog/pill as batch download and cover fetch (live progress, elapsed/ETA, Pause/Resume, Stop, stats strip, results list + scan log toggle), and the missing list exports as CSV, TXT, HTML (printable to PDF) or JSON with YouTube search links. Optional keys in Settings unlock extra catalogs (Discogs, Last.fm, Genius, Musixmatch, Spotify); each one is only used when filled in, and the Settings card links straight to where to get each key. Keys that need a paid account are marked with an amber *Paid account required* badge: Spotify's Web API needs Spotify Premium on the app owner's account, Last.fm needs Last.fm Pro (since 1 Dec 2026) for new keys and album lookups, and Musixmatch's free developer plan is evaluation-only (30% lyrics preview) so full lyrics need a paid plan. Saving checks every configured key against its API and reports any that are wrong.
  - **Watched-folder automation**: optionally auto-download lyrics, fetch covers (MusicBrainz/iTunes/Deezer), and measure loudness for newly scanned files (Settings), plus an optional watched *inbox* folder.
  - **Guided lyric auto-sync**: the lyrics editor's *Auto-sync* transfers timings from the best timed candidate onto your plain lines (`autosync` CLI, with `--anchors` tempo fitting).
  - **Online playlist import**: *Import Playlist…* fuzzy-matches Spotify/YouTube Music CSV/JSON exports (and unresolved M3U entries) against the library with a review list before creating the playlist.
  - **Listening insights + media-server report**: play-count/recency insights (*Insights* / `insights` CLI) and a Plex/Jellyfin/Navidrome readiness report (`media-report` CLI).
  - The same editor opens from your file manager on every OS: Explorer's **Edit Tags with Synced Lyrics** verb (Windows installer), the Linux **Edit Tags** desktop action, Finder **Open With → Synced Lyrics** (macOS) — all launch `--edit-tags <file>` — and `synced-lyrics-cli tags <file> --set track=7/12 --cover cover.jpg --rename-template '{track} - {title}'` does it headless.
- 🏷️ **Track Identification & Optional Audio Tag Embedding**:
  - Identifies mistagged or filename-only tracks without automatically altering your audio files; shows suggested artist, title, and album with confidence score for one-click approval.
  - Optional **"Embed Lyrics in Audio Tags"** setting writes synced/plain lyrics directly into `ID3` / `Vorbis` / `MP4` metadata tags alongside `.lrc` files so lyrics travel with your music to external players.
- 🔍 **Instant Filtering (`All`, `Missing`, `Plain`, `Synced`, `Audit`, `Favorites`, `Recent`, `Duplicates`)**:
  - Filter tracks directly by lyrics status — including flagged `Audit` tracks — or by hearted favorites, recently played, and normalized duplicate artist+title groups. Search is fuzzy and Unicode-aware (diacritic-folded, typo-tolerant), and `Ctrl+F` jumps straight to it.
- 🔄 **5 Intelligent Download Modes**:
  - **Smart Update (combined)**: One merged pass over tracks with missing, plain, or suspicious lyrics — fills gaps, upgrades plain to synced, and repairs bad timing in a single run.
  - **Missing Only**: Searches lyrics exclusively for tracks lacking an `.lrc` file.
  - **Upgrade Plain → Synced**: Detects plain `.lrc` files without timestamps and searches for synchronized versions. When no synced version exists, the original plain lyrics stay intact on disk and the track is logged as `KEPT PLAIN`.
  - **Fix Suspicious**: Audits your library for mismatched lyrics (timestamps exceeding audio duration, ending too early, or mismatched titles) and cross-checks all providers for the best version.
  - **Replace All**: Force re-downloads and updates lyrics for all tracks.
- 🩺 **Lyrics Health Dashboard & Repair Preview**:
  - Audits the whole library for synced, plain, missing, suspicious, and timing-offset issues in one scan.
  - Previews unified diffs for every proposed fix before anything touches disk (`Review safe fixes`), so you can approve the exact line changes.
  - Adjusts detected timing offsets in place, and persists crash-resumable repair batches in SQLite so an interrupted run picks up where it stopped.
- 🔍 **Compare Lyrics Across Providers ("Search All Platforms")**:
  - Queries every enabled provider live, showing per-provider status and match scoring side by side.
  - Synced/Plain toggle with a live audio audition of any candidate before you commit it to disk.
- ✍️ **Dedicated Synced Lyrics Editor**:
  - LRCGET-style line-by-line timestamping, bulk timing shifts for whole-song corrections, and freeform plain-text editing.
- ⚡ **Multi-Platform Search & Native Lyrics Aggregation**:
  - Queries **LRCLib**, **LRCmux**, **BetterLyrics**, **AMLL**, **Unison**, **QQ Music**, **NetEase**, **Megalobiz**, and **Genius** (plus **Musixmatch** when a personal API key is configured) and ranks every candidate by match score, timing agreement, and LRC quality — with an optional preference for word-timed (karaoke) lyrics on near-ties.
  - Providers you disable in Settings are excluded everywhere (batch, chooser, source menus show them greyed `(off)`, CLI), and menus fall back to *All Enabled* automatically.
  - Configurable self-hosted LRCLib instance URL support.
  - Adaptive per-provider rate limiting, exponential backoff, non-blocking cooldowns on HTTP 429, and a positive/negative lyrics cache so repeat batch runs don't re-spend quota.
- 📊 **Live Download Dashboard & Progress**:
  - Real-time provider status pills (🔍 Searching, ✅ Synced found, 📝 Plain found, ❌ Not found / rejection reason, ⏸ Rate limited).
  - Activity log shows why rejected candidates failed (`artist mismatch`, `score X% < Y%`, `bad timing audit`), and clicking any `NOT FOUND`, `KEPT PLAIN`, or `ERROR` row opens **Compare Lyrics Across Providers** directly for manual audition.
  - Live `Elapsed` and `Remaining` (ETA) timers, pause/resume/cancel controls, auto-dismissing completion pill, and native OS desktop notifications when a run finishes.
- 🖥️ **Headless CLI (`synced-lyrics-cli`)**: ships in every package and shares the GUI's library, settings, cache, and quotas — `scan`, `status`, `download` (all modes, `--provider`, `--workers`, `--json`), `fetch`/`apply`, `doctor`, `providers`, `search`, `find` (filters/sorts incl. ratings, favorites, playlists, fuzzy search), `albums`/`artists`, `identify` (filename/LRCLib + batch AcoustID), `tags` (single/batch edit, covers, embedded lyrics, snapshots), `autotag`, `filename-tags`, `rename`/`undo-rename`, `missing-tracks` (album completeness + CSV/TXT/HTML/JSON export), `covers` (candidates + batch missing-cover fetch), `health`/`tag-health` (audit, safe fixes, approve), `show`/`write`/`offset`/`autosync`/`translate`, `favorite`/`rating`/`delete-lyrics`, `play` (terminal playback with queue/shuffle/repeat/lyrics), `playlist` (incl. create-from filters), `queue`, `duplicates`, `bundle`, `replaygain`, `smart-playlists`, `settings` (verify keys), `cache`, `logs`, `update` (check), `backup`, `restore`. See the [User Guide](docs/USER_GUIDE.md#headless-cli).
- 👁️ **Live Folder Watcher & "Open With"**: files added to watched folders appear after a short debounce without a manual refresh; launching the app with files/folders on the command line imports them (and plays the first audio file).
- 📋 **Logs, Diagnostics & Library Backup**: a real Logs tab (Missing/Suspicious/History/Rejected, searchable, exportable) fed from the database; persistent `app.log`/`panic.log` files with rotation; Settings → **Open Data Folder**, **Copy Diagnostics** (no secrets), and **Backup Library** (consistent `VACUUM INTO` snapshot).
- 🗄️ **Persistent Library & Instant Incremental Scanning**:
  - Embedded SQLite database (`WAL` mode) tracking directories, tracks, lyrics status, and query history.
  - Fast incremental `mtime` diffing: skips unchanged files during directory rescans for near-instant library updates.
  - Parallel background artwork extraction: reads embedded tags (`ID3`, `Vorbis`, `MP4`) and folder covers (`cover.jpg`, `folder.jpg`, etc.).
  - Disk-backed 192px thumbnail cache for instantaneous cover loading on launch.
- 🌐 **Cross-Platform & Portable**:
  - Native standalone installers and portable packages for Windows, macOS, and Linux.

---

<a id="providers"></a>
## 🔑 API Keys & Provider Details

| Provider | Lyrics Type | Authentication | Default Speed | Notes |
| :--- | :--- | :--- | :--- | :--- |
| **LRCLib** | Synced & Plain | None (Public) | ~120 req/min | Primary provider with fast synced/plain coverage. Supports custom self-hosted instance URLs. |
| **NetEase** | Synced & Plain | None | ~90 req/min | Strong international and Asian catalog coverage. |
| **Megalobiz** | Synced | None | ~30 req/min (1,000/day) | Community LRC fallback. Automatically pauses/cools down when the daily quota (`HTTP 429`) is reached without stalling the batch. |
| **Genius** | Plain only | Public Web Search + Optional Token | ~60 req/min | Plain-text fallback using public web search (with native TLS/`curl` fallback on Cloudflare challenges) or an optional Client Access Token in Settings. |
| **Musixmatch** | Synced & Plain | Personal API Key (Optional; paid plan for full lyrics) | ~40 req/min | Upstream retired anonymous desktop tokens; only queried when enabled with a personal API key in Settings. Free developer plan is evaluation-only (30% lyrics preview). |
| **LRCmux** | Synced, word-timed | None | ~60 req/min | Aggregator over Deezer/KuGou/YouTube-Music synced sources. |
| **BetterLyrics** | Synced, word-timed | None | ~60 req/min | TTML word-sync source, converted to enhanced LRC. |
| **AMLL** | Synced, word-timed | None | ~60 req/min | Hand-timed TTML database, converted to enhanced LRC. |
| **Unison** | Synced + Plain | None | ~60 req/min | Community TTML/LRC uploads via BetterLyrics infra. |
| **QQ Music** | Synced, word-timed | None | ~60 req/min | Direct QQ Music (QRC→enhanced LRC); strong CJK catalogue. |

Rate limits are respected (per-provider limiters, `Retry-After` cooldowns, results caching) — never bypassed. For very large libraries, a self-hosted LRCLib instance removes public-instance caps entirely.

---

<a id="how-it-works"></a>
## 🧠 How It Works (Architecture & Internals)

Synced Lyrics GUI is structured as a modular Cargo workspace consisting of three crates:

```
Synced-Lyrics-GUI/
├── crates/
│   ├── lyrics-core/       # Headless core engine (logic, DB, scanner, audio, providers)
│   ├── lyrics-desktop/    # Native Slint UI application & audio player loop
│   └── lyrics-cli/        # synced-lyrics-cli headless front end (scan/download/doctor/…)
├── assets/                # Application icons and preview screenshots
├── packaging/             # Packaging scripts (Inno Setup, DMG, AppImage, Debian)
└── docs/                  # User guide and architecture specs/plans
```

### Architecture Diagram

```mermaid
flowchart TD
    subgraph UI ["Desktop Frontend (crates/lyrics-desktop)"]
        Slint["Slint UI 1.9 (MainWindow)\n• Tracks, Albums, Artists, Health, Settings\n• Side Lyrics & Queue Drawers\n• Now Playing Stage & Mini-Player\n• Provider Chooser, Lyrics Editor & Health Diff Modals"]
        PlayerLoop["Playback & Waveform Loop\n• 100ms position timer\n• 144-bar RMS/peak waveform\n• Auto-scroll & word-level karaoke\n• Global media keys (Win/MPRIS/macOS)"]
    end

    subgraph Core ["Core Engine (crates/lyrics-core)"]
        Scanner["Incremental Scanner\n• mtime cache diffing\n• Audio metadata parsing (Lofty)"]
        ArtLoader["Parallel Art Loader\n• Embedded ID3/Vorbis tags\n• Folder covers\n• Disk thumbnail store"]
        DB[(SQLite Database - WAL mode\n• Tracks, dirs, waveform cache\n• Resumable health repair batches)]
        AudioEngine["Rodio Audio Engine\n• Symphonia decoders\n• RMS/peak waveform sampler"]
        DownloadEngine["Batch Download & Health Pipeline\n• 5 Intelligent modes + Health auditor\n• Adaptive rate limiter & backoff"]
    end

    subgraph Providers ["External Lyrics Providers"]
        LRCLib["LRCLib API"]
        Musixmatch["Musixmatch (API key)"]
        NetEase["NetEase Cloud Music"]
        Megalobiz["Megalobiz LRC"]
        Genius["Genius (Plain text fallback)"]
        NewProviders["LRCmux · BetterLyrics · AMLL · Unison · QQ Music"]
    end

    Slint <--> PlayerLoop
    PlayerLoop <--> AudioEngine
    Slint <--> DB
    Slint <--> DownloadEngine
    Scanner --> DB
    ArtLoader --> Slint
    DownloadEngine --> LRCLib & Musixmatch & NetEase & Megalobiz & Genius & NewProviders
    DownloadEngine --> DB
    CLI["synced-lyrics-cli"] --> DB & DownloadEngine
```

### 1. Incremental Library Scanning
When scanning a music directory, Synced Lyrics GUI reads file modified timestamps (`mtime`) and compares them against its SQLite store. Unchanged audio files are skipped immediately without touching metadata tags or decoding audio headers, scanning thousands of songs in under a second.

### 2. Lyrics Synchronization & Matching
- Files are parsed for both embedded lyrics and adjacent `.lrc` files (`<song>.lrc`).
- Synced timestamps (`[mm:ss.xx]`) are parsed into centisecond integer offsets.
- During audio playback, the audio engine synchronizes with the active line using binary search interpolation, keeping the active lyric line centered in the drawer with smooth scrolling.

### 3. Provider Fallback & Batch Execution Pipeline
Batch runs execute with **4 concurrent track workers** that reuse shared HTTP client pools — one TLS stack per provider per batch, not per track.
When searching lyrics for a song:
1. **Fast synced-first short-circuit**: fast synced providers (`LRCLib`, `LRCmux`, `BetterLyrics`, `AMLL`, `Unison`, `QQ Music`, `NetEase`, `Musixmatch`) are checked first. As soon as one returns a high-confidence synced match, the slower/quota-limited fallbacks (`Megalobiz`, `Genius`) are skipped automatically for that track.
2. Synced lyrics always take priority over plain text, and every candidate is ranked by match score, timing agreement across providers, and LRC quality audit.
3. **Adaptive per-provider rate limiting & non-blocking `Retry-After` cooldowns**: when a provider answers `HTTP 429` with a long `Retry-After` (such as Megalobiz's daily limit), it enters cooldown and is skipped immediately while the remaining providers finish the batch. Live rate-limit status is shown in the batch UI, so a quota-exhausted provider never stalls the queue.
4. In `Upgrade Plain → Synced`, when no synced version exists the original plain lyrics stay intact on disk and the track is logged as `KEPT PLAIN`.

---

<a id="getting-started"></a>
## 🚀 Getting Started

> **New here?** Read the **[User Guide](docs/USER_GUIDE.md)** — adding folders, scanning behaviour, downloads, providers, the player, the CLI, backups/diagnostics, and troubleshooting, all in one place.

### Prerequisites

You will need the **Rust** toolchain (Cargo & rustc) installed on your system.

1. **Install Rust**:
   - **Windows**: Download and run [rustup-init.exe](https://rustup.rs/).
   - **macOS / Linux**:
     ```bash
     curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
     ```
   - Restart your terminal and verify:
     ```bash
     cargo --version
     rustc --version
     ```

2. **Install Platform Build Dependencies**:
   - **Windows**:
     - Visual Studio Build Tools with the **Desktop development with C++** workload.
   - **Ubuntu / Debian**:
     ```bash
     sudo apt update
     sudo apt install -y build-essential pkg-config libasound2-dev libfontconfig1-dev libxkbcommon-dev
     ```
   - **Fedora / RHEL**:
     ```bash
     sudo dnf install -y alsa-lib-devel fontconfig-devel libxkbcommon-devel
     ```
   - **Arch Linux**:
     ```bash
     sudo pacman -S --needed base-devel alsa-lib fontconfig libxkbcommon
     ```
   - **macOS**:
     ```bash
     xcode-select --install
     ```

---

### 📥 Cloning the Repository

Choose either HTTPS or SSH to clone the repository to your local machine:

#### Via HTTPS:
```bash
git clone https://github.com/Sandeep2062/Synced-Lyrics-GUI.git
cd Synced-Lyrics-GUI
```

#### Via SSH:
```bash
git clone git@github.com:Sandeep2062/Synced-Lyrics-GUI.git
cd Synced-Lyrics-GUI
```

Verify that the workspace compiles cleanly:
```bash
cargo check --workspace
```

---

### ▶️ Running the Application

#### 1. Run in Development Mode
To launch the desktop application directly with cargo:
```bash
cargo run -p lyrics-desktop
```

#### 2. Run with Debug Logging
To view detailed network requests, provider lookups, and audio engine traces in your terminal:
```bash
# On Linux/macOS
RUST_LOG=info cargo run -p lyrics-desktop

# On Windows (PowerShell)
$env:RUST_LOG="info"; cargo run -p lyrics-desktop
```

#### 3. Run with Software Renderer (Optional)
If your graphics driver has OpenGL or hardware composition issues:
```bash
# On Windows (PowerShell)
$env:SLINT_BACKEND="software"; cargo run -p lyrics-desktop

# On Linux/macOS
SLINT_BACKEND=software cargo run -p lyrics-desktop
```

---

### 🧪 Running Tests & UI Snapshot Audits

The project includes an extensive test suite covering unit tests, metadata parsing, LRC formatting, provider responses, and headless UI snapshot audits:

```bash
# Run all workspace unit tests (includes the headless UI + snapshot gate)
cargo test --workspace

# Show the per-screen log and the snapshot PNGs written to target/ui-snapshots/
cargo test -p lyrics-desktop test_all_headless_features -- --nocapture
```

The UI snapshot harness uses Slint's software renderer to capture pixel-perfect PNG snapshots into `target/ui-snapshots/` and verifies that no unthemed widgets or misaligned elements appear. It renders into an in-memory `MinimalSoftwareWindow`, so it needs neither a display server nor a GPU.

Slint allows only one platform per process, bound to the thread that created it, so every window-creating test lives in `test_all_headless_features`; a second `#[test]` cannot open its own window.

Live provider traffic is opt-in so CI stays deterministic and offline:

```bash
# Replay a real album folder end to end: scan -> Missing Only batch download
SLG_LIVE=1 SLG_ALBUM_DIR="/path/to/album" \
  cargo test -p lyrics-desktop test_real_album_scan_and_live_batch -- --ignored --nocapture
```

`test_real_album_scan_and_live_batch` and the `test_coldhart_live_batch` step inside the headless suite only run when `SLG_LIVE=1` is set; both query real providers and write `.lrc` files into the album folder you point them at.

---

### 📦 Building for Production / Release

To build an optimized, standalone release executable:

```bash
cargo build --release -p lyrics-desktop
```

The optimized binary will be created at:
- **Windows**: `target/release/lyrics-desktop.exe`
- **Linux**: `target/release/lyrics-desktop`
- **macOS**: `target/release/lyrics-desktop`

You can run this standalone executable directly or copy it anywhere on your system.

---

<a id="git-workflow"></a>
## 🤝 Git & Commit Workflow Guide

We welcome contributions! Whether fixing a bug, adding lyrics providers, or enhancing the Slint UI, follow this guide to keep git history clean and consistent.

### 1. Create a Topic Branch
Never work directly on `main`. Always create a descriptive branch:

```bash
# Ensure you are on latest main
git checkout main
git pull origin main

# Create and switch to your feature or fix branch
git checkout -b feat/add-new-provider
# or
git checkout -b fix/audio-seek-glitch
```

### 2. Make Your Code Changes
- Keep changes focused on a single topic.
- Preserve existing comments and docstrings.
- Ensure the code conforms to Rust standards.

### 3. Verify Code Quality & Tests Before Staging
Before committing, run all formatters, linters, and tests:

```bash
# Check code formatting
cargo fmt --check

# Run clippy for linting
cargo clippy --workspace --all-targets

# Run the test suite
cargo test --workspace
```

### 4. Stage and Review Your Changes
Check exactly what files you modified:

```bash
# Check status of changed files
git status

# Inspect the exact diff
git diff

# Stage specific files
git add crates/lyrics-core/src/providers/new_provider.rs
git add README.md
```

### 5. Writing a Great Commit Message (Conventional Commits)

We follow the [Conventional Commits](https://www.conventionalcommits.org/) specification. Each commit should follow the format:

```
<type>(<scope>): <short summary>

[optional longer body explaining why the change was made]
```

#### Commit Types:
| Type | Description | Example |
| :--- | :--- | :--- |
| `feat` | A new user-facing feature | `feat(player): add repeat track toggle` |
| `fix` | A bug fix | `fix(lrc): correct timestamp parsing for 3-digit centiseconds` |
| `docs` | Documentation changes | `docs(readme): add detailed guide for clone and commit` |
| `style` | Code style changes (whitespace, formatting) | `style: run cargo fmt on lyrics-desktop` |
| `refactor` | Code refactoring without changing behavior | `refactor(db): streamline batch upsert transaction` |
| `perf` | Performance improvement | `perf(art): cache downsampled 192px covers to disk` |
| `test` | Adding or updating tests | `test(scanner): add test for corrupted ID3 tags` |
| `ci` | CI/CD workflow changes | `ci: add libfontconfig dependency to Linux workflow` |
| `chore` | Maintenance tasks, dependency updates | `chore(deps): update slint to 1.9` |

#### Example Commit Command:
```bash
git commit -m "feat(ui): add keyboard shortcut to toggle lyrics drawer"
```

### 6. Push Your Branch & Open a Pull Request
Push your branch to your GitHub fork or repository:

```bash
git push -u origin feat/add-new-provider
```

Then navigate to [GitHub Pull Requests](https://github.com/Sandeep2062/Synced-Lyrics-GUI/pulls) and click **New Pull Request**. Include:
- A clear description of the problem solved.
- Screenshots or recordings if UI changes were made.
- Confirmation that `cargo test --workspace` passes.

---

<a id="releases"></a>
## 🏷️ Installers & Pre-Built Binaries

Pushing a version tag (`git tag v1.8.1 && git push origin v1.8.1`) triggers automated multi-platform GitHub Actions workflows that publish release assets for Windows, macOS, and Linux. Every package also includes the `synced-lyrics-cli` headless binary, and each platform set ships a `SHA256SUMS` file (the in-app updater verifies the GitHub asset digest before installing):

| Platform | Installer | Portable Package | Description |
| :--- | :--- | :--- | :--- |
| **Windows** | `Synced-Lyrics-windows-x86_64-setup.exe` | `Synced-Lyrics-windows-x86_64-portable.zip` | Inno Setup modern dark wizard, desktop shortcut, console suppressed. |
| **macOS** | `Synced-Lyrics-macos.dmg` | `Synced-Lyrics-macos-portable.tar.gz` | Drag-and-drop DMG installer with high-DPI icon bundle. |
| **Linux** | `Synced-Lyrics-linux-amd64.deb` & `Synced-Lyrics-linux-x86_64.rpm` & `Synced-Lyrics-linux-x86_64.AppImage` | `Synced-Lyrics-linux-x86_64-portable.tar.gz` | Debian package, Fedora/RHEL RPM, universal AppImage, and standalone tarball. |

### 🔒 User Data Retention & Portable Mode
- **Automatic Upgrade Retention**: Upgrading via installer or replacing binaries retains all settings, music directory paths, credentials, and SQLite track indices.
- **Legacy Python Migration**: Upgrading from older Python builds (`SyncedLyricsGUI`) automatically imports your configured music directories, settings, and library database on first launch.
- **Portable Mode**: In portable builds, creating a `data/` folder (or keeping `portable.dat`) directs the app to store all settings and the database locally next to the executable, ideal for USB drives.

---

<a id="supported-formats"></a>
## 🎵 Supported Audio Formats

Synced Lyrics GUI supports reading metadata and embedded lyrics from all common audio formats via [Lofty](https://github.com/Serial-ATA/lofty-rs) and native playback via [Rodio](https://github.com/RustAudio/rodio) / [Symphonia](https://github.com/pdeljanov/Symphonia):

| Format | Extensions | Embedded Tags | Audio Playback |
| :--- | :--- | :---: | :---: |
| **MP3** | `.mp3` | ID3v1, ID3v2.3, ID3v2.4 | ✅ |
| **FLAC** | `.flac` | Vorbis Comments | ✅ |
| **M4A / AAC** | `.m4a`, `.aac`, `.mp4` | MP4 iTunes tags | ✅ |
| **OGG Vorbis** | `.ogg`, `.oga` | Vorbis Comments | ✅ |
| **Opus** | `.opus` | Vorbis Comments | ✅ |
| **WAV** | `.wav` | RIFF INFO / ID3 | ✅ |
| **ALAC** | `.m4a` | Apple Lossless | ✅ |

> [!TIP]
> For optimal lyrics matching accuracy, make sure your audio files have accurate **Title** and **Artist** tags. If tags are missing, Synced Lyrics GUI intelligently falls back to clean filename heuristics (e.g. `Artist - Title.mp3`).

---

## 📄 License

Licensed under the [Creative Commons Attribution-NonCommercial 4.0 International License (CC BY-NC 4.0)](LICENSE).

- **No commercial use** — you may not use this project, or any fork or derivative of it, for commercial purposes.
- **Credit required** — if you fork, reuse, or redistribute it (or any part of it), you must credit **Sandeep Khadka** ([@Sandeep2062](https://github.com/Sandeep2062)) and link back to this repository.
- **Indicate changes** — note if you modified the original.

See [LICENSE](LICENSE) for the full text.

---

<div align="center">
  <b>Built with ❤️ using <a href="https://www.rust-lang.org/">Rust</a> and <a href="https://slint.dev/">Slint</a></b>
</div>
