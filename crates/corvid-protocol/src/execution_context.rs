use crate::reported_directory::format_reported_directory;
use crate::wire::{ExecutionContext, ExecutionContextEntry, ReportedDirectory};

pub const MAX_EXECUTION_CONTEXT_DEPTH: usize = 8;
const MAX_FIELD_BYTES: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContextCommand {
    Start(ExecutionContextEntry),
    End { id: String },
}

pub fn parse_osc3008(raw: &str) -> Option<ContextCommand> {
    let payload = raw.strip_prefix("3008;")?;
    let mut start_id: Option<String> = None;
    let mut end_id: Option<String> = None;
    let mut kind = String::new();
    let mut user: Option<String> = None;
    let mut host: Option<String> = None;
    let mut container: Option<String> = None;

    for part in payload.split(';').filter(|part| !part.is_empty()) {
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        let value = sanitize_field(value);
        if value.is_empty() {
            continue;
        }
        match key {
            "start" => start_id = Some(value),
            "end" => end_id = Some(value),
            "type" => kind = value,
            "user" => user = Some(value),
            "hostname" | "host" => host = Some(value),
            "container" => container = Some(value),
            _ => {}
        }
    }

    if let Some(id) = end_id {
        return Some(ContextCommand::End { id });
    }
    let id = start_id?;
    Some(ContextCommand::Start(ExecutionContextEntry {
        id,
        kind,
        user,
        host,
        container,
    }))
}

pub fn is_nested_remote(context: Option<&ExecutionContext>, local_host: Option<&str>) -> bool {
    let Some(context) = context else {
        return false;
    };
    context.entries.iter().any(|entry| {
        entry
            .container
            .as_deref()
            .is_some_and(|container| !container.is_empty())
            || entry.host.as_deref().is_some_and(|host| {
                !host.is_empty() && local_host.is_none_or(|local| !host.eq_ignore_ascii_case(local))
            })
            || matches!(
                entry.kind.to_ascii_lowercase().as_str(),
                "ssh" | "container" | "remote" | "vm"
            )
    })
}

pub fn format_execution_context(
    context: Option<&ExecutionContext>,
    directory: Option<&ReportedDirectory>,
    local_host: Option<&str>,
    max_chars: usize,
) -> Option<String> {
    let entries = context.map_or(&[][..], |ctx| ctx.entries.as_slice());
    if entries.is_empty() {
        return directory.map(|dir| format_reported_directory(dir, local_host, max_chars));
    }

    let mut labels = Vec::new();
    for entry in entries {
        let label = entry_label(entry, local_host);
        if !label.is_empty() && labels.last() != Some(&label) {
            labels.push(label);
        }
    }
    let chain = labels.join(" → ");
    let combined = match (chain.is_empty(), directory) {
        (false, Some(dir)) => {
            let dir_text = format_reported_directory(dir, local_host, max_chars / 2 + 8);
            format!("{chain} · {dir_text}")
        }
        (false, None) => chain,
        (true, Some(dir)) => format_reported_directory(dir, local_host, max_chars),
        (true, None) => return None,
    };
    Some(clip_text(&combined, max_chars))
}

fn entry_label(entry: &ExecutionContextEntry, local_host: Option<&str>) -> String {
    if let Some(container) = entry.container.as_deref()
        && !container.is_empty()
    {
        return container.to_string();
    }
    if let Some(host) = entry.host.as_deref()
        && !host.is_empty()
        && local_host.is_none_or(|local| !host.eq_ignore_ascii_case(local))
    {
        return match entry.user.as_deref() {
            Some(user) if !user.is_empty() => format!("{user}@{host}"),
            _ => host.to_string(),
        };
    }
    if !entry.kind.is_empty() {
        return entry.kind.clone();
    }
    String::new()
}

fn sanitize_field(value: &str) -> String {
    let clean: String = value
        .chars()
        .filter(|ch| !ch.is_control() && *ch != '\0')
        .collect();
    let trimmed = clean.trim();
    if trimmed.len() <= MAX_FIELD_BYTES {
        return trimmed.to_string();
    }
    let mut end = MAX_FIELD_BYTES;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].to_string()
}

fn clip_text(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    if max_chars <= 1 {
        return "…".to_string();
    }
    let mut clipped: String = text.chars().take(max_chars - 1).collect();
    clipped.push('…');
    clipped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_osc3008_start_and_end_and_sanitizes_fields() {
        assert_eq!(
            parse_osc3008("3008;start=ctx1;type=container;container=dev\x07;hostname=prod"),
            Some(ContextCommand::Start(ExecutionContextEntry {
                id: "ctx1".into(),
                kind: "container".into(),
                user: None,
                host: Some("prod".into()),
                container: Some("dev".into()),
            }))
        );
        assert_eq!(
            parse_osc3008("3008;end=ctx1"),
            Some(ContextCommand::End { id: "ctx1".into() })
        );
        assert_eq!(parse_osc3008("3008;type=shell"), None);
    }

    #[test]
    fn formats_execution_context_chain_with_directory() {
        let ctx = ExecutionContext {
            entries: vec![
                ExecutionContextEntry {
                    id: "1".into(),
                    kind: "ssh".into(),
                    user: Some("deploy".into()),
                    host: Some("prod-box".into()),
                    container: None,
                },
                ExecutionContextEntry {
                    id: "2".into(),
                    kind: "container".into(),
                    user: None,
                    host: None,
                    container: Some("api".into()),
                },
            ],
        };
        let dir = ReportedDirectory {
            host: Some("prod-box".into()),
            path: "/srv/app".into(),
        };
        let formatted =
            format_execution_context(Some(&ctx), Some(&dir), Some("local-box"), 48).unwrap();
        assert_eq!(formatted, "deploy@prod-box → api · prod-box:/srv/app");
        assert!(is_nested_remote(Some(&ctx), Some("local-box")));
        assert!(!is_nested_remote(None, Some("local-box")));

        let local_only = ExecutionContext {
            entries: vec![ExecutionContextEntry {
                id: "1".into(),
                kind: "shell".into(),
                user: None,
                host: Some("local-box".into()),
                container: None,
            }],
        };
        assert!(!is_nested_remote(Some(&local_only), Some("local-box")));
    }
}
