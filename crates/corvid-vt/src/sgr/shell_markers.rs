const MAX_ANNOTATION_BYTES: usize = 128;

#[derive(Clone)]
pub(crate) enum ShellMarker {
    PromptStart { continuation: bool },
    PromptEnd,
    CommandStart,
    CommandEnd,
    Mark { label: Option<String> },
}

pub(crate) enum Osc633Action {
    Marker(ShellMarker),
    Directory(corvid_protocol::wire::ReportedDirectory),
}

impl ShellMarker {
    pub(in crate::sgr) fn from_osc(params: &[&[u8]]) -> Option<Self> {
        Some(match params {
            [b"1337", b"SetMark", ..] => Self::Mark { label: None },
            [b"1337", param, ..] if param.starts_with(b"AddAnnotation=") => {
                let raw = param.strip_prefix(b"AddAnnotation=").unwrap_or_default();
                Self::Mark {
                    label: sanitize_annotation(raw),
                }
            }
            _ => return None,
        })
    }
}

pub(crate) fn parse_osc633(rest: &[u8]) -> Option<Osc633Action> {
    let mut parts = rest.split(|&byte| byte == b';');
    match parts.next()? {
        b"A" => {
            let continuation = parts.any(|param| {
                param
                    .split(|&byte| byte == b':')
                    .any(|part| matches!(part, b"k=c" | b"k=s"))
            });
            Some(Osc633Action::Marker(ShellMarker::PromptStart {
                continuation,
            }))
        }
        b"B" => Some(Osc633Action::Marker(ShellMarker::PromptEnd)),
        b"C" => Some(Osc633Action::Marker(ShellMarker::CommandStart)),
        b"D" => Some(Osc633Action::Marker(ShellMarker::CommandEnd)),
        b"P" => {
            let raw = parts.next()?.strip_prefix(b"Cwd=")?;
            let value = std::str::from_utf8(raw).ok()?;
            corvid_protocol::reported_directory::parse_osc7_or_pwd(value)
                .map(Osc633Action::Directory)
        }
        _ => None,
    }
}

fn sanitize_annotation(raw: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(raw).ok()?.trim();
    if text.is_empty() || text.chars().any(char::is_control) {
        return None;
    }
    let mut end = text.len().min(MAX_ANNOTATION_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let clipped = text[..end].trim();
    (!clipped.is_empty()).then(|| clipped.to_owned())
}
