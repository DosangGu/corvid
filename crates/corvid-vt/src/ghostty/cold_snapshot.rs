//! Cold scrollback snapshot (`GHOSTSNP`) export filtering and restore sanitization.
//!
//! Strips optional Kitty graphics records (`TAG_KITTY_IMAGE_*`) unless opted in,
//! emits `COLD_RESTORE_SANITIZE_SEQ` to clear sticky terminal modes without
//! erasing primary scrollback, and appends the restored-scrollback divider line.

use std::io::{self, Write};

use anyhow::Result;
use corvid_core::Viewport;
use corvid_ghostty_vt::screen::CellContentTag;
use corvid_ghostty_vt::terminal::{Point, PointCoordinate, Terminal};
use unicode_width::UnicodeWidthChar;

const GHOSTSNP_ENVELOPE_LEN: usize = 10;
const GHOSTSNP_MAGIC: &[u8; 8] = b"GHOSTSNP";
const GHOSTSNP_VERSION_V1: u16 = 1;
const GHOSTSNP_RECORD_HEADER_LEN: usize = 10;

/// Optional Kitty graphics records defined in `libghostty-vt`'s snapshot v1 format.
const TAG_KITTY_IMAGE_STORAGE: u16 = 8;
const TAG_KITTY_IMAGE_PAYLOAD: u16 = 9;
const TAG_KITTY_IMAGE_PAGE_PLACEMENTS: u16 = 10;

/// Escapes, soft-resets, and clears sticky modes on a cold-restored terminal
/// without erasing primary scrollback history.
pub(super) const COLD_RESTORE_SANITIZE_SEQ: &[u8] = concat!(
    "\x18",        // CAN: abort any unfinished CSI/OSC/DCS/APC/UTF-8 sequence to ground
    "\x1b[?1049l", // Exit alternate screen buffer (xterm 1049)
    "\x1b[?1047l", // Exit alternate screen buffer (xterm 1047)
    "\x1b[?47l",   // Exit legacy alternate screen buffer
    "\x1b[!p", // DECSTR soft reset (keeps primary scrollback, resets SGR/margins/origin/palette)
    "\x1b]104\x1b\\\x1b]110\x1b\\\x1b]111\x1b\\\x1b]112\x1b\\", // Reset dynamic OSC 4/10/11/12 colors
    "\x1b[?2026l",                                              // Disable synchronized output hold
    "\x1b[?1000l",                                              // Disable normal mouse tracking
    "\x1b[?1002l", // Disable button-event mouse tracking
    "\x1b[?1003l", // Disable any-event mouse tracking
    "\x1b[?1004l", // Disable focus-in/out reporting
    "\x1b[?1006l", // Disable SGR mouse coordinates
    "\x1b[?1015l", // Disable urxvt mouse coordinates
    "\x1b[?2004l", // Disable bracketed paste
    "\x1b[?1l",    // Reset DECCKM cursor keys to normal mode
    "\x1b[=0u",    // Reset progressive Kitty keyboard mode flags
    "\x1b[<99u",   // Pop any stacked Kitty keyboard mode entries
    "\x1b[?2048l", // Disable in-band resize notifications
    "\x1b[?2031l", // Disable color-scheme report mode
    "\x1b[?25h",   // Ensure text cursor is visible (DECTCEM)
    "\x1b[0m",     // Reset SGR attributes
)
.as_bytes();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColdSnapshotExport {
    pub uncompressed_bytes: u64,
    pub cols: u16,
    pub rows: u16,
    pub includes_kitty_images: bool,
}

pub(super) struct CountingWriter<W> {
    inner: W,
    written: u64,
}

impl<W> CountingWriter<W> {
    pub(super) fn new(inner: W) -> Self {
        Self { inner, written: 0 }
    }

    pub(super) fn written_bytes(&self) -> u64 {
        self.written
    }
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.written += u64::try_from(written).unwrap_or(u64::MAX);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[derive(Clone, Copy)]
enum StripState {
    Envelope { len: usize },
    RecordHeader { len: usize },
    CopyPayload { remaining: u64 },
    SkipPayload { remaining: u64 },
    Passthrough,
}

/// Filters optional Kitty graphics records out of a streaming `GHOSTSNP` v1 snapshot.
pub(super) struct KittyStripWriter<W> {
    inner: W,
    state: StripState,
    buf: [u8; GHOSTSNP_RECORD_HEADER_LEN],
    written_bytes: u64,
    dropped_kitty_records: u64,
}

impl<W> KittyStripWriter<W> {
    pub(super) fn new(inner: W) -> Self {
        Self {
            inner,
            state: StripState::Envelope { len: 0 },
            buf: [0; GHOSTSNP_RECORD_HEADER_LEN],
            written_bytes: 0,
            dropped_kitty_records: 0,
        }
    }

