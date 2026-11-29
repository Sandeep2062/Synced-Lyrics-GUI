# Player Interaction Reliability Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make Fetch, Replace, Identify, provider comparison, and Health repair actions reliably reach visible terminal states while preserving stable lyric geometry and adding restrained interaction polish.

**Architecture:** Keep provider/download semantics in `lyrics-core`, translate them into explicit UI outcomes in the desktop wiring, and keep the chooser’s target track in a Rust-owned session rather than resolving mutable library selection at write time. Extend the existing Slint components and root state directly—no new dependency, animation framework, or parallel state store.

**Tech Stack:** Rust 2021, Slint 1.9, SQLite via rusqlite, existing headless Slint software-renderer tests, SSH build/test host `pixvault-vm`.

## Global Constraints

- Preserve all existing uncommitted Health, lyrics, and waveform refresh work; use surgical edits and do not revert or rewrite unrelated files.
- Keep synced tracks out of automatic Health repair targets.
- Keep offset controls in Now Playing only.
- Every user action must terminate as saved/success, empty/not found, skipped/cancelled, or error; no silent return may leave a busy flag set.
- All synchronized lyric sizes and weights remain fixed: sidebar `17px`/`600`, Now Playing `22px`/`600`; animate only color, opacity, marker emphasis, and the existing list translation.
- Use approximately `250ms` ease-out for lyric color/opacity transitions.
- Add concise hover and keyboard-focus explanations to unfamiliar icon-only controls through the existing `IconButton`; add no dependency.
- Run compilation, tests, snapshots, and release builds only on `pixvault-vm` through SSH, never through RustDesk and never locally.
- Do not commit the mixed working tree unless the user explicitly asks.

---

### Task 1: Emit Complete Provider Search Progress

**Files:**
- Modify: `crates/lyrics-core/src/download.rs:188-261`
- Test: `crates/lyrics-core/src/download.rs` test module

**Interfaces:**
- Consumes: existing `DownloadEvent`, `LyricsProvider`, `search_provider_with_retry_and_limiter`, and `evaluate_and_rank_candidates`.
- Produces: `pub fn collect_all_candidates_with_events(track: &Track, providers: &[Box<dyn LyricsProvider>], cancelled: &AtomicBool, emit: impl FnMut(DownloadEvent)) -> Vec<ScoredCandidate>`.
- Preserves: `collect_all_candidates(...) -> Vec<ScoredCandidate>` as a compatibility wrapper.

- [x] **Step 1: Add a failing core test for provider event completion**

Use the existing mock provider test helpers to query one provider that returns lyrics, one that returns `NotFound`, and one that returns an error. Assert each provider receives `Searching` followed by exactly one of `ProviderFound`, `ProviderNotFound`, or `ProviderFailed`, and that retry events remain observable.

```rust
let mut events = Vec::new();
let rows = collect_all_candidates_with_events(&track, &providers, &cancelled, |event| {
    events.push(event);
});
assert!(!rows.is_empty());
assert!(events.iter().any(|event| matches!(event,
    DownloadEvent::Searching { provider: ProviderName::Lrclib })));
assert!(events.iter().any(|event| matches!(event,
    DownloadEvent::ProviderFound { provider: ProviderName::Lrclib, .. })));
assert!(events.iter().any(|event| matches!(event,
    DownloadEvent::ProviderNotFound { provider: ProviderName::Netease })));
assert!(events.iter().any(|event| matches!(event,
    DownloadEvent::ProviderFailed { provider: ProviderName::Genius, .. })));
```

- [x] **Step 2: Run the focused test remotely and confirm it fails**

Run through the repository’s existing sync path, then:

```bash
ssh pixvault-vm 'cd <synced-repository-path> && cargo test -p lyrics-core collect_all_candidates_emits_provider_progress -- --nocapture'
```

Expected: compile failure because `collect_all_candidates_with_events` does not exist.

- [x] **Step 3: Implement the event-emitting collector**

Move the current collection body into the new function. Emit `Searching` before each provider call, forward retry events from the channel, and emit one provider terminal event from the returned `Result`. Preserve cancellation and candidate ranking behavior.

