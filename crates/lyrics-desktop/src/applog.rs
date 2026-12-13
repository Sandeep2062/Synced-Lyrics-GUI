//! Minimal persistent file logging.
//!
//! The GUI is usually launched from the desktop menu, where stderr goes
//! nowhere — so `eprintln!` diagnostics (scan failures, playback errors,
//! watcher problems) vanished. This module appends timestamped lines to
//! `app.log` in the app data directory, rotated once at startup when it
//! grows past 10 MB (previous file kept as `app.log.bak`).
//!
//! Level control: `RUST_LOG` env var, understood forms are the simple
//! level words (`error`/`warn`/`info`/`debug`/`trace`/`off`), optionally
//! the last `module=level` segment of a comma list. Default is `info`.
//! Panic reports keep their own files via the core panic hook.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) const ERROR: u8 = 1;
pub(crate) const WARN: u8 = 2;
pub(crate) const INFO: u8 = 3;
pub(crate) const DEBUG: u8 = 4;

const MAX_BYTES: u64 = 10 * 1024 * 1024;

static LOG_FILE: OnceLock<Mutex<File>> = OnceLock::new();
static MAX_LEVEL: OnceLock<u8> = OnceLock::new();

fn level_name(level: u8) -> &'static str {
    match level {
        ERROR => "ERROR",
        WARN => "WARN",
        INFO => "INFO",
        _ => "DEBUG",
    }
}

fn parse_level() -> u8 {
    let Ok(value) = std::env::var("RUST_LOG") else {
        return INFO;
    };
    let last = value.rsplit(',').next().unwrap_or("");
    let word = last
        .rsplit('=')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match word.as_str() {
        "trace" | "debug" => DEBUG,
        "warn" | "warning" => WARN,
        "error" => ERROR,
        "off" => 0,
        _ => INFO,
    }
}

/// Open (and if needed rotate) the log file. Calling twice is a no-op.
/// Failure to open is silent: logging must never crash the app.
pub(crate) fn init() {
    if MAX_LEVEL.set(parse_level()).is_err() {
        return;
    }
    let Ok(dir) = lyrics_core::app_data_dir() else {
        return;
    };
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join("app.log");
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > MAX_BYTES {
            let backup = dir.join("app.log.bak");
            let _ = std::fs::remove_file(&backup);
            let _ = std::fs::rename(&path, &backup);
        }
    }
    if let Ok(file) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = LOG_FILE.set(Mutex::new(file));
    }
}

pub(crate) fn write(level: u8, target: &str, message: &str) {
    let max = MAX_LEVEL.get().copied().unwrap_or(INFO);
    if max == 0 || level > max {
        return;
    }
    let Some(file) = LOG_FILE.get() else {
        return;
    };
    let line = format!(
        "{} {} {} {}\n",
        timestamp_now(),
        level_name(level),
        target,
        message
    );
    if let Ok(mut file) = file.lock() {
        let _ = file.write_all(line.as_bytes());
        let _ = file.flush();
    }
}

fn timestamp_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64;
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (hour, minute, second) = (tod / 3600, (tod % 3600) / 60, tod % 60);
    // Civil-from-days (Howard Hinnant's algorithm), epoch 1970-01-01.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
}

#[macro_export]
macro_rules! applog_error {
    ($($t:tt)*) => {
        $crate::applog::write($crate::applog::ERROR, module_path!(), &format!($($t)*))
    };
}

#[macro_export]
macro_rules! applog_warn {
    ($($t:tt)*) => {
        $crate::applog::write($crate::applog::WARN, module_path!(), &format!($($t)*))
    };
}

#[macro_export]
macro_rules! applog_info {
    ($($t:tt)*) => {
        $crate::applog::write($crate::applog::INFO, module_path!(), &format!($($t)*))
    };
}

#[macro_export]
macro_rules! applog_debug {
    ($($t:tt)*) => {
        $crate::applog::write($crate::applog::DEBUG, module_path!(), &format!($($t)*))
    };
}