    pub(super) fn written_bytes(&self) -> u64 {
        self.written_bytes
    }

    #[cfg(test)]
    pub(super) fn dropped_kitty_records(&self) -> u64 {
        self.dropped_kitty_records
    }

    fn fill_fixed(&mut self, len: &mut usize, target_len: usize, input: &mut &[u8]) -> bool {
        let take = (*input).len().min(target_len - *len);
        self.buf[*len..*len + take].copy_from_slice(&input[..take]);
        *len += take;
        *input = &input[take..];
        *len == target_len
    }
}

impl<W: Write> Write for KittyStripWriter<W> {
    fn write(&mut self, mut buf: &[u8]) -> io::Result<usize> {
        let total = buf.len();
        while !buf.is_empty() {
            match self.state {
                StripState::Envelope { mut len } => {
                    let complete = self.fill_fixed(&mut len, GHOSTSNP_ENVELOPE_LEN, &mut buf);
                    if !complete {
                        self.state = StripState::Envelope { len };
                        break;
                    }
                    let env = self.buf;
                    self.inner.write_all(&env)?;
                    self.written_bytes += GHOSTSNP_ENVELOPE_LEN as u64;
                    let is_v1 = &env[..GHOSTSNP_MAGIC.len()] == GHOSTSNP_MAGIC
                        && u16::from_le_bytes([env[8], env[9]]) == GHOSTSNP_VERSION_V1;
                    self.state = if is_v1 {
                        StripState::RecordHeader { len: 0 }
                    } else {
                        StripState::Passthrough
                    };
                }
                StripState::RecordHeader { mut len } => {
                    let complete = self.fill_fixed(&mut len, GHOSTSNP_RECORD_HEADER_LEN, &mut buf);
                    if !complete {
                        self.state = StripState::RecordHeader { len };
                        break;
                    }
                    let header = self.buf;
                    let tag = u16::from_le_bytes([header[0], header[1]]);
                    let payload_len = u64::from(u32::from_le_bytes([
                        header[2], header[3], header[4], header[5],
                    ]));
                    if matches!(
                        tag,
                        TAG_KITTY_IMAGE_STORAGE
                            | TAG_KITTY_IMAGE_PAYLOAD
                            | TAG_KITTY_IMAGE_PAGE_PLACEMENTS
                    ) {
                        self.dropped_kitty_records += 1;
                        self.state = if payload_len == 0 {
                            StripState::RecordHeader { len: 0 }
                        } else {
                            StripState::SkipPayload {
                                remaining: payload_len,
                            }
                        };
                    } else {
                        self.inner.write_all(&header)?;
                        self.written_bytes += GHOSTSNP_RECORD_HEADER_LEN as u64;
                        self.state = if payload_len == 0 {
                            StripState::RecordHeader { len: 0 }
                        } else {
                            StripState::CopyPayload {
                                remaining: payload_len,
                            }
                        };
                    }
                }
                StripState::CopyPayload { remaining } => {
                    let take =
                        usize::try_from(remaining.min(buf.len() as u64)).unwrap_or(buf.len());
                    self.inner.write_all(&buf[..take])?;
                    self.written_bytes += take as u64;
                    buf = &buf[take..];
                    let left = remaining - take as u64;
                    self.state = if left == 0 {
                        StripState::RecordHeader { len: 0 }
                    } else {
                        StripState::CopyPayload { remaining: left }
                    };
                }
                StripState::SkipPayload { remaining } => {
                    let take =
                        usize::try_from(remaining.min(buf.len() as u64)).unwrap_or(buf.len());
                    buf = &buf[take..];
                    let left = remaining - take as u64;
                    self.state = if left == 0 {
                        StripState::RecordHeader { len: 0 }
                    } else {
                        StripState::SkipPayload { remaining: left }
                    };
                }
                StripState::Passthrough => {
                    self.inner.write_all(buf)?;
                    self.written_bytes += buf.len() as u64;
                    break;
                }
            }
        }
        Ok(total)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

pub(super) fn append_restored_divider(
    terminal: &mut Terminal,
    viewport: Viewport,
    saved_label: Option<&str>,
) -> Result<()> {
    let scrollback_rows = terminal.scrollback_rows()?;
    let last_non_empty = last_non_empty_active_row(terminal, viewport)?;
    if scrollback_rows == 0 && last_non_empty.is_none() {
        return Ok(());
    }

    let mut seq = String::new();
    match last_non_empty {
        Some(row) => {
            let row_1based = row + 1;
            let _ = std::fmt::Write::write_fmt(&mut seq, format_args!("\x1b[{row_1based};1H\r\n"));
        }
        None => {
            seq.push_str("\x1b[1;1H");
        }
    }

    let divider = format_restored_divider(viewport.cols.get(), saved_label);
    let _ = std::fmt::Write::write_fmt(&mut seq, format_args!("\x1b[0;2;3m{divider}\x1b[0m\r\n"));
    terminal.vt_write(seq.as_bytes());
    let _ = terminal.events().count();
    Ok(())
}

fn last_non_empty_active_row(terminal: &Terminal, viewport: Viewport) -> Result<Option<u32>> {
    for y in (0..u32::from(viewport.rows.get())).rev() {
        for x in 0..viewport.cols.get() {
            let cell = terminal
                .grid_ref(Point::Active(PointCoordinate { x, y }))?
                .cell()?;
            let content_tag = cell.content_tag()?;
            if cell.codepoint()? != 0
                || cell.has_styling()?
                || cell.has_hyperlink()?
                || matches!(
                    content_tag,
                    CellContentTag::BgColorRgb | CellContentTag::BgColorPalette
                )
            {
                return Ok(Some(y));
            }
        }
    }
    Ok(None)
}

pub(super) fn format_restored_divider(cols: u16, saved_label: Option<&str>) -> String {
    // Keep at least one column of margin when possible to avoid pending-wrap quirks.
    let max_cols = usize::from(if cols > 1 { cols - 1 } else { cols });
    let label = saved_label
        .map(corvid_core::layout::clean_title)
        .filter(|value| !value.is_empty());

    let mut candidates = Vec::new();
    if let Some(label) = &label {
        candidates.push(format!(
            "─── Restored scrollback (saved {label} · ended) ───"
        ));
        candidates.push(format!("── Restored ({label}) ──"));
    } else {
        candidates.push("─── Restored scrollback (session ended) ───".to_owned());
    }
    candidates.push("── Restored history (ended) ──".to_owned());
    candidates.push("── Restored ──".to_owned());

    for candidate in &candidates {
        if display_width(candidate) <= max_cols {
            return candidate.clone();
        }
    }
    truncate_display_width(candidates.last().expect("non-empty candidates"), max_cols)
}

fn display_width(text: &str) -> usize {
    text.chars().filter_map(|ch| ch.width()).sum()
}

fn truncate_display_width(text: &str, max_cols: usize) -> String {
    let mut out = String::new();
    let mut width = 0;
    for ch in text.chars() {
        let ch_width = ch.width().unwrap_or(0);
        if width + ch_width > max_cols {
            break;
        }
        out.push(ch);
        width += ch_width;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kitty_strip_writer_removes_optional_kitty_records_across_arbitrary_chunks() {
        fn build_record(tag: u16, payload: &[u8]) -> Vec<u8> {
            let mut out = Vec::with_capacity(10 + payload.len());
            out.extend_from_slice(&tag.to_le_bytes());
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(&[0xaa, 0xbb, 0xcc, 0xdd]);
            out.extend_from_slice(payload);
            out
        }

        let mut blob = Vec::new();
        blob.extend_from_slice(GHOSTSNP_MAGIC);
        blob.extend_from_slice(&GHOSTSNP_VERSION_V1.to_le_bytes());
        blob.extend_from_slice(&build_record(1, b"term"));
        blob.extend_from_slice(&build_record(TAG_KITTY_IMAGE_STORAGE, b"secret-meta"));
        blob.extend_from_slice(&build_record(2, b"screen"));
        blob.extend_from_slice(&build_record(TAG_KITTY_IMAGE_PAYLOAD, b"secret-pixels-123"));
        blob.extend_from_slice(&build_record(TAG_KITTY_IMAGE_PAGE_PLACEMENTS, &[]));
        blob.extend_from_slice(&build_record(6, b"finish"));

        let mut expected = Vec::new();
        expected.extend_from_slice(GHOSTSNP_MAGIC);
        expected.extend_from_slice(&GHOSTSNP_VERSION_V1.to_le_bytes());
        expected.extend_from_slice(&build_record(1, b"term"));
        expected.extend_from_slice(&build_record(2, b"screen"));
        expected.extend_from_slice(&build_record(6, b"finish"));

        let mut out = Vec::new();
        let mut stripper = KittyStripWriter::new(&mut out);
        // Feed 1 byte at a time to exercise every header/payload boundary.
        for chunk in blob.chunks(1) {
            stripper.write_all(chunk).unwrap();
        }
        stripper.flush().unwrap();

        assert_eq!(stripper.dropped_kitty_records(), 3);
        assert_eq!(stripper.written_bytes(), out.len() as u64);
        assert_eq!(out, expected);
    }
}