```rust
pub fn collect_all_candidates(
    track: &Track,
    providers: &[Box<dyn LyricsProvider>],
    cancelled: &AtomicBool,
) -> Vec<ScoredCandidate> {
    collect_all_candidates_with_events(track, providers, cancelled, |_| {})
}

pub fn collect_all_candidates_with_events(
    track: &Track,
    providers: &[Box<dyn LyricsProvider>],
    cancelled: &AtomicBool,
    mut emit: impl FnMut(DownloadEvent),
) -> Vec<ScoredCandidate> {
    // Existing bounded pool and ranking logic; send Searching and terminal
    // provider events around search_provider_with_retry_and_limiter.
}
```

- [x] **Step 4: Run the focused core tests remotely**

```bash
ssh pixvault-vm 'cd <synced-repository-path> && cargo test -p lyrics-core collect_all_candidates -- --nocapture'
```

Expected: all collector tests pass and the compatibility wrapper retains its result ordering.

### Task 2: Pin Chooser Identity and Render Provider States

**Files:**
- Modify: `crates/lyrics-desktop/src/lyrics_chooser.rs`
- Modify: `crates/lyrics-desktop/ui/lyrics_provider_chooser.slint`
- Modify: `crates/lyrics-desktop/ui/app.slint`
- Test: `crates/lyrics-desktop/src/lyrics_chooser.rs` test module
- Test: `crates/lyrics-desktop/src/headless_tests.rs`

**Interfaces:**
- Consumes: `collect_all_candidates_with_events` from Task 1 and existing `DownloadEvent` variants.
- Produces: exported Slint struct `ProviderSearchState { provider: string, state: string, detail: string }` where state is `queued`, `searching`, `retrying`, `found`, `empty`, or `error`.
- Produces: `chooser-provider-states: [ProviderSearchState]`, `chooser-is-applying: bool`, and `chooser-identify-track()` on `MainWindow`.
- Produces: Rust-owned `ChooserSession { target: Option<Track> }` shared by open, re-search, and apply callbacks.

- [x] **Step 1: Add chooser tests for stable target identity and event mapping**

Extract pure helpers that map a provider event into one `ProviderSearchState` update and resolve the chooser target once. Assert a later `current_filtered_row` change does not change `ChooserSession.target.audio_path`.

```rust
#[derive(Default)]
struct ChooserSession {
    target: Option<Track>,
}

assert_eq!(session.target.as_ref().unwrap().audio_path, original.audio_path);
assert_ne!(session.target.as_ref().unwrap().audio_path, newly_selected.audio_path);
```

- [x] **Step 2: Add provider-state and Identify plumbing to Slint**

Export `ProviderSearchState`, add the model and applying flag to `LyricsProviderChooser`, re-export it from `app.slint`, and forward a new Identify callback. The empty state must include a real `Identify Track` button instead of only mentioning it in tip text.

```slint
export struct ProviderSearchState {
    provider: string,
    state: string,
    detail: string,
}

in-out property <[ProviderSearchState]> provider-states: [];
in-out property <bool> is-applying: false;
callback identify-track();
```

- [x] **Step 3: Replace the chooser’s static search bar with provider rows**

Render one compact row per enabled provider. Use restrained labels: `Waiting`, `Searching`, `Retrying in Ns`, `Synced found`/`Plain found`, `No match`, and a bounded error message. Keep completed rows visible in empty and result states so the user can see why the search ended.

- [x] **Step 4: Keep the target track in the Rust chooser session**

On open, resolve the playing/selected track exactly once and store its clone in `ChooserSession`. Search Again must clone that stored target. Apply must write only to that target’s `lrc_path`/`audio_path`; it must never read `current_filtered_row`.

```rust
let chooser_session = Arc::new(Mutex::new(ChooserSession::default()));
// open: session.target = Some(track.clone())
// re-search/apply: clone session.target; do not inspect AppState selection
```

- [x] **Step 5: Stream provider events to the UI and guarantee search completion**

Initialize queued states from the enabled provider list, invoke the collector with an event callback, update the matching provider row on the Slint event loop, and always set `chooser-is-searching` false with either candidates, a precise empty message, or a setup error.

- [x] **Step 6: Make Apply visibly terminal**

Set `chooser-is-applying` before spawning. On success, reload lyrics/library and close. On database/settings/track/write failure, keep the chooser open, clear the busy flag, and set `chooser-search-status` to `Could not save lyrics: …`.

- [x] **Step 7: Run chooser and headless callback tests remotely**

