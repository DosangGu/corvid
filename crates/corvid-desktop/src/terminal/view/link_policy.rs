use std::ops::Range;
use std::sync::OnceLock;

use gpui::{ClipboardItem, Context, Modifiers, Window};
use url::Url;

use super::TerminalView;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FileLineAnchor {
    pub start_line: u32,
    pub end_line: Option<u32>,
}

impl FileLineAnchor {
    pub(super) fn format_suffix(self) -> String {
        match self.end_line {
            Some(end) if end > self.start_line => format!(":{}-{}", self.start_line, end),
            _ => format!(":{}", self.start_line),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum LinkTarget {
    External(String),
    LocalFile {
        uri: String,
        display: String,
        anchor: Option<FileLineAnchor>,
    },
    RemoteFile {
        uri: String,
        host: Option<String>,
        path: String,
        anchor: Option<FileLineAnchor>,
        is_unc: bool,
    },
}

impl LinkTarget {
    pub(super) fn preview_label(&self) -> String {
        match self {
            Self::External(url) => url.clone(),
            Self::LocalFile {
                display, anchor, ..
            } => match anchor {
                Some(anchor) => format!("{display}{}", anchor.format_suffix()),
                None => display.clone(),
            },
            Self::RemoteFile {
                host, path, anchor, ..
            } => {
                let suffix = anchor
                    .map(FileLineAnchor::format_suffix)
                    .unwrap_or_default();
                match host {
                    Some(host) => format!("remote ({host}): {path}{suffix}"),
                    None => format!("remote: {path}{suffix}"),
                }
            }
        }
    }

    pub(super) fn is_remote_file(&self) -> bool {
        matches!(self, Self::RemoteFile { .. })
    }
}

impl LinkTarget {
    pub(super) fn preview_hint_with_viewer(&self, viewer_available: bool) -> String {
        let action = match self {
            Self::RemoteFile { is_unc, .. } => {
                if viewer_available && !is_unc {
                    if cfg!(target_os = "macos") {
                        "Cmd+Click to view file"
                    } else {
                        "Ctrl+Click to view file"
                    }
                } else if cfg!(target_os = "macos") {
                    "Cmd+Click to copy path"
                } else {
                    "Ctrl+Click to copy path"
                }
            }
            _ => {
                if cfg!(target_os = "macos") {
                    "Cmd+Click"
                } else {
                    "Ctrl+Click"
                }
            }
        };
        format!("{} · {action}", self.preview_label())
    }
}

const MAX_LINE_ANCHOR: u32 = 10_000_000;

fn parse_line_number(raw: &str) -> Option<u32> {
    let trimmed = raw.strip_prefix(['L', 'l']).unwrap_or(raw);
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n = trimmed.parse::<u32>().ok()?;
    (1..=MAX_LINE_ANCHOR).contains(&n).then_some(n)
}

fn parse_fragment_line_anchor(fragment: Option<&str>) -> Option<FileLineAnchor> {
    let frag = fragment?.trim();
    if frag.is_empty() {
        return None;
    }
    if let Some((start_raw, end_raw)) = frag.split_once('-') {
        let start_line = parse_line_number(start_raw)?;
        let end_line = parse_line_number(end_raw)?;
        if end_line < start_line {
            return None;
        }
        return Some(FileLineAnchor {
            start_line,
            end_line: (end_line > start_line).then_some(end_line),
        });
    }
    let start_line = parse_line_number(frag)?;
    Some(FileLineAnchor {
        start_line,
        end_line: None,
    })
}

fn split_trailing_line_col_anchor(path: &str) -> (String, Option<FileLineAnchor>) {
    let bytes = path.as_bytes();
    let drive_prefix_len = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
    {
        2
    } else if bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
    {
        3
    } else {
        0
    };
    let tail = &path[drive_prefix_len..];
    let Some((before_last, last)) = tail.rsplit_once(':') else {
        return (path.to_owned(), None);
    };
    if last.is_empty() || !last.bytes().all(|b| b.is_ascii_digit()) {
        return (path.to_owned(), None);
    }
    if let Some((before_line, line_raw)) = before_last.rsplit_once(':')
        && !line_raw.is_empty()
        && line_raw.bytes().all(|b| b.is_ascii_digit())
        && !before_line.is_empty()
        && let Ok(line) = line_raw.parse::<u32>()
        && (1..=MAX_LINE_ANCHOR).contains(&line)
    {
        return (
            format!("{}{}", &path[..drive_prefix_len], before_line),
            Some(FileLineAnchor {
                start_line: line,
                end_line: None,
            }),
        );
    }
    if !before_last.is_empty()
        && let Ok(line) = last.parse::<u32>()
        && (1..=MAX_LINE_ANCHOR).contains(&line)
    {
        return (
            format!("{}{}", &path[..drive_prefix_len], before_last),
            Some(FileLineAnchor {
                start_line: line,
                end_line: None,
            }),
        );
    }
    (path.to_owned(), None)
}

pub(super) fn link_modifier(modifiers: Modifiers) -> bool {
    modifiers == Modifiers::control()
        || (cfg!(target_os = "macos") && modifiers == Modifiers::command())
}

pub(super) fn is_auto_linkified(visible_text: &str, uri: &str) -> bool {
    visible_text == uri
        || Url::parse(visible_text)
            .ok()
            .zip(Url::parse(uri).ok())
            .is_some_and(|(visible, explicit)| visible == explicit)
}

pub(super) fn classify_explicit_uri(raw: &str, remote_host: Option<&str>) -> Option<LinkTarget> {
    if has_unsafe_uri_chars(raw) {
        return None;
    }
    let (_, target) = raw.split_once(':')?;
    let uri = Url::parse(raw).ok()?;
    match uri.scheme() {
        "http" | "https" | "vscode"
            if target
                .strip_prefix("//")
                .is_some_and(|host| !host.starts_with('/'))
                && uri.host_str().is_some() =>
        {
            Some(LinkTarget::External(uri.into()))
        }
        "mailto" if !uri.path().is_empty() && !target.starts_with('/') => {
            Some(LinkTarget::External(uri.into()))
        }
        "file" => {
            let raw_path = decode_file_uri_path(&uri);
            if raw_path.is_empty() || has_unsafe_path_chars(&raw_path) {
                return None;
            }
            let fragment_anchor = parse_fragment_line_anchor(uri.fragment());
            let (path, anchor) = if fragment_anchor.is_some() {
                (raw_path, fragment_anchor)
            } else {
                split_trailing_line_col_anchor(&raw_path)
            };
            if path.is_empty() || has_unsafe_path_chars(&path) {
                return None;
            }
            if let Some(remote) = remote_host {
                let host = uri
                    .host_str()
                    .filter(|host| !host.is_empty())
                    .map(str::to_owned)
                    .or_else(|| Some(remote.to_owned()));
                if host.as_deref().is_some_and(has_unsafe_path_chars) {
                    return None;
                }
                return Some(LinkTarget::RemoteFile {
                    uri: uri.into(),
                    host,
                    path,
                    anchor,
                    is_unc: false,
                });
            }
            let has_double_slash_path = target
                .strip_prefix("//")
                .and_then(|rest| rest.split_once('/'))
                .is_some_and(|(_, after_first_slash)| after_first_slash.starts_with('/'));
            let target_lower = target.to_ascii_lowercase();
            let uri_path_lower = uri.path().to_ascii_lowercase();
            let has_encoded_unc = target_lower.starts_with("///%5c")
                || target_lower.starts_with("//%5c")
                || uri_path_lower.starts_with("/%5c");
            if target.starts_with("////")
                || has_double_slash_path
                || has_encoded_unc
                || uri.path().starts_with("//")
                || path.starts_with("//")
                || path.starts_with("\\\\")
                || path.starts_with("/\\")
                || path.starts_with("\\/")
                || path.trim_start_matches('/').starts_with('\\')
            {
                let trimmed = path.trim_start_matches('/').trim_start_matches('\\');
                let unc_host = trimmed
                    .split(['/', '\\'])
                    .next()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if unc_host.as_deref().is_some_and(has_unsafe_path_chars) {
                    return None;
                }
                return Some(LinkTarget::RemoteFile {
                    uri: uri.into(),
                    host: unc_host,
                    path,
                    anchor,
                    is_unc: true,
                });
            }
            if is_local_file_host(uri.host_str()) {
                Some(LinkTarget::LocalFile {
                    uri: uri.into(),
                    display: path,
                    anchor,
                })
            } else {
                let host = uri.host_str().map(str::to_owned);
                if host.as_deref().is_some_and(has_unsafe_path_chars) {
                    return None;
                }
                Some(LinkTarget::RemoteFile {
                    uri: uri.into(),
                    host,
                    path,
                    anchor,
                    is_unc: false,
                })
            }
        }
        _ => None,
    }
}

fn is_local_file_host(host: Option<&str>) -> bool {
    let Some(host) = host.filter(|host| !host.is_empty()) else {
        return true;
    };
    let host = host.trim_end_matches('.');
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    static LOCAL_HOST: OnceLock<Option<String>> = OnceLock::new();
    let local = LOCAL_HOST.get_or_init(|| {
        #[cfg(unix)]
        {
            std::env::var("HOSTNAME")
                .ok()
                .map(|s| s.trim().trim_end_matches('.').to_owned())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    let mut buf = [0 as libc::c_char; 256];
                    if unsafe { libc::gethostname(buf.as_mut_ptr(), buf.len()) } != 0 {
                        return None;
                    }
                    let cstr = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) };
                    cstr.to_str()
                        .ok()
                        .map(|s| s.trim().trim_end_matches('.').to_owned())
                        .filter(|s| !s.is_empty())
                })
        }
        #[cfg(not(unix))]
        {
            std::env::var("COMPUTERNAME")
                .ok()
                .map(|s| s.trim().trim_end_matches('.').to_owned())
                .filter(|s| !s.is_empty())
        }
    });
    local
        .as_deref()
        .is_some_and(|local| host.eq_ignore_ascii_case(local))
}

