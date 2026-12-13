# Build & test policy

**This PC is an editor only. Never compile, build, link, test, lint, or run
`cargo` here.** That includes `cargo build`, `cargo check`, `cargo test`,
`cargo clippy`, `cargo fmt`, and `rustc`. Do not create or keep a local
`target/` directory. If build output appears here, delete it.

All compilation and verification runs on the remote hosts, over SSH:

1. **`ssh pixvault-vm`** — Linux, canonical gate. The repository is synced
   two-way with this PC by Mutagen (`github-pixvault`), and `**/target` is
   ignored by the sync. Use this first.
2. **`ssh old-pc`** — Windows fallback (`old-pc@100.72.67.94`).
3. **`ssh anuj`** — Windows fallback (`gclc@100.66.160.112`).

If a host is offline, move to the next one. Do not fall back to this PC.

## pixvault-vm (Linux)

```sh
cd ~/Github/Synced-Lyrics-GUI
~/.cargo/bin/cargo fmt --all -- --check
~/.cargo/bin/cargo clippy -p lyrics-desktop --all-targets -- -D warnings
~/.cargo/bin/cargo test -p lyrics-desktop
~/.cargo/bin/cargo build -p lyrics-desktop --release --target x86_64-pc-windows-gnu
```

The Windows executable is written to
`target/x86_64-pc-windows-gnu/release/lyrics-desktop.exe`; copy it to the local
Desktop only after a successful remote build, then launch it.

## old-pc / anuj (Windows)

```powershell
cd <repo>
cargo build -p lyrics-desktop --release
```

Use the host that has the repository and a Rust toolchain. Sync source changes
first (git or Mutagen); never build here.

## Rule of thumb

- Edit files locally.
- Verify remotely.
- Copy only the finished `.exe` back to this PC.
