use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone, Copy)]
pub enum InputFilter {
    NoControl,
    CleanTitle,
    SshAlias,
}

impl InputFilter {
    pub fn allows(self, ch: char) -> bool {
        match self {
            Self::NoControl => !ch.is_control(),
            Self::CleanTitle => !corvid_core::layout::is_unsafe_display_char(ch),
            Self::SshAlias => {
                ch.is_ascii() && (ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
            }
        }
    }
}

pub struct TextBuffer {
    value: String,
    anchor: usize,
    cursor: usize,
    marked: Option<Range<usize>>,
    max_bytes: usize,
    filter: InputFilter,
    trim_on_paste: bool,
}

impl TextBuffer {
    pub fn new(max_bytes: usize, filter: InputFilter, trim_on_paste: bool) -> Self {
        Self {
            value: String::new(),
            anchor: 0,
            cursor: 0,
            marked: None,
            max_bytes,
            filter,
            trim_on_paste,
        }
    }

    pub fn text(&self) -> &str {
        &self.value
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn selection(&self) -> Range<usize> {
        self.anchor.min(self.cursor)..self.anchor.max(self.cursor)
    }

    pub fn marked_range(&self) -> Option<Range<usize>> {
        self.marked.clone()
    }

    pub fn is_composing(&self) -> bool {
        self.marked.is_some()
    }

    pub fn set_text(&mut self, raw: impl Into<String>) {
        let mut sanitized = self.sanitize(&raw.into(), false);
        truncate_utf8_to_bytes(&mut sanitized, self.max_bytes);
        self.value = sanitized;
        self.marked = None;
        self.anchor = self.value.len();
        self.cursor = self.value.len();
    }

    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.cursor = self.value.len();
    }

    pub fn move_left(&mut self, extend: bool) {
        if !extend && self.anchor != self.cursor {
            let start = self.selection().start;
            self.anchor = start;
            self.cursor = start;
            return;
        }
        let prev = self.prev_grapheme(self.cursor);
        self.cursor = prev;
        if !extend {
            self.anchor = prev;
        }
    }

    pub fn move_right(&mut self, extend: bool) {
        if !extend && self.anchor != self.cursor {
            let end = self.selection().end;
            self.anchor = end;
            self.cursor = end;
            return;
        }
        let next = self.next_grapheme(self.cursor);
        self.cursor = next;
        if !extend {
            self.anchor = next;
        }
    }

    pub fn move_home(&mut self, extend: bool) {
        self.cursor = 0;
        if !extend {
            self.anchor = 0;
        }
    }

    pub fn move_end(&mut self, extend: bool) {
        self.cursor = self.value.len();
        if !extend {
            self.anchor = self.value.len();
        }
    }

    pub fn move_to(&mut self, byte_offset: usize, extend: bool) {
        let clamped = self.clamp_boundary(byte_offset);
        self.cursor = clamped;
        if !extend {
            self.anchor = clamped;
        }
    }

    pub fn backspace(&mut self) -> bool {
        self.marked = None;
        if self.anchor != self.cursor {
            let range = self.selection();
            self.replace_byte_range(range, "");
            return true;
        }
        if self.cursor == 0 {
            return false;
        }
        let prev = self.prev_grapheme(self.cursor);
        let cursor = self.cursor;
        self.replace_byte_range(prev..cursor, "");
        true
    }

    pub fn delete(&mut self) -> bool {
        self.marked = None;
        if self.anchor != self.cursor {
            let range = self.selection();
            self.replace_byte_range(range, "");
            return true;
        }
        if self.cursor >= self.value.len() {
            return false;
        }
        let next = self.next_grapheme(self.cursor);
        let cursor = self.cursor;
        self.replace_byte_range(cursor..next, "");
        true
    }

    pub fn copy_selection(&self) -> Option<String> {
        let range = self.selection();
        (!range.is_empty()).then(|| self.value[range].to_owned())
    }

    pub fn cut_selection(&mut self) -> Option<String> {
        let selected = self.copy_selection()?;
        self.marked = None;
        let range = self.selection();
        self.replace_byte_range(range, "");
        Some(selected)
    }

    pub fn paste(&mut self, raw: &str) -> bool {
        let clean = self.sanitize(raw, self.trim_on_paste);
        if !raw.is_empty() && clean.is_empty() && self.marked.is_none() {
            return false;
        }
        if clean.is_empty() && self.selection().is_empty() && self.marked.is_none() {
            return false;
        }
        let before = self.value.clone();
        let before_anchor = self.anchor;
        let before_cursor = self.cursor;
        let marked = self.marked.take();
        let was_marked = marked.is_some();
        let range = marked.unwrap_or_else(|| self.selection());
        self.replace_byte_range(range, &clean);
        was_marked
            || self.value != before
            || self.anchor != before_anchor
            || self.cursor != before_cursor
    }

