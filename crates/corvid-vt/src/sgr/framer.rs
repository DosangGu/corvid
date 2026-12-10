use std::collections::VecDeque;

pub(super) const DEFAULT_FRAME_LIMIT: usize = 4096;

pub(super) struct OscFramer<T> {
    tail: VecDeque<u8>,
    awaiting_st: Option<T>,
    limit: usize,
}

impl<T> Default for OscFramer<T> {
    fn default() -> Self {
        Self::with_limit(DEFAULT_FRAME_LIMIT)
    }
}

impl<T> OscFramer<T> {
    pub(super) fn with_limit(limit: usize) -> Self {
        Self {
            tail: VecDeque::new(),
            awaiting_st: None,
            limit,
        }
    }

    pub(super) fn reset(&mut self) {
        self.awaiting_st = None;
        self.tail.clear();
    }

    pub(super) fn advance(
        &mut self,
        bytes: &[u8],
        osc_dispatched: bool,
        parse: impl FnOnce(&[u8]) -> Option<T>,
    ) -> (Option<T>, Option<T>) {
        if bytes.is_empty() {
            return (None, None);
        }
        let prefix = self
            .awaiting_st
            .take()
            .filter(|_| bytes.first() == Some(&b'\\'));

        let tail_slice = &bytes[bytes.len().saturating_sub(self.limit)..];
        let excess = (self.tail.len() + tail_slice.len()).saturating_sub(self.limit);
        self.tail.drain(..excess);
        self.tail.extend(tail_slice);

        let mut suffix = None;
        if osc_dispatched
            && let Some((&terminator, rest)) = self.tail.make_contiguous().split_last()
            && let Some(complete) = match terminator {
                b'\x07' => Some(true),
                b'\x1b' => Some(false),
                _ => None,
            }
            && let Some(start) = rest.iter().rposition(|byte| *byte == b'\x1b')
            && let Some(body) = rest[start..].strip_prefix(b"\x1b]")
        {
            let overhead = if complete { 3 } else { 4 };
            if body.len() + overhead <= self.limit
                && let Some(command) = parse(body)
            {
                if complete {
                    suffix = Some(command);
                } else {
                    self.awaiting_st = Some(command);
                }
            }
        }
        (prefix, suffix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_utf8(body: &[u8]) -> Option<String> {
        std::str::from_utf8(body).ok().map(str::to_owned)
    }

    #[test]
    fn handles_bel_and_split_st_across_chunk_boundaries() {
        let mut framer = OscFramer::default();
        assert_eq!(
            framer.advance(b"\x1b]99;hi\x07", true, parse_utf8),
            (None, Some("99;hi".into()))
        );

        // Split right before '\' of ESC \
        assert_eq!(
            framer.advance(b"\x1b]99;split\x1b", true, parse_utf8),
            (None, None)
        );
        assert_eq!(
            framer.advance(b"\\", false, parse_utf8),
            (Some("99;split".into()), None)
        );

        // False ESC followed by non-'\' discards pending command
        assert_eq!(
            framer.advance(b"\x1b]99;drop\x1b", true, parse_utf8),
            (None, None)
        );
        assert_eq!(framer.advance(b"X", false, parse_utf8), (None, None));
    }

    #[test]
    fn enforces_frame_limit_and_reset_clears_pending_st() {
        let mut framer = OscFramer::with_limit(16);
        // 13-byte body + 4-byte ST framing = 17 > 16
        assert_eq!(
            framer.advance(b"\x1b]1234567890123\x1b", true, parse_utf8),
            (None, None)
        );
        // 12-byte body + 4-byte ST framing = 16 <= 16
        assert_eq!(
            framer.advance(b"\x1b]123456789012\x1b", true, parse_utf8),
            (None, None)
        );
        framer.reset();
        assert_eq!(framer.advance(b"\\", false, parse_utf8), (None, None));
    }
}