```bash
ssh pixvault-vm 'cd <synced-repository-path> && cargo test -p lyrics-desktop lyrics_chooser -- --nocapture'
ssh pixvault-vm 'cd <synced-repository-path> && cargo test -p lyrics-desktop test_all_headless_features -- --nocapture'
```

Expected: stable-target tests pass, provider states finish, and the chooser Identify callback is wired.

### Task 3: Surface Fetch, Replace, and Identify Outcomes

**Files:**
- Modify: `crates/lyrics-desktop/src/downloads.rs:160-187,919-1162`
- Modify: `crates/lyrics-desktop/ui/app.slint`
- Modify: `crates/lyrics-desktop/ui/side_lyrics_panel.slint`
- Modify: `crates/lyrics-desktop/ui/now_playing_view.slint`
- Test: `crates/lyrics-desktop/src/headless_tests.rs`

**Interfaces:**
- Produces: `enum SingleTrackLyricsOutcome { Saved(LyricsStatus), NotFound, Skipped, Cancelled }`.
- Produces: `download_and_save_track_lyrics(track: &Track, mode: DownloadMode, allow_cache: bool) -> Result<SingleTrackLyricsOutcome, String>`.
- Produces: root properties `lyrics-action-status: string`, `lyrics-action-is-error: bool`, and `lyrics-action-is-busy: bool`.

- [x] **Step 1: Add failing outcome mapping tests**

Test the pure mapping from `DownloadOutcome` to `SingleTrackLyricsOutcome`, covering downloaded, not found, skipped, cancelled, and rejecting `DryRun` for a write action.

```rust
assert_eq!(map_single_track_outcome(DownloadOutcome::NotFound)?,
    SingleTrackLyricsOutcome::NotFound);
assert_eq!(map_single_track_outcome(DownloadOutcome::Skipped)?,
    SingleTrackLyricsOutcome::Skipped);
assert_eq!(map_single_track_outcome(DownloadOutcome::Cancelled)?,
    SingleTrackLyricsOutcome::Cancelled);
```

- [x] **Step 2: Replace `Result<Option<LyricsStatus>, String>` with explicit outcomes**

Use `allow_cache = true` for ordinary Fetch and `false` for Replace. Only update the database on `Saved`; return all other outcomes unchanged.

- [x] **Step 3: Add one root action-status surface**

Forward the three status properties to the side panel and Now Playing empty state, and add a small root-level status toast so row Identify/Fetch feedback remains visible even when the lyrics panel is closed. Use violet/green for working/success and red for errors; do not add modal dialogs.

- [x] **Step 4: Make Fetch and Replace report every terminal outcome**

Before spawning, set busy plus `Fetching lyrics…` or `Replacing lyrics…`. In one event-loop completion closure, clear busy and map outcomes to `Lyrics saved.`, `No matching lyrics found.`, `Existing lyrics kept.`, `Cancelled.`, or `Could not save lyrics: …`. Reload the library/lyrics only after `Saved`.

- [x] **Step 5: Make both Identify entry points terminal**

Set `Identifying track…` before work. If a suggestion exists, populate it and report `Track match found.`. If `identify_track` returns `None`, report `No better track match found.`. If settings cannot load, report an error instead of using defaults silently. Clear `lyrics-is-identifying` and the shared busy flag on every path.

- [x] **Step 6: Wire chooser Identify to the same current-track action**

The chooser empty-state callback closes the chooser, opens/keeps the lyric panel available, and invokes `identify-current-track`; it must not duplicate identification logic.

- [x] **Step 7: Extend the headless action test and run it remotely**

Assert an Identify attempt eventually clears `lyrics-is-identifying`, and invoke the chooser Identify callback. Assert no action remains busy after the event queue drains.

```bash
ssh pixvault-vm 'cd <synced-repository-path> && cargo test -p lyrics-desktop test_all_headless_features -- --nocapture'
```

### Task 4: Guarantee Health Batch Terminal States

**Files:**
- Modify: `crates/lyrics-desktop/src/health_wiring.rs:532-869,925-1053`
- Test: `crates/lyrics-desktop/src/headless_tests.rs`

**Interfaces:**
- Produces: a small UI completion helper that accepts `completed`, `failed`, `was_cancelled`, and an optional setup error.
- Preserves: `compute_health_summary` and the existing exclusion of Synced tracks from repair previews/actions.

