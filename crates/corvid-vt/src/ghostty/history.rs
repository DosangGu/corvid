use std::sync::Arc;

use corvid_protocol::ansi_screen::{Hyperlink, Style};
use corvid_protocol::wire::{HistoryHyperlink, HistoryStyle, TerminalHistory};
use corvid_protocol::{TERMINAL_HISTORY_MAX_BYTES, TERMINAL_HISTORY_MAX_ROWS};

use crate::is_bidi_control;

#[derive(Default)]
pub(super) struct HistoryLine {
    text: String,
    styles: Vec<HistoryStyle>,
    hyperlinks: Vec<HistoryHyperlink>,
}

pub(super) struct ColumnOffsets {
    pub(super) starts: Vec<usize>,
    pub(super) ends: Vec<usize>,
}

pub(super) struct HistoryLineBuilder {
    line: HistoryLine,
    style: Style,
    blanks: usize,
    active_link: Option<(usize, Arc<Hyperlink>)>,
    starts: Option<Vec<usize>>,
    ends: Option<Vec<usize>>,
    prev_start: usize,
    prev_end: usize,
}

impl HistoryLineBuilder {
    pub(super) fn new(columns: usize, track_columns: bool) -> Self {
        Self {
            line: HistoryLine::default(),
            style: Style::default(),
            blanks: 0,
            active_link: None,
            starts: track_columns.then(|| Vec::with_capacity(columns)),
            ends: track_columns.then(|| Vec::with_capacity(columns)),
            prev_start: 0,
            prev_end: 0,
        }
    }

    pub(super) fn push_continuation(&mut self) {
        if let (Some(starts), Some(ends)) = (&mut self.starts, &mut self.ends) {
            starts.push(self.prev_start);
            ends.push(self.prev_end);
        }
    }

    pub(super) fn push_plain_empty(&mut self) {
        if self.active_link.is_some() {
            self.line.finish_hyperlink(&mut self.active_link);
        }
        let col_start = self.line.text.len() + self.blanks;
        if self.style != Style::default() {
            self.flush_blanks();
            let mut sgr = String::new();
            Style::default().write_sgr(&mut sgr);
            self.line.change(sgr);
            self.style = Style::default();
        }
        self.blanks += 1;
        self.record_offsets(col_start);
    }

    pub(super) fn push_empty(&mut self, next_style: Style, next_link: Option<&Arc<Hyperlink>>) {
        let col_start = self.prepare_cell(next_style, next_link);
        if self.style == Style::default() && self.active_link.is_none() {
            self.blanks += 1;
        } else {
            self.line.text.push(' ');
        }
        self.record_offsets(col_start);
    }

    pub(super) fn push_char(
        &mut self,
        next_style: Style,
        next_link: Option<&Arc<Hyperlink>>,
        ch: char,
    ) {
        let col_start = self.prepare_cell(next_style, next_link);
        self.flush_blanks();
        if printable(ch) {
            self.line.text.push(ch);
        }
        self.record_offsets(col_start);
    }

    pub(super) fn push_chars(
        &mut self,
        next_style: Style,
        next_link: Option<&Arc<Hyperlink>>,
        chars: &[char],
    ) {
        if chars.is_empty() {
            self.push_empty(next_style, next_link);
            return;
        }
        let col_start = self.prepare_cell(next_style, next_link);
        self.flush_blanks();
        self.line
            .text
            .extend(chars.iter().copied().filter(|&ch| printable(ch)));
        self.record_offsets(col_start);
    }

    pub(super) fn finish(mut self, wrapped: bool) -> (HistoryLine, Option<ColumnOffsets>) {
        self.line.finish_hyperlink(&mut self.active_link);
        if wrapped && self.blanks > 0 {
            self.flush_blanks();
        }
        // A reset just beyond the last printable cell has no effect.
        if self
            .line
            .styles
            .last()
            .is_some_and(|s| s.offset as usize == self.line.text.len())
        {
            self.line.styles.pop();
        }
        let offsets = self.starts.zip(self.ends).map(|(mut starts, mut ends)| {
            let max_len = self.line.text.len();
            for offset in &mut starts {
                *offset = (*offset).min(max_len);
            }
            for offset in &mut ends {
                *offset = (*offset).min(max_len);
            }
            ColumnOffsets { starts, ends }
        });
        (self.line, offsets)
    }

