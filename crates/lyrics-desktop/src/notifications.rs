//! Desktop notifications.
//!
//! Batch work keeps running while the window is minimised or behind other
//! applications, so finishing a run should be visible without switching back.
//! Delivery happens on a detached thread: the caller (often a UI callback) must
//! never wait for D-Bus to answer or for PowerShell to start.

use std::thread;

/// Show a desktop notification with the given title and body.
///
/// Headless tests set `SYNCED_LYRICS_DATA_DIR`; they must not spawn real OS
/// notifications or shell out to a notifier.
pub(crate) fn notify_desktop(title: &str, body: &str) {
    if std::env::var_os("SYNCED_LYRICS_DATA_DIR").is_some() {
        return;
    }

    let title = title.to_owned();
    let body = body.to_owned();
    thread::spawn(move || deliver(&title, &body));
}

#[cfg(target_os = "linux")]
fn deliver(title: &str, body: &str) {
    linux::notify(title, body);
}

#[cfg(target_os = "windows")]
fn deliver(title: &str, body: &str) {
    windows::notify(title, body);
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn deliver(_title: &str, _body: &str) {}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::HashMap;
    use std::process::Command;

    use zbus::zvariant::Value;

    const APP_NAME: &str = "Synced Lyrics";
    const APP_ICON: &str = "lyrics-desktop";
    const DESTINATION: &str = "org.freedesktop.Notifications";
    const PATH: &str = "/org/freedesktop/Notifications";
    const INTERFACE: &str = "org.freedesktop.Notifications";
    const TIMEOUT_MS: i32 = 8000;

    pub(super) fn notify(title: &str, body: &str) {
        if let Err(e) = send_via_dbus(title, body) {
            crate::applog_warn!("Desktop notification D-Bus fallback: {e}");
            send_via_notify_send(title, body);
        }
    }

    /// `org.freedesktop.Notifications.Notify`, the interface every desktop
    /// notification daemon (GNOME, KDE, dunst, mako, …) exports.
    fn send_via_dbus(title: &str, body: &str) -> zbus::Result<()> {
        let connection = zbus::blocking::Connection::session()?;
        let mut hints = HashMap::<String, Value<'static>>::new();
        // KDE Plasma 6 needs `desktop-entry` to map the notification to an
        // installed .desktop file before it will display it reliably.
        hints.insert("desktop-entry".to_string(), Value::from("lyrics-desktop"));
        hints.insert("urgency".to_string(), Value::from(1u8));
        connection.call_method(
            Some(DESTINATION),
            PATH,
            Some(INTERFACE),
            "Notify",
            &(
                APP_NAME,
                0u32,
                APP_ICON,
                title,
                body,
                Vec::<String>::new(),
                hints,
                TIMEOUT_MS,
            ),
        )?;
        Ok(())
    }

    /// Sessions without a notification daemon still usually ship the
    /// `notify-send` helper from libnotify.
    fn send_via_notify_send(title: &str, body: &str) {
        let _ = Command::new("notify-send")
            .args([
                "-a",
                APP_NAME,
                "-i",
                APP_ICON,
                "-u",
                "normal",
                "-t",
                "8000",
                "-h",
                "string:desktop-entry:lyrics-desktop",
                title,
                body,
            ])
            .output();
    }
}

#[cfg(target_os = "windows")]
mod windows {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    /// Keep the short-lived PowerShell helper from flashing a console window.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const APP_NAME: &str = "Synced Lyrics";

    pub(super) fn notify(title: &str, body: &str) {
        let script = toast_script(title, body);
        let _ = Command::new("powershell.exe")
            .creation_flags(CREATE_NO_WINDOW)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
            ])
            .arg(&script)
            .output();
    }

    fn toast_script(title: &str, body: &str) -> String {
        let title = super::escape_single_quotes(title);
        let body = super::escape_single_quotes(body);
        TOAST_SCRIPT
            .replace("__APP__", APP_NAME)
            .replace("__TITLE__", &title)
            .replace("__BODY__", &body)
    }

    /// A Windows toast, falling back to a tray balloon on older builds where
    /// the WinRT notification APIs are unavailable.
    const TOAST_SCRIPT: &str = r#"
try {
    [Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] | Out-Null
    [Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom, ContentType = WindowsRuntime] | Out-Null
    $xml = New-Object Windows.Data.Xml.Dom.XmlDocument
    $xml.LoadXml('<toast><visual><binding template="ToastGeneric"><text>__TITLE__</text><text>__BODY__</text></binding></visual></toast>')
    $toast = New-Object Windows.UI.Notifications.ToastNotification $xml
    [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('__APP__').Show($toast)
} catch {
    Add-Type -AssemblyName System.Windows.Forms
    Add-Type -AssemblyName System.Drawing
    $icon = New-Object System.Windows.Forms.NotifyIcon
    $icon.Icon = [System.Drawing.SystemIcons]::Information
    $icon.Visible = $true
    $icon.ShowBalloonTip(8000, '__TITLE__', '__BODY__', [System.Windows.Forms.ToolTipIcon]::Info)
    Start-Sleep -Milliseconds 600
    $icon.Dispose()
}
"#;
}

/// Double single quotes so a value can sit inside a PowerShell single-quoted
/// string without terminating it.
#[cfg(any(target_os = "windows", test))]
fn escape_single_quotes(input: &str) -> String {
    input.replace('\'', "''")
}

#[cfg(test)]
mod tests {
    use super::escape_single_quotes;

    #[test]
    fn escapes_single_quotes_for_powershell() {
        assert_eq!(escape_single_quotes("Don't stop"), "Don''t stop");
        assert_eq!(escape_single_quotes("O'Brien's"), "O''Brien''s");
        assert_eq!(escape_single_quotes("no quotes"), "no quotes");
    }
}
