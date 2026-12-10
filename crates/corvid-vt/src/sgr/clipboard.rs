use base64::{Engine, engine::general_purpose::STANDARD};
use corvid_protocol::{CLIPBOARD_WRITE_MAX_BYTES, valid_clipboard_text};

use super::framer::OscFramer;

const ENCODED_MAX: usize = CLIPBOARD_WRITE_MAX_BYTES.div_ceil(3) * 4;
const SEQUENCE_LIMIT: usize = ENCODED_MAX + b"\x1b]52;c;\x1b\\".len();

pub(super) struct Clipboard {
    framer: OscFramer<String>,
    latest: Option<String>,
}

impl Default for Clipboard {
    fn default() -> Self {
        Self {
            framer: OscFramer::with_limit(SEQUENCE_LIMIT),
            latest: None,
        }
    }
}

impl Clipboard {
    pub(super) fn advance(&mut self, bytes: &[u8], dispatched: bool) {
        let (prefix, suffix) = self.framer.advance(bytes, dispatched, decode_clipboard);
        if let Some(text) = prefix {
            self.latest = Some(text);
        }
        if let Some(text) = suffix {
            self.latest = Some(text);
        }
    }

    pub(super) fn take(&mut self) -> Option<String> {
        self.latest.take()
    }
}

fn decode_clipboard(body: &[u8]) -> Option<String> {
    let payload = body.strip_prefix(b"52;")?;
    let encoded = payload
        .strip_prefix(b"c;")
        .or_else(|| payload.strip_prefix(b";"))?;
    if encoded.is_empty() || encoded.len() > ENCODED_MAX {
        return None;
    }
    let text = String::from_utf8(STANDARD.decode(encoded).ok()?).ok()?;
    valid_clipboard_text(&text).then_some(text)
}
