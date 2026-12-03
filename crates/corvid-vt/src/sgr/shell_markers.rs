const MAX_ANNOTATION_BYTES: usize = 128;

#[derive(Clone)]
pub(crate) enum ShellMarker {
    PromptStart { continuation: bool },
    PromptEnd,
    CommandStart,
    CommandEnd,
    Mark { label: Option<String> },
    Reset,
}

impl ShellMarker {
    pub(in crate::sgr) fn from_osc(params: &[&[u8]]) -> Option<Self> {
        Some(match params {
            [b"133" | b"633", b"A", rest @ ..] => Self::PromptStart {
                continuation: is_continuation_prompt(rest),
            },
            [b"133" | b"633", b"B", ..] => Self::PromptEnd,
            [b"133" | b"633", b"C", ..] => Self::CommandStart,
            [b"133" | b"633", b"D", ..] => Self::CommandEnd,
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

pub(in crate::sgr) fn cwd_from_osc(
    params: &[&[u8]],
) -> Option<corvid_protocol::wire::ReportedDirectory> {
    let [b"633", b"P", prop, ..] = params else {
        return None;
    };
    let raw = prop.strip_prefix(b"Cwd=")?;
    let value = std::str::from_utf8(raw).ok()?;
    corvid_protocol::reported_directory::parse_osc7_or_pwd(value)
}

fn is_continuation_prompt(rest: &[&[u8]]) -> bool {
    rest.iter().any(|param| {
        param
            .split(|&byte| byte == b':')
            .any(|part| matches!(part, b"k=c" | b"k=s"))
    })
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
