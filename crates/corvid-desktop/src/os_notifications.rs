use std::time::Duration;

use async_process::Command;
use corvid_async::time::timeout;

const MAX_TITLE_CHARS: usize = 120;
const MAX_BODY_CHARS: usize = 240;
const NOTIFY_TIMEOUT: Duration = Duration::from_secs(3);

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

pub(crate) async fn send_os_notification(title: String, body: String) {
    let Some((title, body)) = normalize_notification(&title, &body) else {
        return;
    };
    dispatch_os_notification(&title, &body).await;
}

#[cfg(target_os = "linux")]
async fn dispatch_os_notification(title: &str, body: &str) {
    let mut command = Command::new("notify-send");
    command
        .args(["--app-name=Corvid", "--icon=corvid", "--", title, body])
        .kill_on_drop(true);
    let _ = timeout(NOTIFY_TIMEOUT, command.status()).await;
}

#[cfg(target_os = "macos")]
async fn dispatch_os_notification(title: &str, body: &str) {
    let mut command = Command::new("osascript");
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
        let long = "a".repeat(300);
        let (title, body) = normalize_notification(&long, &long).unwrap();
        assert_eq!(title.chars().count(), MAX_TITLE_CHARS);
        assert_eq!(body.chars().count(), MAX_BODY_CHARS);
    }
}