    pub fn selected_text_range(&self) -> (Range<usize>, bool) {
        let range = self.range_to_utf16(&self.selection());
        (range, self.cursor < self.anchor)
    }

    pub fn marked_text_range(&self) -> Option<Range<usize>> {
        self.marked.as_ref().map(|range| self.range_to_utf16(range))
    }

    pub fn unmark_text(&mut self) -> bool {
        self.marked.take().is_some()
    }

    pub fn text_for_range(&self, range_utf16: Range<usize>) -> (String, Range<usize>) {
        let range = self.range_from_utf16(&range_utf16);
        let actual_utf16 = self.range_to_utf16(&range);
        (self.value[range].to_owned(), actual_utf16)
    }

    pub fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
    ) -> bool {
        let clean = self.sanitize(new_text, false);
        if !new_text.is_empty()
            && clean.is_empty()
            && range_utf16.is_none()
            && self.marked.is_none()
        {
            return false;
        }
        let was_marked = self.marked.is_some();
        let range = range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .or_else(|| self.marked.take())
            .unwrap_or_else(|| self.selection());
        self.marked = None;
        self.replace_byte_range(range, &clean) || was_marked
    }

    pub fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
    ) -> bool {
        let clean = self.sanitize(new_text, false);
        if !new_text.is_empty()
            && clean.is_empty()
            && range_utf16.is_none()
            && self.marked.is_none()
        {
            return false;
        }
        let before_value = self.value.clone();
        let before_marked = self.marked.clone();
        let before_anchor = self.anchor;
        let before_cursor = self.cursor;
        let range = range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .or_else(|| self.marked.take())
            .unwrap_or_else(|| self.selection());
        let start = self.clamp_boundary(range.start);
        let inserted = self.insert_clamped(range, &clean);
        if inserted.is_empty() {
            self.marked = None;
            self.anchor = start;
            self.cursor = start;
        } else {
            let end = start + inserted.len();
            self.marked = Some(start..end);
            if let Some(sel) = new_selected_range_utf16 {
                let start_utf16 = self.offset_to_utf16(start);
                let sel_start =
                    self.offset_from_utf16(start_utf16.saturating_add(sel.start.min(sel.end)));
                let sel_end =
                    self.offset_from_utf16(start_utf16.saturating_add(sel.start.max(sel.end)));
                self.anchor = sel_start.clamp(start, end);
                self.cursor = sel_end.clamp(start, end);
            } else {
                self.anchor = end;
                self.cursor = end;
            }
        }
        self.value != before_value
            || self.marked != before_marked
            || self.anchor != before_anchor
            || self.cursor != before_cursor
    }

    pub fn offset_to_utf16(&self, byte_offset: usize) -> usize {
        let clamped = self.clamp_boundary(byte_offset);
        self.value[..clamped].chars().map(char::len_utf16).sum()
    }

    pub fn offset_from_utf16(&self, utf16_offset: usize) -> usize {
        let mut utf16 = 0;
        for (idx, ch) in self.value.char_indices() {
            if utf16 >= utf16_offset {
                return idx;
            }
            utf16 += ch.len_utf16();
        }
        self.value.len()
    }

    pub fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        let start = self.offset_to_utf16(range.start);
        let end = self.offset_to_utf16(range.end);
        start.min(end)..start.max(end)
    }

    pub fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        let lo = range_utf16.start.min(range_utf16.end);
        let hi = range_utf16.start.max(range_utf16.end);
        self.offset_from_utf16(lo)..self.offset_from_utf16(hi)
    }

    fn sanitize(&self, raw: &str, trim: bool) -> String {
        let filtered: String = raw.chars().filter(|ch| self.filter.allows(*ch)).collect();
        if trim {
            filtered.trim().to_owned()
        } else {
            filtered
        }
    }

    fn replace_byte_range(&mut self, range: Range<usize>, replacement: &str) -> bool {
        let start = self.clamp_boundary(range.start);
        let end = self.clamp_boundary(range.end.max(start));
        let before = self.value.clone();
        let inserted = self.insert_clamped(start..end, replacement);
        let next_pos = start + inserted.len();
        self.anchor = next_pos;
        self.cursor = next_pos;
        self.value != before
    }

    fn insert_clamped<'a>(&mut self, range: Range<usize>, replacement: &'a str) -> &'a str {
        let start = self.clamp_boundary(range.start);
        let end = self.clamp_boundary(range.end.max(start));
        let remaining = self
            .max_bytes
            .saturating_sub(self.value.len() - (end - start));
        let clipped = clip_utf8_prefix(replacement, remaining);
        self.value.replace_range(start..end, clipped);
        clipped
    }

    fn clamp_boundary(&self, offset: usize) -> usize {
        let mut clamped = offset.min(self.value.len());
        while clamped > 0 && !self.value.is_char_boundary(clamped) {
            clamped -= 1;
        }
        clamped
    }

    fn prev_grapheme(&self, offset: usize) -> usize {
        let clamped = self.clamp_boundary(offset);
        self.value[..clamped]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(idx, _)| idx)
    }

    fn next_grapheme(&self, offset: usize) -> usize {
        let clamped = self.clamp_boundary(offset);
        self.value[clamped..]
            .grapheme_indices(true)
            .nth(1)
            .map_or(self.value.len(), |(idx, _)| clamped + idx)
    }
}

