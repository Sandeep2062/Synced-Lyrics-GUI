# Health, Lyrics and Waveform Implementation Plan

> Execute inline using executing-plans, task by task with remote verification checkpoints.

**Goal:** Deliver the approved dashboard, lyric motion and waveform improvements and install the Windows build.

**Architecture:** Keep core repair categorization unchanged. Use a complete display selector in health_wiring.rs and a shared Slint waveform component; extraction stays background-threaded and cache-versioned.

**Tech Stack:** Rust, Slint 1.18, rodio, existing file decoder and cache.

## Global Constraints
- Preserve existing uncommitted user work; no unrelated rewrites or commits.
- Build and test only through SSH on pixvault-vm, never rustdesk.
- Keep synced tracks out of automatic repair targets.
- Keep offset controls in Now Playing only.

### Task 1: Correct Health selection
Files: crates/lyrics-desktop/src/health_wiring.rs, crates/lyrics-desktop/src/headless_tests.rs.
- [ ] Add shared `filtered_health_tracks(tracks: &[Track], filter: i32, search: &str) -> Vec<HealthIssue>` preserving issue types; synced display uses Other, is_safe=false.
- [ ] Map 0=All, 1=Missing, 2=WrongSong, 3=Offset, 4=Length, 5=Synced, 6=Plain, 7=Suspicious.
- [ ] Use the selector for list and single preview; synced preview shows existing text and disables apply.
- [ ] Test each filter's status/category exclusivity and combined case-insensitive search; remotely run `~/.cargo/bin/cargo test -p lyrics-desktop health_wiring`.

### Task 2: Health dashboard
File: crates/lyrics-desktop/ui/health_view.slint.
- [ ] Replace repeated metric-card markup with focused local HealthMetric component; header, subtitle and actions above cards.
- [ ] Connect every card and return to songs tab; keep secondary category chips distinct.
- [ ] Theme-aware song rows, detail columns that shrink at narrow widths, contextual empty states and repair history.
- [ ] Preserve callbacks/modal/backups. Run remote cargo check and Health snapshots.

### Task 3: Lyrics motion and sidebar
Files: crates/lyrics-desktop/ui/side_lyrics_panel.slint, crates/lyrics-desktop/ui/now_playing_view.slint.
- [ ] Remove sidebar toolbar block and lower Jump to current button into reclaimed space.
- [ ] Put repeated lines inside one translated container and animate its y; manual scrolling has zero duration.
- [ ] Use stable type weight, smaller font-size difference and smooth emphasis; preserve fixed row metrics and word coloring.
- [ ] Verify lyric auto-scroll snapshot and Now Playing offset retention remotely.

### Task 4: Real waveform detail
Files: crates/lyrics-desktop/src/audio_source.rs, crates/lyrics-desktop/src/playback.rs, crates/lyrics-desktop/src/waveform_cache.rs, crates/lyrics-desktop/ui/waveform_seek.slint, player_bar.slint, now_playing_view.slint.
- [ ] Add dynamic/stereo/end-of-track tests with generated WAV fixtures on the remote machine.
- [ ] Combine bucket RMS and peak; bounded-memory whole-file extraction even without duration; version cache.
- [ ] Increase display to 144 bars and replace max-only reduction with balanced aggregation. Keep subtle local live response and fixed in-place model.
- [ ] Share bar layout/playhead/seek coordinate mapping including inner padding; use theme tokens.
- [ ] Run audio_source and playback tests remotely.

### Task 5: Verify and deliver
- [ ] Sync only changed files and compare hashes; run cargo check and desktop/core tests on pixvault-vm.
- [ ] Capture Health, player and lyric snapshots, inspect images and resolve regressions.
- [ ] Build `~/.cargo/bin/cargo build --release --target x86_64-pc-windows-gnu` on VM with exit status preserved.
- [ ] Fetch target/x86_64-pc-windows-gnu/release/lyrics-desktop.exe, verify hash, replace Desktop exe and launch.
- [ ] Log results and mark task_plan.md complete; do not shut down the VM.