fn decode_file_uri_path(uri: &Url) -> String {
    if let Ok(path) = uri.to_file_path() {
        return path.to_string_lossy().into_owned();
    }
    percent_decode_lossy(uri.path())
}

fn percent_decode_lossy(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn has_unsafe_path_chars(text: &str) -> bool {
    text.chars().any(is_unsafe_display_char)
}

fn has_unsafe_uri_chars(text: &str) -> bool {
    text.chars()
        .any(|ch| ch == '\\' || is_unsafe_display_char(ch))
}

fn is_unsafe_display_char(ch: char) -> bool {
    corvid_core::layout::is_unsafe_display_char(ch)
}

fn is_scheme_prefix_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.' | '_')
}

fn scheme_start_before(token: &str, colon: usize) -> Option<usize> {
    let prefix = &token.as_bytes()[..colon];
    let after = &token[colon + 1..];
    let scheme_len = if after.starts_with("//") {
        ["https", "http", "vscode"]
            .into_iter()
            .find(|scheme| {
                prefix
                    .len()
                    .checked_sub(scheme.len())
                    .is_some_and(|start| prefix[start..].eq_ignore_ascii_case(scheme.as_bytes()))
            })?
            .len()
    } else if prefix
        .len()
        .checked_sub("mailto".len())
        .is_some_and(|start| prefix[start..].eq_ignore_ascii_case(b"mailto"))
    {
        "mailto".len()
    } else {
        return None;
    };
    let start = colon - scheme_len;
    token[..start]
        .chars()
        .next_back()
        .is_none_or(|ch| !is_scheme_prefix_char(ch))
        .then_some(start)
}

