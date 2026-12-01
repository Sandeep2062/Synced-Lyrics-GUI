use crate::downloads::format_duration_hms;
use crate::MainWindow;
use lyrics_core::{
    provider_quota_snapshots, save_settings, AppSettings, ProviderName, ProviderQuotaSnapshot,
};
use slint::{ComponentHandle, Timer, TimerMode};
use std::thread;
use std::time::Duration;

// ---------------------------------------------------------------------------
// Updates and links
// ---------------------------------------------------------------------------

pub(crate) const REPOSITORY_URL: &str = "https://github.com/Sandeep2062/Synced-Lyrics-GUI";
pub(crate) const LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/Sandeep2062/Synced-Lyrics-GUI/releases/latest";

/// One line describing whether a newer release exists. Never fails: an offline
/// machine or a repository with no releases yet gets a sentence, not an error.
pub(crate) fn latest_release_status() -> String {
    let current = env!("CARGO_PKG_VERSION");
    let client = match reqwest::blocking::Client::builder()
        .user_agent(concat!("SyncedLyrics/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(10))
        .build()
    {
        Ok(client) => client,
        Err(e) => return format!("Could not check for updates: {e}"),
    };

    let response = match client.get(LATEST_RELEASE_API).send() {
        Ok(response) => response,
        Err(e) => return format!("Could not reach GitHub: {e}"),
    };
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return "No releases published yet".to_string();
    }
    if !response.status().is_success() {
        return format!("GitHub returned {} — try again later", response.status());
    }

    let body: serde_json::Value = match response.json() {
        Ok(body) => body,
        Err(e) => return format!("Unexpected reply from GitHub: {e}"),
    };
    let Some(tag) = body.get("tag_name").and_then(|tag| tag.as_str()) else {
        return "No releases published yet".to_string();
    };

    if version_is_newer(tag.trim_start_matches(['v', 'V']), current) {
        format!("Version {tag} is available")
    } else {
        format!("Up to date (v{current})")
    }
}

/// Dotted-numeric comparison. Anything it cannot parse (a pre-release suffix,
/// say) counts as "not newer", so it can never nag about a tag it does not
/// understand.
pub(crate) fn version_is_newer(candidate: &str, current: &str) -> bool {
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

/// Hands `url` to the desktop's default browser. `std` has no "open a link",
/// but every platform has a one-liner for it.
pub(crate) fn open_in_browser(url: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut command = std::process::Command::new("cmd");
        command.args(["/C", "start", "", url]);
        command
    };
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = std::process::Command::new("open");
        command.arg(url);
        command
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = {
        let mut command = std::process::Command::new("xdg-open");
        command.arg(url);
        command
    };

    command
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

pub(crate) fn apply_settings_to_ui(window: &MainWindow, settings: &AppSettings) {
    window.set_app_version(env!("CARGO_PKG_VERSION").into());
    window.set_settings_enable_lrclib(settings.lrclib_enabled);
    window.set_settings_enable_musixmatch(settings.musixmatch_enabled);
    window.set_settings_musixmatch_key(settings.musixmatch_api_key.clone().into());
    window.set_settings_enable_netease(settings.netease_enabled);
    window.set_settings_enable_megalobiz(settings.megalobiz_enabled);
    window.set_settings_enable_genius(settings.genius_enabled);
    window.set_settings_genius_token(settings.genius_api_token.clone().into());
    window.set_settings_lrclib_url(settings.lrclib_base_url.clone().into());
    window.set_settings_request_interval(settings.request_interval_secs as f32);
    window.set_volume(settings.volume);
    window.set_is_muted(settings.muted);
    let cache_idx = match settings.retry_days {
        0..=7 => 0,
        8..=14 => 1,
        15..=30 => 2,
        _ => 3,
    };
    window.set_settings_cache_period_idx(cache_idx);
    window.set_settings_scan_on_startup(settings.scan_on_startup);
    window.set_settings_backup_before_overwrite(settings.backup_lyrics_before_overwrite);
    window.set_is_dark(settings.is_dark);
    window.set_settings_embed_lyrics_in_tags(settings.embed_lyrics_in_tags);
    window.set_repeat_mode(i32::from(settings.repeat_mode.min(2)));
    window.set_shuffle_enabled(settings.shuffle_enabled);
    refresh_provider_quotas(window);
}

// ---------------------------------------------------------------------------
// Provider quota
// ---------------------------------------------------------------------------

/// Groups thousands with commas so a daily cap reads as `1,000` not `1000`.
pub(crate) fn format_thousands(value: u32) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// The two display strings for one provider's quota, plus whether it is
/// currently unable to serve requests (cooldown or exhausted daily budget).
///
/// Kept pure so the wording can be unit-tested without a UI or a live limiter.
pub(crate) fn format_provider_quota_texts(
    snapshot: &ProviderQuotaSnapshot,
) -> (String, String, bool) {
    let limit_text = if snapshot.requests_per_day() == 0 {
        format!(
            "Limit: {}/min · Unlimited/day",
            snapshot.requests_per_minute()
        )
    } else {
        format!(
            "Limit: {}/min · {}/day",
            snapshot.requests_per_minute(),
            format_thousands(snapshot.requests_per_day())
        )
    };

    if snapshot.daily_limit_exhausted() {
        // Prefer the armed cooldown (the provider's own Retry-After) but fall
        // back to the daily window so the countdown is never blank.
        let seconds = snapshot
            .cooldown_seconds()
            .unwrap_or_else(|| snapshot.daily_reset_seconds());
        let remaining = format!(
            "Daily limit reached — resets in {}",
            format_duration_hms(seconds)
        );
        return (limit_text, remaining, true);
    }

    if let Some(seconds) = snapshot.cooldown_seconds().filter(|&s| s > 0) {
        let remaining = format!("Rate limited — resumes in {seconds}s");
        return (limit_text, remaining, true);
    }

    let remaining = match snapshot.daily_remaining() {
        Some(daily) => format!(
            "Remaining: {}/min · {}/day",
            snapshot.minute_remaining(),
            format_thousands(daily)
        ),
        None => format!("Remaining: {}/min", snapshot.minute_remaining()),
    };
    (limit_text, remaining, false)
}

/// Pushes every provider's live rate limit and remaining quota into the window.
pub(crate) fn refresh_provider_quotas(window: &MainWindow) {
    for snapshot in provider_quota_snapshots() {
        let (limit_text, remaining_text, exhausted) = format_provider_quota_texts(&snapshot);
        match snapshot.provider {
            ProviderName::Lrclib => {
                window.set_quota_lrclib_limit(limit_text.into());
                window.set_quota_lrclib_remaining(remaining_text.into());
                window.set_quota_lrclib_exhausted(exhausted);
            }
            ProviderName::Musixmatch => {
                window.set_quota_musixmatch_limit(limit_text.into());
                window.set_quota_musixmatch_remaining(remaining_text.into());
                window.set_quota_musixmatch_exhausted(exhausted);
            }
            ProviderName::Netease => {
                window.set_quota_netease_limit(limit_text.into());
                window.set_quota_netease_remaining(remaining_text.into());
                window.set_quota_netease_exhausted(exhausted);
            }
            ProviderName::Megalobiz => {
                window.set_quota_megalobiz_limit(limit_text.into());
                window.set_quota_megalobiz_remaining(remaining_text.into());
                window.set_quota_megalobiz_exhausted(exhausted);
            }
            ProviderName::Genius => {
                window.set_quota_genius_limit(limit_text.into());
                window.set_quota_genius_remaining(remaining_text.into());
                window.set_quota_genius_exhausted(exhausted);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Wiring
// ---------------------------------------------------------------------------

// The quota ticker lives for the process lifetime. Holding it in a thread-local
// keeps it alive without leaking and without changing `wire_settings_and_updates`
// into a timer-returning function (which would churn every call site).
thread_local! {
    static QUOTA_TIMER: std::cell::RefCell<Option<Timer>> = const { std::cell::RefCell::new(None) };
}

/// Starts the once-a-second quota refresh, but only while a view that shows the
/// quota (Settings, or either download/chooser overlay) is on screen.
fn start_quota_timer(window: &MainWindow) {
    let weak = window.as_weak();
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
        let Some(w) = weak.upgrade() else { return };
        if w.get_active_tab() == 4 || w.get_batch_download_open() || w.get_chooser_open() {
            refresh_provider_quotas(&w);
        }
    });
    QUOTA_TIMER.with(|slot| {
        *slot.borrow_mut() = Some(timer);
    });
}

pub(crate) fn wire_settings_and_updates(window: &MainWindow) {
    start_quota_timer(window);
    {
        let weak = window.as_weak();
        window.on_save_settings(move || {
            let Some(w) = weak.upgrade() else { return };
            let settings = AppSettings {
                lrclib_enabled: w.get_settings_enable_lrclib(),
                musixmatch_enabled: w.get_settings_enable_musixmatch(),
                musixmatch_api_key: w.get_settings_musixmatch_key().to_string(),
                netease_enabled: w.get_settings_enable_netease(),
                megalobiz_enabled: w.get_settings_enable_megalobiz(),
                genius_enabled: w.get_settings_enable_genius(),
                genius_api_token: w.get_settings_genius_token().to_string(),
                lrclib_base_url: w.get_settings_lrclib_url().to_string(),
                request_interval_secs: w.get_settings_request_interval() as f64,
                retry_days: match w.get_settings_cache_period_idx() {
                    0 => 7,
                    1 => 14,
                    2 => 30,
                    _ => 0,
                },
                volume: w.get_volume(),
                muted: w.get_is_muted(),
                window_width: 1280,
                window_height: 820,
                scan_on_startup: w.get_settings_scan_on_startup(),
                backup_lyrics_before_overwrite: w.get_settings_backup_before_overwrite(),
                is_dark: w.get_is_dark(),
                embed_lyrics_in_tags: w.get_settings_embed_lyrics_in_tags(),
                repeat_mode: w.get_repeat_mode().clamp(0, 2) as u8,
                shuffle_enabled: w.get_shuffle_enabled(),
            };
            let status = match save_settings(&settings) {
                Ok(()) => "Saved".to_string(),
                Err(e) => format!("Could not save: {e}"),
            };
            w.set_settings_status(status.into());
            refresh_provider_quotas(&w);
            let weak = w.as_weak();
            Timer::single_shot(Duration::from_secs(2), move || {
                if let Some(w) = weak.upgrade() {
                    w.set_settings_status("".into());
                }
            });
        });
    }
    {
        window.on_open_github(move || {
            if let Err(e) = open_in_browser(REPOSITORY_URL) {
                eprintln!("Could not open {REPOSITORY_URL}: {e}");
            }
        });
    }
    {
        let weak = window.as_weak();
        window.on_check_updates(move || {
            let Some(w) = weak.upgrade() else { return };
            w.set_updates_checking(true);
            w.set_update_available(false);
            w.set_updates_status("Checking for updates…".into());
            let weak = w.as_weak();
            thread::spawn(move || {
                let status = latest_release_status();
                let newer = status.starts_with("Version ");
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = weak.upgrade() {
                        w.set_updates_checking(false);
                        w.set_update_available(newer);
                        w.set_updates_status(status.into());
                    }
                });
            });
        });
    }
    {
        let weak = window.as_weak();
        window.on_install_update(move || {
            let Some(w) = weak.upgrade() else { return };
            if w.get_update_installing() {
                return;
            }
            w.set_update_installing(true);
            w.set_updates_status("Starting download…".into());
            let weak = w.as_weak();
            thread::spawn(move || {
                let exe = match std::env::current_exe() {
                    Ok(exe) => exe,
                    Err(error) => {
                        let message = format!("Could not locate the running app: {error}");
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(w) = weak.upgrade() {
                                w.set_update_installing(false);
                                w.set_updates_status(message.into());
                            }
                        });
                        return;
                    }
                };

                let progress_weak = weak.clone();
                let (outcome, message) =
                    crate::update_install::download_and_install(&exe, |stage| {
                        use crate::update_install::UpdateStage;
                        let text = match stage {
                            UpdateStage::Downloading(done, total) if total > 0 => format!(
                                "Downloading… {:.1} / {:.1} MB",
                                done as f64 / 1_048_576.0,
                                total as f64 / 1_048_576.0
                            ),
                            UpdateStage::Downloading(done, _) => {
                                format!("Downloading… {:.1} MB", done as f64 / 1_048_576.0)
                            }
                            UpdateStage::Installing => "Installing update…".to_string(),
                            UpdateStage::Done(text) | UpdateStage::Failed(text) => text,
                        };
                        let weak = progress_weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(w) = weak.upgrade() {
                                w.set_updates_status(text.into());
                            }
                        });
                    });

                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = weak.upgrade() {
                        w.set_update_installing(false);
                        // A finished install leaves nothing to offer; a failure
                        // keeps the button so the user can retry.
                        if outcome == crate::update_install::InstallOutcome::Installed {
                            w.set_update_available(false);
                        }
                        w.set_updates_status(message.into());
                    }
                });
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lyrics_core::QuotaStatus;

    #[allow(clippy::too_many_arguments)]
    fn snapshot(
        provider: ProviderName,
        requests_per_minute: u32,
        requests_per_day: u32,
        minute_remaining: u32,
        daily_remaining: Option<u32>,
        cooldown_seconds: Option<u64>,
        daily_limit_exhausted: bool,
        daily_reset_seconds: u64,
    ) -> ProviderQuotaSnapshot {
        ProviderQuotaSnapshot {
            provider,
            status: QuotaStatus {
                requests_per_minute,
                minute_used: requests_per_minute.saturating_sub(minute_remaining),
                minute_remaining,
                requests_per_day,
                daily_used: requests_per_day.saturating_sub(daily_remaining.unwrap_or(0)),
                daily_remaining,
                cooldown_seconds,
                daily_limit_exhausted,
                daily_reset_seconds,
            },
        }
    }

    #[test]
    fn quota_texts_show_unlimited_when_there_is_no_daily_cap() {
        let snap = snapshot(ProviderName::Lrclib, 120, 0, 118, None, None, false, 0);
        let (limit, remaining, exhausted) = format_provider_quota_texts(&snap);
        assert_eq!(limit, "Limit: 120/min · Unlimited/day");
        assert_eq!(remaining, "Remaining: 118/min");
        assert!(!exhausted);
    }

    #[test]
    fn quota_texts_show_a_grouped_daily_cap_and_remainder() {
        let snap = snapshot(
            ProviderName::Megalobiz,
            30,
            1000,
            28,
            Some(994),
            None,
            false,
            0,
        );
        let (limit, remaining, exhausted) = format_provider_quota_texts(&snap);
        assert_eq!(limit, "Limit: 30/min · 1,000/day");
        assert_eq!(remaining, "Remaining: 28/min · 994/day");
        assert!(!exhausted);
    }

    #[test]
    fn quota_texts_count_down_to_the_daily_reset_when_exhausted() {
        // Exhausted with no armed cooldown falls back to the daily window.
        let snap = snapshot(
            ProviderName::Megalobiz,
            30,
            1000,
            30,
            Some(0),
            None,
            true,
            3_725,
        );
        let (limit, remaining, exhausted) = format_provider_quota_texts(&snap);
        assert_eq!(limit, "Limit: 30/min · 1,000/day");
        assert_eq!(remaining, "Daily limit reached — resets in 1:02:05");
        assert!(exhausted);

        // An armed cooldown (the provider's own Retry-After) wins over the
        // daily window when both are present.
        let with_cooldown = snapshot(
            ProviderName::Megalobiz,
            30,
            1000,
            30,
            Some(0),
            Some(90),
            true,
            3_725,
        );
        let (_, remaining, _) = format_provider_quota_texts(&with_cooldown);
        assert_eq!(remaining, "Daily limit reached — resets in 01:30");
    }

    #[test]
    fn quota_texts_prefer_the_cooldown_when_rate_limited() {
        let snap = snapshot(ProviderName::Genius, 60, 0, 55, None, Some(42), false, 0);
        let (_, remaining, exhausted) = format_provider_quota_texts(&snap);
        assert_eq!(remaining, "Rate limited — resumes in 42s");
        assert!(exhausted);
    }

    #[test]
    fn thousands_grouping_handles_every_magnitude() {
        assert_eq!(format_thousands(0), "0");
        assert_eq!(format_thousands(999), "999");
        assert_eq!(format_thousands(1_000), "1,000");
        assert_eq!(format_thousands(12_345), "12,345");
        assert_eq!(format_thousands(1_234_567), "1,234,567");
    }

    #[test]
    fn version_compare_handles_the_shapes_a_release_tag_takes() {
        assert!(version_is_newer("1.0.1", "1.0.0"));
        assert!(version_is_newer("0.2", "0.1.9"));
        assert!(version_is_newer("2.0.0", "1.9.9"));
        assert!(!version_is_newer("1.0.0", "1.0.0"));
        assert!(!version_is_newer("0.9.9", "1.0.0"));
        // A tag we cannot parse must never report a phantom update.
        assert!(!version_is_newer("1.1.0-beta.1", "1.0.0"));
        assert!(!version_is_newer("", "1.0.0"));
    }

    #[test]
    fn appearance_and_tag_defaults_match_the_settings_model() {
        // The window defaults and `AppSettings::default()` must agree, or the
        // first launch would silently drop the user's persisted appearance.
        let defaults = AppSettings::default();
        assert!(defaults.is_dark);
        assert!(!defaults.embed_lyrics_in_tags);
    }
}