- [x] **Step 1: Add a pure final-message test**

```rust
assert_eq!(health_completion_text(7, 2, false),
    "Batch fix finished: 7 completed, 2 failed.");
assert_eq!(health_completion_text(3, 0, true),
    "Batch fix cancelled: 3 completed, 0 failed.");
```

- [x] **Step 2: Count item successes and failures in new and resumed workers**

Increment `completed` only after a successful write/database status update and `failed` for provider setup, no-match, write, and update failures. Final text and progress text must include both counts; do not call a partially failed job simply `completed!`.

- [x] **Step 3: Route worker setup failures through one terminal UI helper**

Replace early `return` paths after the UI enters running state. Database/settings failures must clear `health-is-running`, clear pause, preserve a meaningful progress value, and set `health-current-track-text` to `Batch fix failed: …`.

- [x] **Step 4: Make apply/resume setup failures visible before spawning**

For database open, resumable-job query, pending-item query, and job creation errors, set a terminal Health message instead of silently returning. Empty preview remains an intentional no-op before running starts.

- [x] **Step 5: Run Health headless coverage remotely**

```bash
ssh pixvault-vm 'cd <synced-repository-path> && cargo test -p lyrics-desktop health -- --nocapture'
```

Expected: no setup or worker path can leave `health-is-running` true, and completion copy reports completed/failed counts.

### Task 5: Stabilize Lyrics and Add Focusable Explanations

**Files:**
- Modify: `crates/lyrics-desktop/ui/components.slint:13-73`
- Modify: `crates/lyrics-desktop/ui/side_lyrics_panel.slint`
- Modify: `crates/lyrics-desktop/ui/now_playing_view.slint`
- Modify: `crates/lyrics-desktop/ui/app.slint:423-683`
- Modify: `crates/lyrics-desktop/ui/health_view.slint`
- Modify: `crates/lyrics-desktop/ui/queue_drawer.slint` only if a missing close/clear explanation is found

**Interfaces:**
- Produces: `IconButton.tooltip: string` and keyboard activation through an internal `FocusScope`.
- Preserves: existing `IconButton` sizing/colors/callback API and drawer offset animations.

- [ ] **Step 1: Make synchronized lyric typography geometrically fixed**

In sidebar, set standard and word text to `17px`/`600`. In Now Playing, set both to `22px`/`600`. Remove every conditional synchronized-line font size and remove `font-size` from animations.

```slint
font-size: 17px; // sidebar standard and word rows
font-weight: 600;
animate color, opacity { duration: 250ms; easing: ease-out; }
```

```slint
font-size: 22px; // Now Playing standard and word rows
font-weight: 600;
animate color, opacity { duration: 250ms; easing: ease-out; }
```

- [ ] **Step 2: Keep emphasis to color, opacity, and marker only**

Use full opacity for the active line/current word and reduced opacity for inactive/unsung content. Keep marker opacity at `250ms`; retain the existing translated lyric-group `y` animation as the only positional lyric animation. Manual scrolling remains `0ms`.

- [ ] **Step 3: Extend `IconButton` with hover/focus tooltip and keyboard activation**

Add `tooltip: string`, an internal `FocusScope` with `focus-on-tab-navigation: root.enabled`, Enter/Space activation, and the same hand-drawn tooltip used by `ToolbarButton`. Show it when `ta.has-hover || key_focus.has-focus`.

```slint
in property <string> tooltip: "";
key_focus := FocusScope {
    focus-on-tab-navigation: root.enabled;
    key-pressed(event) => {
        if event.text == Key.Enter || event.text == " " {
            root.clicked();
            return accept;
        }
        reject
    }
}
```

- [ ] **Step 4: Add concise labels to unfamiliar icon-only controls**

At minimum label sidebar `Identify track`, `Copy lyrics`, `Close lyrics`; chooser close; queue close/clear; Now Playing `Close Now Playing`, `Open queue`, previous/next, ±10 seconds; mini-player transport/restore. Avoid redundant labels on controls that already include visible text.

- [ ] **Step 5: Add lightweight tab-content entrance motion**

Keep the existing 260 ms header indicator and drawer offset motion. On a main tab change, set the content wrapper to approximately `opacity: 0.92` and `x: 6px`, then use a one-shot `Timer` to animate to `opacity: 1` and `x: 0px` over `180ms` ease-out. Do not keep two tab views alive or reset their models.