pub(super) fn parse(token: &str, clicked_byte: usize) -> Option<(String, Range<usize>)> {
    for (colon, _) in token.match_indices(':') {
        let Some(scheme_start) = scheme_start_before(token, colon) else {
            continue;
        };
        if scheme_start > clicked_byte {
            break;
        }
        let candidate = trim_end(&token[scheme_start..]);
        let bytes = scheme_start..scheme_start + candidate.len();
        if !bytes.contains(&clicked_byte) || has_unsafe_uri_chars(candidate) {
            continue;
        }
        let Some((_, target)) = candidate.split_once(':') else {
            continue;
        };
        let Ok(uri) = Url::parse(candidate) else {
            continue;
        };
        let valid = match uri.scheme() {
            "http" | "https" | "vscode" => {
                target
                    .strip_prefix("//")
                    .is_some_and(|host| !host.starts_with('/'))
                    && uri.host_str().is_some()
            }
            "mailto" => !uri.path().is_empty() && !target.starts_with('/'),
            _ => false,
        };
        if valid {
            return Some((uri.into(), bytes));
        }
    }
    None
}

pub(super) fn trim_end(text: &str) -> &str {
    let mut balance = [0_i32; 3];
    let mut end = text.len();
    for (index, ch) in text.bytes().enumerate() {
        let (bracket, change) = match ch {
            b'(' => (0, 1),
            b')' => (0, -1),
            b'[' => (1, 1),
            b']' => (1, -1),
            b'{' => (2, 1),
            b'}' => (2, -1),
            _ => continue,
        };
        balance[bracket] += change;
        if balance[bracket] < 0 {
            end = index;
            break;
        }
    }
    text[..end].trim_end_matches([
        '.', ',', ';', ':', '!', '?', '。', '、', '，', '；', '：', '！', '？',
    ])
}

