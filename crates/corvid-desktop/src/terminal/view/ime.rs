use std::ops::Range;

use corvid_protocol::ansi_screen::Screen;
use gpui::{App, Bounds, InputHandler, Pixels, Point, UTF16Selection, WeakEntity, Window};

use super::{LeaderTextHandler, TerminalView};
use crate::config::shortcuts;

impl TerminalView {
    pub(crate) fn has_marked_text(&self) -> bool {
        !self.marked.is_empty()
    }

    pub(crate) fn commit_marked(&mut self) {
        if self.marked.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.marked);
        if self.leader_active || self.explicit_history_browse() {
            return;
        }
        self.selection = None;
        if let Some(history) = &mut self.history {
            history.edit_query(Some(&text));
        } else {
            self.session.send_terminal_input(
                &self.pane,
                text.as_bytes().to_vec(),
                text.len() > 8192,
            );
        }
    }
}

// X11 can retain the platform input handler while closing its window asynchronously.
// The terminal view belongs to the workspace and can be released before that cleanup finishes.
pub(super) struct TerminalInput {
    pub(super) view: WeakEntity<TerminalView>,
}

impl InputHandler for TerminalInput {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<String> {
        let view = self.view.upgrade()?;
        let marked = &view.read(cx).marked;
        if marked.is_empty() {
            return None;
        }
        let (clamped, slice) = utf16_slice(marked, range);
        *adjusted_range = Some(clamped);
        Some(slice)
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<UTF16Selection> {
        let view = self.view.upgrade()?;
        let end = view.read(cx).marked.encode_utf16().count();
        Some(UTF16Selection {
            range: end..end,
            reversed: false,
        })
    }

    fn marked_text_range(&mut self, _: &mut Window, cx: &mut App) -> Option<Range<usize>> {
        let view = self.view.upgrade()?;
        let marked = &view.read(cx).marked;
        (!marked.is_empty()).then(|| 0..marked.encode_utf16().count())
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut App) {
        let _ = self.view.update(cx, |view, cx| {
            view.commit_marked();
            cx.notify();
        });
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut App,
    ) {
        enum Intercept {
            Leader(LeaderTextHandler),
            HistoryBrowse,
        }

        let intercept = self
            .view
            .update(cx, |view, cx| -> Option<Intercept> {
                if view.leader_active && view.marked.is_empty() {
                    return (!text.is_empty())
                        .then(|| view.leader_handler.clone())
                        .flatten()
                        .map(Intercept::Leader);
                }
                if view.explicit_history_browse() {
                    if !text.is_empty() {
                        view.history_browse_shortcut(shortcuts::ime_key(text), cx);
                        return Some(Intercept::HistoryBrowse);
                    }
                    return None;
                }
                view.cancel_pending_wheel();
                if view.wheel_browse() {
                    view.clear_history();
                }
                view.marked.clear();
                view.clear_selection();
                if let Some(history) = &mut view.history {
                    history.edit_query(Some(text));
                } else if !text.is_empty() {
                    view.session.send_terminal_input(
                        &view.pane,
                        text.as_bytes().to_vec(),
                        text.len() > 8192,
                    );
                }
                cx.notify();
                None
            })
            .ok()
            .flatten();
        match intercept {
            Some(Intercept::Leader(handler)) => {
                shortcuts::cancel_ime_composition(window, cx);
                handler(text, window, cx);
            }
            Some(Intercept::HistoryBrowse) => {
                shortcuts::cancel_ime_composition(window, cx);
            }
            None => {}
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut App,
    ) {
        enum Intercept {
            Leader(LeaderTextHandler),
            HistoryBrowse,
        }

        let intercept = self
            .view
            .update(cx, |view, cx| -> Option<Intercept> {
                if view.leader_active {
                    return (!text.is_empty())
                        .then(|| view.leader_handler.clone())
                        .flatten()
                        .map(Intercept::Leader);
                }
                if view.explicit_history_browse() {
                    if !text.is_empty() {
                        view.history_browse_shortcut(shortcuts::ime_key(text), cx);
                        return Some(Intercept::HistoryBrowse);
                    }
                    return None;
                }
                view.cancel_pending_wheel();
                if view.wheel_browse() {
                    view.clear_history();
                }
                view.marked = text
                    .chars()
                    .filter(|ch| !ch.is_control())
                    .take(256)
                    .collect();
                cx.notify();
                None
            })
            .ok()
            .flatten();
        match intercept {
            Some(Intercept::Leader(handler)) => {
                shortcuts::cancel_ime_composition(window, cx);
                handler(text, window, cx);
            }
            Some(Intercept::HistoryBrowse) => {
                shortcuts::cancel_ime_composition(window, cx);
            }
            None => {}
        }
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<Bounds<Pixels>> {
        let view = self.view.upgrade()?;
        let view = view.read(cx);
        let (bounds, metrics) = view.surface.get()?;
        let (row, col) = if view.history.is_some() {
            (0, 0)
        } else {
            view.session.screen(&view.pane, Screen::cursor_position)?
        };
        Some(metrics.cell(bounds.origin, row, col, 1))
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<usize> {
        None
    }

    fn prefers_ime_for_printable_keys(&mut self, _window: &mut Window, cx: &mut App) -> bool {
        self.view.upgrade().is_none_or(|view| {
            let view = view.read(cx);
            !view.leader_active && !view.explicit_history_browse()
        })
    }
}

fn utf16_slice(text: &str, range: Range<usize>) -> (Range<usize>, String) {
    let mut start_byte = text.len();
    let mut end_byte = text.len();
    let mut start_utf16 = 0;
    let mut end_utf16 = 0;
    let mut utf16_offset = 0;
    let mut start_found = false;

    for (byte_idx, ch) in text.char_indices() {
        if !start_found && utf16_offset >= range.start {
            start_byte = byte_idx;
            start_utf16 = utf16_offset;
            start_found = true;
        }
        if utf16_offset >= range.end {
            end_byte = byte_idx;
            end_utf16 = utf16_offset;
            break;
        }
        utf16_offset += ch.len_utf16();
    }

    if !start_found {
        start_utf16 = utf16_offset;
        end_utf16 = utf16_offset;
        return (start_utf16..end_utf16, String::new());
    }
    if end_byte == text.len() {
        end_utf16 = utf16_offset;
    }
    if end_byte < start_byte {
        end_byte = start_byte;
        end_utf16 = start_utf16;
    }
    (
        start_utf16..end_utf16,
        text[start_byte..end_byte].to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_korean_ime_jamo_to_history_browse_shortcuts() {
        assert_eq!(shortcuts::ime_key("ㅓ"), "j");
        assert_eq!(shortcuts::ime_key("ㅏ"), "k");
        assert_eq!(shortcuts::ime_key("ㅔ"), "p");
        assert_eq!(shortcuts::ime_key("ㅜ"), "n");
        assert_eq!(shortcuts::ime_key("ㅊ"), "c");
        assert_eq!(shortcuts::ime_key("ㅂ"), "q");
        assert_eq!(shortcuts::ime_key("한글"), "한글");
    }

    #[test]
    fn slices_marked_text_by_utf16_range() {
        assert_eq!(utf16_slice("한글a", 0..2), (0..2, "한글".to_owned()));
        assert_eq!(utf16_slice("한글a", 1..10), (1..3, "글a".to_owned()));
        assert_eq!(utf16_slice("a😀b", 0..3), (0..3, "a😀".to_owned()));
        assert_eq!(utf16_slice("한", 5..8), (1..1, String::new()));
    }
}
