use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_process::Command;
use corvid_async::time::timeout;

const MAX_TITLE_CHARS: usize = 120;
const MAX_BODY_CHARS: usize = 240;
const NOTIFY_TIMEOUT: Duration = Duration::from_secs(3);
const NOTIFY_COOLDOWN: Duration = Duration::from_millis(500);

#[derive(Default)]
struct NotifyDispatcher {
    in_flight: bool,
    last_sent: Option<Instant>,
    pending: Option<(String, String)>,
}

fn dispatcher() -> &'static Mutex<NotifyDispatcher> {
    static DISPATCHER: OnceLock<Mutex<NotifyDispatcher>> = OnceLock::new();
    DISPATCHER.get_or_init(|| Mutex::new(NotifyDispatcher::default()))
}

fn normalize_notification(title: &str, body: &str) -> Option<(String, String)> {
    let clean_title = sanitize(title, MAX_TITLE_CHARS);
    let clean_body = sanitize(body, MAX_BODY_CHARS);
    if clean_title.is_empty() && clean_body.is_empty() {
        return None;
    }
    if clean_title.is_empty() {
        Some(("Corvid".to_owned(), clean_body))
    } else {
        Some((clean_title, clean_body))
    }
}

fn sanitize(text: &str, max_chars: usize) -> String {
    text.chars()
        .map(|ch| if ch == '\n' || ch == '\r' { ' ' } else { ch })
        .filter(|ch| !corvid_core::layout::is_unsafe_display_char(*ch))
        .collect::<String>()
        .trim()
        .chars()
        .take(max_chars)
        .collect()
}

pub(crate) fn sanitize_notice_text(title: &str, body: &str) -> Option<String> {
    let clean_title = sanitize(title, MAX_TITLE_CHARS);
    let clean_body = sanitize(body, MAX_BODY_CHARS);
    match (clean_title.is_empty(), clean_body.is_empty()) {
        (false, false) => Some(format!("{clean_title} — {clean_body}")),
        (false, true) => Some(clean_title),
        (true, false) => Some(clean_body),
        (true, true) => None,
    }
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn escape_pango_markup(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

pub(crate) async fn send_os_notification(title: String, body: String) {
    let Some((title, body)) = normalize_notification(&title, &body) else {
        return;
    };
    {
        let mut guard = dispatcher()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.in_flight {
            guard.pending = Some((title, body));
            return;
        }
        guard.in_flight = true;
    }

    let mut next = Some((title, body));
    while let Some((t, b)) = next {
        let wait = {
            let guard = dispatcher()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .last_sent
                .and_then(|last| NOTIFY_COOLDOWN.checked_sub(last.elapsed()))
        };
        if let Some(delay) = wait {
            corvid_async::time::sleep(delay).await;
        }
        dispatch_os_notification(&t, &b).await;
        let mut guard = dispatcher()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.last_sent = Some(Instant::now());
        next = guard.pending.take();
        if next.is_none() {
            guard.in_flight = false;
        }
    }
}

#[cfg(target_os = "linux")]
async fn dispatch_os_notification(title: &str, body: &str) {
    use std::process::Stdio;

    let escaped_body = escape_pango_markup(body);
    let mut command = Command::new("notify-send");
    command
        .args([
            "--app-name=Corvid",
            "--icon=corvid",
            "--",
            title,
            &escaped_body,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let _ = timeout(NOTIFY_TIMEOUT, command.status()).await;
}

#[cfg(target_os = "macos")]
async fn dispatch_os_notification(title: &str, body: &str) {
    use std::process::Stdio;

    let mut command = Command::new("/usr/bin/osascript");
    command
        .args([
            "-e",
            "on run argv",
            "-e",
            "display notification (item 2 of argv) with title (item 1 of argv)",
            "-e",
            "end run",
            "--",
            title,
            body,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let _ = timeout(NOTIFY_TIMEOUT, command.status()).await;
}

#[cfg(windows)]
async fn dispatch_os_notification(title: &str, body: &str) {
    use std::process::Stdio;

    use async_process::windows::CommandExt;

    let script = concat!(
        "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] > $null; ",
        "$xml = [Windows.UI.Notifications.ToastNotificationManager]::GetTemplateContent(",
        "[Windows.UI.Notifications.ToastTemplateType]::ToastText02); ",
        "$nodes = $xml.GetElementsByTagName('text'); ",
        "$nodes.Item(0).AppendChild($xml.CreateTextNode($env:CORVID_NOTIFY_TITLE)) > $null; ",
        "$nodes.Item(1).AppendChild($xml.CreateTextNode($env:CORVID_NOTIFY_BODY)) > $null; ",
        "$toast = [Windows.UI.Notifications.ToastNotification]::new($xml); ",
        "[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('Corvid').Show($toast)"
    );
    let mut command = Command::new("powershell.exe");
    command
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            script,
        ])
        .env("CORVID_NOTIFY_TITLE", title)
        .env("CORVID_NOTIFY_BODY", body)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .kill_on_drop(true);
    let _ = timeout(NOTIFY_TIMEOUT, command.status()).await;
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
async fn dispatch_os_notification(_title: &str, _body: &str) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_title_body_and_falls_back_to_corvid() {
        assert_eq!(normalize_notification("  ", "\n\t"), None);
        assert_eq!(
            normalize_notification("", "  Build\npassed\x07 "),
            Some(("Corvid".into(), "Build passed".into()))
        );
        assert_eq!(
            normalize_notification("Tests", "All ok"),
            Some(("Tests".into(), "All ok".into()))
        );
        assert_eq!(
            escape_pango_markup("<b>&\"hi\"</b>"),
            "&lt;b&gt;&amp;\"hi\"&lt;/b&gt;"
        );
        assert_eq!(
            sanitize_notice_text("T\u{202e}itle", "Body\x1b[31m!"),
            Some("Title — Body[31m!".into())
        );
        let long = "a".repeat(300);
        let (title, body) = normalize_notification(&long, &long).unwrap();
        assert_eq!(title.chars().count(), MAX_TITLE_CHARS);
        assert_eq!(body.chars().count(), MAX_BODY_CHARS);
    }
}