impl TerminalView {
    pub(super) fn open_link(
        &mut self,
        target: LinkTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match target {
            LinkTarget::External(url) => {
                if url.starts_with("http://") || url.starts_with("https://") {
                    cx.open_url(&url);
                } else {
                    let reply = window.prompt(
                        gpui::PromptLevel::Warning,
                        "Open external link?",
                        Some(&format!(
                            "Open this link with an external application?\n\n{url}"
                        )),
                        &[
                            gpui::PromptButton::cancel("Cancel"),
                            gpui::PromptButton::ok("Open"),
                        ],
                        cx,
                    );
                    cx.spawn(async move |_, cx| {
                        if reply.await == Ok(1) {
                            cx.update(|cx| cx.open_url(&url));
                        }
                    })
                    .detach();
                }
            }
            LinkTarget::LocalFile {
                uri,
                display,
                anchor,
            } => {
                let viewer_available = self.can_preview_in_file_viewer();
                let mut buttons = vec![
                    gpui::PromptButton::cancel("Cancel"),
                    gpui::PromptButton::ok("Reveal in Folder"),
                    gpui::PromptButton::new("Open"),
                ];
                if viewer_available {
                    buttons.push(gpui::PromptButton::new("Preview in Pane"));
                }
                let detail = match anchor {
                    Some(anchor) => format!("{display}{}", anchor.format_suffix()),
                    None => display.clone(),
                };
                let reply = window.prompt(
                    gpui::PromptLevel::Info,
                    "Open local file?",
                    Some(&format!(
                        "Target path:\n{detail}\n\nReveal in folder is safer than opening directly."
                    )),
                    &buttons,
                    cx,
                );
                cx.spawn_in(window, async move |view, cx| match reply.await {
                    Ok(1) => {
                        let _ = cx.update(|_, cx| cx.reveal_path(std::path::Path::new(&display)));
                    }
                    Ok(2) => {
                        let _ = cx.update(|_, cx| cx.open_url(&uri));
                    }
                    Ok(3) if viewer_available => {
                        let _ = view.update_in(cx, |this, window, cx| {
                            if !this.try_open_in_file_viewer(
                                &display,
                                anchor,
                                Some(&uri),
                                window,
                                cx,
                            ) {
                                cx.write_to_clipboard(ClipboardItem::new_string(display));
                                this.set_notice("File viewer unavailable; copied path.", cx);
                            }
                        });
                    }
                    _ => {}
                })
                .detach();
            }
            LinkTarget::RemoteFile {
                uri,
                path,
                anchor,
                is_unc,
                ..
            } => {
                if !is_unc && self.try_open_in_file_viewer(&path, anchor, Some(&uri), window, cx) {
                    return;
                }
                cx.write_to_clipboard(ClipboardItem::new_string(path));
                self.set_notice("Copied remote file path (not opened locally).", cx);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unsupported_or_malformed_uris() {
        for text in [
            "javascript:alert(1)",
            "file:///tmp/readme",
            "https:///example.test",
            "https://invalid\\example.test",
            "https://%broken",
            "mailto:",
            "vscode:///file",
        ] {
            assert_eq!(parse(text, 1), None, "{text}");
        }
    }

    #[test]
    fn classifies_encoded_and_mixed_slash_unc_file_uris_as_remote() {
        for uri in [
            "file:///%5C%5Cevil/share/a.txt",
            "file://localhost/%5c%5cevil/share/a.txt",
            "file:///%5c/evil/share",
            "file:///%2f/evil/share",
        ] {
            assert!(
                matches!(
                    classify_explicit_uri(uri, None),
                    Some(LinkTarget::RemoteFile { .. })
                ),
                "{uri}"
            );
        }
        assert!(matches!(
            classify_explicit_uri("file:///tmp/readme.md", None),
            Some(LinkTarget::LocalFile { .. })
        ));
    }

    #[test]
    fn parses_file_line_anchors_and_marks_unc_links() {
        assert_eq!(
            classify_explicit_uri("file:///repo/src/main.rs#L10", Some("box")),
            Some(LinkTarget::RemoteFile {
                uri: "file:///repo/src/main.rs#L10".into(),
                host: Some("box".into()),
                path: "/repo/src/main.rs".into(),
                anchor: Some(FileLineAnchor {
                    start_line: 10,
                    end_line: None,
                }),
                is_unc: false,
            })
        );
        assert_eq!(
            classify_explicit_uri("file:///repo/src/main.rs#L10-L20", Some("box")),
            Some(LinkTarget::RemoteFile {
                uri: "file:///repo/src/main.rs#L10-L20".into(),
                host: Some("box".into()),
                path: "/repo/src/main.rs".into(),
                anchor: Some(FileLineAnchor {
                    start_line: 10,
                    end_line: Some(20),
                }),
                is_unc: false,
            })
        );
        assert_eq!(
            classify_explicit_uri("file:///repo/src/main.rs:42:5", Some("box")),
            Some(LinkTarget::RemoteFile {
                uri: "file:///repo/src/main.rs:42:5".into(),
                host: Some("box".into()),
                path: "/repo/src/main.rs".into(),
                anchor: Some(FileLineAnchor {
                    start_line: 42,
                    end_line: None,
                }),
                is_unc: false,
            })
        );

        let unc = classify_explicit_uri("file:///%5C%5Cevil/share/a.txt", None).unwrap();
        assert!(matches!(unc, LinkTarget::RemoteFile { is_unc: true, .. }));
        assert!(unc.preview_hint_with_viewer(true).contains("to copy path"));

        let remote = classify_explicit_uri("file:///repo/src/main.rs#L7", Some("box")).unwrap();
        assert!(
            remote
                .preview_hint_with_viewer(true)
                .contains("to view file")
        );
        assert!(
            remote
                .preview_hint_with_viewer(false)
                .contains("to copy path")
        );
    }
}