- [ ] **Step 6: Polish Health alignment without changing behavior**

Vertically center controls in metric, resumable, running-progress, action-toolbar, and row-action groups; give text-bearing regions `min-width: 0px` plus elision/wrapping where needed; keep status filters and shared row identity untouched.

### Task 6: Add Source and Snapshot Regression Gates

**Files:**
- Modify: `crates/lyrics-desktop/src/ui_snapshot.rs`
- Modify: `crates/lyrics-desktop/src/headless_tests.rs`

**Interfaces:**
- Produces: `assert_stable_lyric_typography()` called by the single window-owning headless suite before/with the visual gate.
- Extends: representative chooser searching/empty/error and action-status snapshots.

- [ ] **Step 1: Add source-level lyric geometry assertions**

Read both Slint files with `include_str!` and assert fixed sizes/weights are present while conditional font-size expressions and `animate color, font-size` are absent.

```rust
pub(crate) fn assert_stable_lyric_typography() {
    let side = include_str!("../ui/side_lyrics_panel.slint");
    let now = include_str!("../ui/now_playing_view.slint");
    assert!(!side.contains("font-size: idx == root.active-line-index"));
    assert!(!now.contains("font-size: idx == root.active-line-index"));
    assert!(!side.contains("animate color, font-size"));
    assert!(!now.contains("animate color, font-size"));
}
```

- [ ] **Step 2: Seed provider-state and action-status snapshot states**

Render queued/searching/retrying/found/empty/error provider rows, chooser empty Identify action, a visible action error, and Health completion copy with failures. Reuse the existing 960/1280/1920 width gate and unthemed-block audit.

- [ ] **Step 3: Run formatting checks without compiling locally**

Run only lightweight formatting locally if needed; otherwise use remote:

```bash
ssh pixvault-vm 'cd <synced-repository-path> && cargo fmt --all -- --check'
```

- [ ] **Step 4: Run all Rust and visual tests remotely**

```bash
ssh pixvault-vm 'cd <synced-repository-path> && cargo test --workspace -- --nocapture'
ssh pixvault-vm 'cd <synced-repository-path> && cargo test -p lyrics-desktop test_all_headless_features -- --nocapture'
```

Expected: Rust tests pass, the existing ignored count remains intentional, and the headless report has zero failed checks at all three widths.

- [ ] **Step 5: Inspect key generated renders**

Retrieve and inspect sidebar synchronized lyrics, Now Playing synchronized lyrics, chooser searching/empty/results, Health completion, and tab/drawer states. Confirm no text reflow, clipped provider rows, tooltip overlap, Health misalignment, or offset controls outside Now Playing.

### Task 7: Cross-Build, Install, and Relaunch Windows Executable

**Files:**
- Build artifact only: remote `target/x86_64-pc-windows-gnu/release/lyrics-desktop.exe`
- Install target: `C:\Users\Sandeep Khadka\OneDrive\Desktop\lyrics-desktop.exe`

**Interfaces:**
- Consumes: verified source and remote test results from Task 6.
- Produces: hash-verified optimized Windows executable installed and running from the Desktop.

- [ ] **Step 1: Cross-build the optimized Windows binary remotely**

```bash
ssh pixvault-vm 'cd <synced-repository-path> && cargo build --release --target x86_64-pc-windows-gnu -p lyrics-desktop'
```

- [ ] **Step 2: Hash the remote artifact and transfer it to an approved temporary path**

Use SHA-256 remotely, copy with `scp` to `C:\Users\Sandeep Khadka\AppData\Local\Temp\opencode`, and hash the transferred file locally. The hashes must match before installation.

- [ ] **Step 3: Stop only the currently installed app process and replace the executable**

Identify the running process by exact executable path/name, stop it gracefully, copy the verified binary over the Desktop target, and compute the installed SHA-256. Do not terminate unrelated processes.

- [ ] **Step 4: Relaunch and verify the installed process**

Start the Desktop executable, verify the process remains alive, and record PID plus final SHA-256 in `progress.md`.

- [ ] **Step 5: Update persistent planning files**

Mark phases 7–10 complete in `task_plan.md`, record test/snapshot/build/install evidence in `progress.md`, and record any final implementation discoveries in `findings.md`.