fn clip_utf8_prefix(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn truncate_utf8_to_bytes(text: &mut String, max_bytes: usize) {
    if text.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::reversed_empty_ranges)]
    fn utf16_surrogate_pairs_and_reversed_ranges_are_safe() {
        let mut buf = TextBuffer::new(128, InputFilter::NoControl, false);
        buf.set_text("a😀b");
        assert_eq!(buf.text().encode_utf16().count(), 4);
        assert_eq!(buf.offset_to_utf16(1), 1);
        assert_eq!(buf.offset_to_utf16(5), 3);
        // Reversed UTF-16 range covering the emoji (1..3)
        let (slice, actual) = buf.text_for_range(3..1);
        assert_eq!(slice, "😀");
        assert_eq!(actual, 1..3);

        buf.replace_text_in_range(Some(3..1), "한");
        assert_eq!(buf.text(), "a한b");
    }

    #[test]
    fn hangul_ime_mark_replace_and_unmark_workflow() {
        let mut buf = TextBuffer::new(128, InputFilter::NoControl, false);
        buf.replace_and_mark_text_in_range(None, "ㅎ", None);
        assert!(buf.is_composing());
        assert_eq!(buf.marked_text_range(), Some(0..1));

        buf.replace_and_mark_text_in_range(None, "하", None);
        assert_eq!(buf.text(), "하");
        assert_eq!(buf.marked_text_range(), Some(0..1));

        assert!(buf.unmark_text());
        assert!(!buf.is_composing());
        assert_eq!(buf.text(), "하");
    }

    #[test]
    fn max_bytes_and_filters_enforce_utf8_boundaries() {
        let mut alias = TextBuffer::new(5, InputFilter::SshAlias, true);
        assert!(alias.paste("  host-1.local\n "));
        assert_eq!(alias.text(), "host-");

        let mut title = TextBuffer::new(64, InputFilter::CleanTitle, false);
        title.replace_text_in_range(None, "dev\x1b\u{202e}box\n");
        assert_eq!(title.text(), "devbox");
    }

    #[test]
    fn grapheme_navigation_selection_copy_cut_and_delete() {
        let mut buf = TextBuffer::new(64, InputFilter::NoControl, false);
        buf.set_text("e\u{301}x"); // combining accent grapheme + 'x'
        buf.move_home(false);
        buf.move_right(true);
        assert_eq!(buf.copy_selection().as_deref(), Some("e\u{301}"));
        assert_eq!(buf.cut_selection().as_deref(), Some("e\u{301}"));
        assert_eq!(buf.text(), "x");
        assert!(buf.delete());
        assert_eq!(buf.text(), "");
    }

    #[test]
    fn filtered_input_preserves_selection_and_noop_returns_false() {
        let mut alias = TextBuffer::new(64, InputFilter::SshAlias, true);
        alias.set_text("prod");
        alias.select_all();
        assert!(!alias.replace_text_in_range(None, "한글"));
        assert!(!alias.paste("   "));
        assert!(!alias.replace_and_mark_text_in_range(None, " ", None));
        assert_eq!(alias.text(), "prod");
        assert_eq!(alias.selection(), 0..4);
    }

    #[test]
    fn edits_clear_marked_range_and_saturate_large_utf16_selection() {
        let mut buf = TextBuffer::new(64, InputFilter::NoControl, false);
        assert!(buf.replace_and_mark_text_in_range(None, "가나다", Some(0..usize::MAX)));
        assert!(buf.is_composing());
        assert_eq!(buf.selection(), 0..buf.text().len());
        assert!(buf.backspace());
        assert!(!buf.is_composing());
        assert_eq!(buf.text(), "");

        assert!(buf.replace_and_mark_text_in_range(None, "abc", None));
        assert!(buf.is_composing());
        buf.move_home(false);
        assert!(buf.delete());
        assert!(!buf.is_composing());
    }
}
