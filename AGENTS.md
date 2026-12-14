# Build & test policy

**This PC is an editor only. Never compile, build, link, test, lint, or run
`cargo` here.** That includes `cargo build`, `cargo check`, `cargo test`,
`cargo clippy`, `cargo fmt`, and `rustc`. Do not create or keep a local
`target/` directory. If build output appears here, delete it.

All compilation and verification runs remotely. The old `pixvault-vm` host is
retired (2026-12-13); the on-demand Linode box below replaces it as the
canonical Linux gate:

1. **Linode builder** (`linode-builder cargo <repo> -- <cargo args>`) —
   Linux, canonical gate. Syncs this repo to `/mnt/pixvault/work/Synced-Lyrics-GUI`
   on the box (keeping the remote `target/` for incremental builds), runs the
   cargo command there, and pulls build artifacts back into `dist/`.
2. **`ssh old-pc`** — Windows fallback (`old-pc@100.72.67.94`).
3. **`ssh anuj`** — Windows fallback (`gclc@100.66.160.112`, Mutagen-synced).

If a host is offline, move to the next one. Do not fall back to this PC.

**Linode busy? Overflow, don't stack.** Check `linode-builder ps` first; if
the box is building, don't start a second cargo run on it — use an idle
alternative that can build the target: `ssh anuj` / `ssh old-pc` for Windows
check/clippy/fmt (cargo test/build on anuj currently fails at link — MSVC
linker missing), or the GitHub Actions runner via
`.github/workflows/rust.yml` and its existing triggers (tag push = release
build, pull request). That workflow has no `workflow_dispatch` by design —
never push a tag merely to borrow a runner. This repo has no Azure DevOps
pipeline. Linux release binaries come only from Linode or GitHub's Linux
runners, never from anuj.

## Linode builder (Linux)

Run from this repo's directory on this PC (the helper rsyncs the source;
never run cargo locally):

```sh
cd /mnt/data/Github/Synced-Lyrics-GUI
linode-builder cargo . -- fmt --all -- --check
linode-builder cargo . -- clippy -p lyrics-desktop --all-targets -- -D warnings
linode-builder cargo . -- test -p lyrics-desktop
linode-builder cargo . -- build -p lyrics-desktop --release
```

Each `cargo` call starts the box if none is running and **leaves it up**
(billed hourly, ~$0.14/h — batch work into one box-up period). Build calls
pull the produced executables into `dist/`. The Windows executable is built
by cross-compiling on the box:
`linode-builder cargo . -- build -p lyrics-desktop --release --target x86_64-pc-windows-gnu`
and lands in `dist/` like the Linux binaries; copy it to the local Desktop
only after a successful build, then launch it.

**Never queue these Linode cargo calls behind the local heavy queue.** The
OpenChamber heavy gate checks *this PC's* RAM/swap and applies only to work
executing on this PC; `linode-builder cargo` runs on the Linode box, so do
not `heavy wait/run/claim` for it and never wait for local memory to ease.
Serialize per box instead: `linode-builder ps` before starting, one build at
a time on the box. (2026-12-13: remote jobs sat waiting for ~3 h behind local
swap pressure because they were queued locally.)

Closing the box (global rules, also in `~/.config/opencode/AGENTS.md`):

- **Check before closing, every time:** `linode-builder ps`. If anything is
  building — yours or another session's — do not stop yet: wait for it to
  finish, then prune, then stop. Never `--force` past a running build.
- **Prune caches before stopping:** report sizes, delete the work dir's
  `target/debug` (keep `target/release` for incremental rebuilds) and
  registry cache files unused for 30+ days. The cache volume is 30 GB;
  clean before building if it is over 25 GB used.
- **Delete, never power off:** `linode-builder stop` is the off switch.

## old-pc / anuj (Windows)

```powershell
cd <repo>
cargo build -p lyrics-desktop --release
```

Use the host that has the repository and a Rust toolchain. Sync source changes
first (git or Mutagen); never build here.

## Rule of thumb

- Edit files locally.
- Verify remotely (Linode first).
- Copy only finished binaries back to this PC.
