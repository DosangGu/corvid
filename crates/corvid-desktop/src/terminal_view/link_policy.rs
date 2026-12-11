use std::ops::Range;
use std::sync::OnceLock;

use gpui::{ClipboardItem, Context, Modifiers, Window};
use url::Url;

use super::TerminalView;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum LinkTarget {
    External(String),
    LocalFile {
        uri: String,
        display: String,
    },
    RemoteFile {
        uri: String,
        host: Option<String>,
        path: String,
    },
}

impl LinkTarget {
    pub(super) fn preview_label(&self) -> String {
        match self {
            Self::External(url) => url.clone(),
            Self::LocalFile { display, .. } => display.clone(),
            Self::RemoteFile { host, path, .. } => match host {
                Some(host) => format!("remote ({host}): {path}"),
                None => format!("remote: {path}"),
            },
        }
    }

    pub(super) fn is_remote_file(&self) -> bool {
        matches!(self, Self::RemoteFile { .. })
    }
}

impl LinkTarget {
    pub(super) fn preview_hint(&self) -> String {
        let action = if self.is_remote_file() {
            if cfg!(target_os = "macos") {
                "Cmd+Click to copy path"
            } else {
                "Ctrl+Click to copy path"
            }
        } else if cfg!(target_os = "macos") {
            "Cmd+Click"
        } else {
            "Ctrl+Click"
        };
        format!("{} · {action}", self.preview_label())
    }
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
            let path = decode_file_uri_path(&uri);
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
                });
            }
            if is_local_file_host(uri.host_str()) {
                Some(LinkTarget::LocalFile {
                    uri: uri.into(),
                    display: path,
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
            LinkTarget::LocalFile { uri, display } => {
                let reply = window.prompt(
                        gpui::PromptLevel::Info,
                        "Open local file?",
                        Some(&format!(
                            "Target path:\n{display}\n\nReveal in folder is safer than opening directly."
                        )),
                        &[
                            gpui::PromptButton::cancel("Cancel"),
                            gpui::PromptButton::ok("Reveal in Folder"),
                            gpui::PromptButton::new("Open"),
                        ],
                        cx,
                    );
                cx.spawn(async move |_, cx| match reply.await {
                    Ok(1) => {
                        cx.update(|cx| cx.reveal_path(std::path::Path::new(&display)));
                    }
                    Ok(2) => {
                        cx.update(|cx| cx.open_url(&uri));
                    }
                    _ => {}
                })
                .detach();
            }
            LinkTarget::RemoteFile { path, .. } => {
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
}