    fn prepare_cell(&mut self, next_style: Style, next_link: Option<&Arc<Hyperlink>>) -> usize {
        if next_link.map(Arc::as_ref) != self.active_link.as_ref().map(|(_, link)| link.as_ref()) {
            self.line.finish_hyperlink(&mut self.active_link);
            if let Some(next_link) = next_link {
                self.flush_blanks();
                self.active_link = Some((self.line.text.len(), Arc::clone(next_link)));
            }
        }
        let col_start = self.line.text.len() + self.blanks;
        if next_style != self.style {
            // Empty cells with the previous style still belong before the change.
            self.flush_blanks();
            let mut sgr = String::new();
            next_style.write_sgr(&mut sgr);
            self.line.change(sgr);
            self.style = next_style;
        }
        col_start
    }

    fn flush_blanks(&mut self) {
        if self.blanks > 0 {
            self.line.text.extend(std::iter::repeat_n(' ', self.blanks));
            self.blanks = 0;
        }
    }

    fn record_offsets(&mut self, col_start: usize) {
        let col_end = self.line.text.len() + self.blanks;
        if let (Some(starts), Some(ends)) = (&mut self.starts, &mut self.ends) {
            starts.push(col_start);
            ends.push(col_end);
            self.prev_start = col_start;
            self.prev_end = col_end;
        }
    }
}

impl HistoryLine {
    fn change(&mut self, sgr: String) {
        self.styles.push(HistoryStyle {
            row: 0,
            offset: self.text.len() as u32,
            sgr,
        });
    }

    fn finish_hyperlink(&mut self, active: &mut Option<(usize, Arc<Hyperlink>)>) {
        if let Some((start, link)) = active.take() {
            let end = self.text.len();
            if end > start {
                self.hyperlinks.push(HistoryHyperlink {
                    row: 0,
                    start_offset: start as u32,
                    end_offset: end as u32,
                    uri: link.uri.clone(),
                    id: link.id.clone(),
                });
            }
        }
    }
}

fn printable(ch: char) -> bool {
    !ch.is_control() && !is_bidi_control(ch)
}

pub(super) struct HistoryBuilder {
    columns: u16,
    lines: Vec<(HistoryLine, bool)>,
    bytes: usize,
    truncated: bool,
}

impl HistoryBuilder {
    pub(super) fn new(columns: u16, reserved_bytes: usize) -> Self {
        Self {
            columns,
            lines: Vec::new(),
            bytes: 16 + reserved_bytes,
            truncated: false,
        }
    }

    /// Collects newest lines first so the same wire budget covers both text and attributes.
    pub(super) fn push(&mut self, line: HistoryLine, wrapped: bool) -> bool {
        let size = line.text.len()
            + 8
            + usize::from(wrapped) * 4
            + line.styles.iter().map(|s| s.sgr.len() + 20).sum::<usize>()
            + line
                .hyperlinks
                .iter()
                .map(|l| 24 + l.uri.len() + l.id.as_deref().map_or(0, str::len))
                .sum::<usize>();
        if self.lines.len() == TERMINAL_HISTORY_MAX_ROWS
            || self.bytes + size > TERMINAL_HISTORY_MAX_BYTES
        {
            self.truncated = true;
            return false;
        }
        self.bytes += size;
        self.lines.push((line, wrapped));
        true
    }

    pub(super) fn finish(self) -> (TerminalHistory, usize) {
        let count = self.lines.len();
        let mut result = TerminalHistory {
            columns: self.columns.into(),
            truncated: self.truncated,
            ..Default::default()
        };
        for (row, (line, wrapped)) in self.lines.into_iter().rev().enumerate() {
            result.lines.push(line.text);
            if wrapped {
                result.wrapped_rows.push(row as u32);
            }
            result
                .styles
                .extend(line.styles.into_iter().map(|mut change| {
                    change.row = row as u32;
                    change
                }));
            result
                .hyperlinks
                .extend(line.hyperlinks.into_iter().map(|mut link| {
                    link.row = row as u32;
                    link
                }));
        }
        (result, count)
    }
}
