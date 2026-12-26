use std::ops::Range;

use corvid_protocol::wire::pane_input_event::Kind as InputKind;
use corvid_protocol::wire::{
    PaneClipboardPasteEvent, PaneImeCancelEvent, PaneImeCommitEvent, PaneImePreeditEvent,
    PaneKeyEvent, PanePointerButton, PanePointerEvent, PanePointerKind, PaneScrollEvent,
};
use gpui::{
    App, Bounds, Context, InputHandler, KeyDownEvent, KeyUpEvent, Keystroke, Modifiers,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollDelta,
    ScrollEvent, UTF16Selection, WeakEntity, Window,
};

use super::{
    LeaderTextHandler, PluginPaneView, ime_cursor_bounds, local_pointer_coords, pointer_button,
};
use crate::config::shortcuts;

const MOD_SHIFT: u32 = 1 << 0;
const MOD_CTRL: u32 = 1 << 1;
const MOD_ALT: u32 = 1 << 2;
const MOD_META: u32 = 1 << 3;

impl PluginPaneView {
    pub(super) fn mouse_down(
        &mut self,
        button: MouseButton,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_selected_pane()
            && let Some(select_handler) = self.select_handler.clone()
        {
            select_handler(&self.selection, window, cx);
        }
        window.focus(&self.focus, cx);
        let Some((bounds, scale)) = self.last_bounds.get() else {
            return;
        };
        if !bounds.contains(&event.position) {
            return;
        }
        self.last_pointer_inside = true;
        let (x, y) = local_pointer_coords(bounds, event.position, scale);
        self.send_input(InputKind::Pointer(PanePointerEvent {
            kind: PanePointerKind::Down as i32,
            button: pointer_button(button) as i32,
            x,
            y,
            modifiers: modifiers_to_bits(event.modifiers),
            click_count: u32::try_from(event.click_count).unwrap_or(1),
        }));
    }

    pub(super) fn mouse_up(
        &mut self,
        button: MouseButton,
        event: &MouseUpEvent,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        let Some((bounds, scale)) = self.last_bounds.get() else {
            return;
        };
        let (x, y) = local_pointer_coords(bounds, event.position, scale);
        self.send_input(InputKind::Pointer(PanePointerEvent {
            kind: PanePointerKind::Up as i32,
            button: pointer_button(button) as i32,
            x,
            y,
            modifiers: modifiers_to_bits(event.modifiers),
            click_count: 1,
        }));
    }

    pub(super) fn mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        let Some((bounds, scale)) = self.last_bounds.get() else {
            return;
        };
        if !bounds.contains(&event.position) {
            return;
        }
        self.last_pointer_inside = true;
        let (x, y) = local_pointer_coords(bounds, event.position, scale);
        let button = event
            .pressed_button
            .map_or(PanePointerButton::None, pointer_button);
        self.send_input(InputKind::Pointer(PanePointerEvent {
            kind: PanePointerKind::Move as i32,
            button: button as i32,
            x,
            y,
            modifiers: modifiers_to_bits(event.modifiers),
            click_count: 0,
        }));
    }

    pub(super) fn hover_changed(
        &mut self,
        hovered: &bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        if !*hovered && self.last_pointer_inside {
            self.last_pointer_inside = false;
            self.send_input(InputKind::Pointer(PanePointerEvent {
                kind: PanePointerKind::Leave as i32,
                button: PanePointerButton::None as i32,
                x: 0.0,
                y: 0.0,
                modifiers: 0,
                click_count: 0,
            }));
        }
    }

    pub(super) fn scroll_wheel(
        &mut self,
        event: &ScrollEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((bounds, scale)) = self.last_bounds.get() else {
            return;
        };
        if !bounds.contains(&event.position) {
            return;
        }
        let (x, y) = local_pointer_coords(bounds, event.position, scale);
        let (delta_x, delta_y, pixel_delta) = match event.delta {
            ScrollDelta::Pixels(delta) => (
                f32::from(delta.x) * scale.max(0.5),
                f32::from(delta.y) * scale.max(0.5),
                true,
            ),
            ScrollDelta::Lines(delta) => (delta.x, delta.y, false),
        };
        if delta_x == 0.0 && delta_y == 0.0 {
            return;
        }
        self.send_input(InputKind::Scroll(PaneScrollEvent {
            delta_x,
            delta_y,
            x,
            y,
            modifiers: modifiers_to_bits(event.modifiers),
            pixel_delta,
        }));
        cx.stop_propagation();
    }

    pub(super) fn key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.leader_active || shortcuts::is_windows_close_shortcut(&event.keystroke) {
            return;
        }
        if !self.marked.is_empty() {
            return;
        }
        let stroke = &event.keystroke;
        if is_paste_shortcut(stroke) {
            self.paste_from_clipboard(cx);
            cx.stop_propagation();
            return;
        }
        if !should_forward_key_event(stroke) {
            return;
        }
        self.send_input(InputKind::Key(PaneKeyEvent {
            pressed: true,
            repeat: event.is_held,
            key: shortcuts::key(stroke).to_owned(),
            text: stroke.key_char.clone(),
            modifiers: modifiers_to_bits(stroke.modifiers),
        }));
        cx.stop_propagation();
    }

    pub(super) fn key_up(
        &mut self,
        event: &KeyUpEvent,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        if !window.is_window_active()
            || !self.focus.is_focused(window)
            || !self.marked.is_empty()
            || self.leader_active
        {
            return;
        }
        let stroke = &event.keystroke;
        if !should_forward_key_event(stroke) {
            return;
        }
        self.send_input(InputKind::Key(PaneKeyEvent {
            pressed: false,
            repeat: false,
            key: shortcuts::key(stroke).to_owned(),
            text: None,
            modifiers: modifiers_to_bits(stroke.modifiers),
        }));
    }

    pub(crate) fn paste_from_clipboard(&mut self, cx: &mut App) {
        let Some(text) = cx
            .read_from_clipboard()
            .and_then(|item| item.text().map(|t| t.to_owned()))
        else {
            return;
        };
        if text.is_empty() {
            return;
        }
        let bounded = truncate_utf8(&text, corvid_protocol::MAX_PLUGIN_PANE_CLIPBOARD_BYTES);
        self.send_input(InputKind::ClipboardPaste(PaneClipboardPasteEvent {
            text: bounded,
        }));
    }
}

pub(super) struct PluginPaneInput {
    view: WeakEntity<PluginPaneView>,
}

impl PluginPaneInput {
    pub(super) fn new(view: WeakEntity<PluginPaneView>) -> Self {
        Self { view }
    }
}

impl InputHandler for PluginPaneInput {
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
            let text = std::mem::take(&mut view.marked);
            if !view.leader_active && !text.is_empty() {
                view.send_input(InputKind::ImeCommit(PaneImeCommitEvent { text }));
            } else if text.is_empty() {
                view.send_input(InputKind::ImeCancel(PaneImeCancelEvent {}));
            }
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
        let intercept: Option<LeaderTextHandler> = self
            .view
            .update(cx, |view, cx| {
                if view.leader_active && view.marked.is_empty() {
                    return (!text.is_empty())
                        .then(|| view.leader_handler.clone())
                        .flatten();
                }
                let had_marked = !view.marked.is_empty();
                view.marked.clear();
                if !text.is_empty() {
                    let bounded =
                        truncate_utf8(text, corvid_protocol::MAX_PLUGIN_PANE_IME_TEXT_BYTES);
                    view.send_input(InputKind::ImeCommit(PaneImeCommitEvent { text: bounded }));
                } else if had_marked {
                    view.send_input(InputKind::ImeCancel(PaneImeCancelEvent {}));
                }
                cx.notify();
                None
            })
            .ok()
            .flatten();
        if let Some(handler) = intercept {
            shortcuts::cancel_ime_composition(window, cx);
            handler(text, window, cx);
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        cursor_range: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let intercept: Option<LeaderTextHandler> = self
            .view
            .update(cx, |view, cx| {
                if view.leader_active {
                    return (!text.is_empty())
                        .then(|| view.leader_handler.clone())
                        .flatten();
                }
                let filtered: String = text
                    .chars()
                    .filter(|ch| !ch.is_control())
                    .take(256)
                    .collect();
                let bounded =
                    truncate_utf8(&filtered, corvid_protocol::MAX_PLUGIN_PANE_IME_TEXT_BYTES);
                view.marked = bounded.clone();
                if bounded.is_empty() {
                    view.send_input(InputKind::ImeCancel(PaneImeCancelEvent {}));
                } else {
                    let len_chars = bounded.chars().count() as u32;
                    let (cursor_start, cursor_end) = cursor_range
                        .map(|r| {
                            (
                                (r.start as u32).min(len_chars),
                                (r.end as u32).min(len_chars),
                            )
                        })
                        .unwrap_or((len_chars, len_chars));
                    view.send_input(InputKind::ImePreedit(PaneImePreeditEvent {
                        text: bounded,
                        cursor_start,
                        cursor_end,
                    }));
                }
                cx.notify();
                None
            })
            .ok()
            .flatten();
        if let Some(handler) = intercept {
            shortcuts::cancel_ime_composition(window, cx);
            handler(text, window, cx);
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
        let (bounds, scale) = view.last_bounds.get()?;
        Some(ime_cursor_bounds(view.ime_cursor_rect, bounds, scale))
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
        self.view
            .upgrade()
            .is_none_or(|view| !view.read(cx).leader_active)
    }
}

pub(crate) fn modifiers_to_bits(mods: Modifiers) -> u32 {
    let mut bits = 0;
    if mods.shift {
        bits |= MOD_SHIFT;
    }
    if mods.control {
        bits |= MOD_CTRL;
    }
    if mods.alt {
        bits |= MOD_ALT;
    }
    if mods.platform {
        bits |= MOD_META;
    }
    bits
}

fn is_paste_shortcut(stroke: &Keystroke) -> bool {
    let name = shortcuts::key(stroke);
    if !name.eq_ignore_ascii_case("v") {
        return false;
    }
    let mods = stroke.modifiers;
    mods == Modifiers::control_shift()
        || (cfg!(target_os = "macos") && mods == Modifiers::command())
        || (!cfg!(target_os = "macos") && mods == Modifiers::control())
}

pub(crate) fn should_forward_key_event(stroke: &Keystroke) -> bool {
    let mods = stroke.modifiers;
    if mods.control || mods.alt || mods.platform {
        return true;
    }
    // Non-modified printable keys ("a", "space", Dead keys, CJK jamo) arrive through
    // GPUI's InputHandler (ImeCommit / ImePreedit); forwarding them via Key too would
    // duplicate every character inside plugins.
    let key = stroke.key.as_str();
    key != "space" && key.chars().count() > 1
}

pub(crate) fn should_clear_marked_on_deactivate(marked: &str) -> bool {
    !marked.is_empty()
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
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
    if end_utf16 < start_utf16 {
        end_utf16 = utf16_offset;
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
    fn modifiers_to_bits_matches_sdk_bit_positions() {
        assert_eq!(modifiers_to_bits(Modifiers::none()), 0);
        assert_eq!(modifiers_to_bits(Modifiers::shift()), MOD_SHIFT);
        assert_eq!(modifiers_to_bits(Modifiers::control()), MOD_CTRL);
        assert_eq!(modifiers_to_bits(Modifiers::alt()), MOD_ALT);
        assert_eq!(
            modifiers_to_bits(Modifiers {
                platform: true,
                ..Modifiers::none()
            }),
            MOD_META
        );
    }

    #[test]
    fn should_forward_key_event_skips_plain_printable_keys_for_ime() {
        assert!(!should_forward_key_event(&Keystroke::parse("a").unwrap()));
        assert!(!should_forward_key_event(
            &Keystroke::parse("space").unwrap()
        ));
        assert!(should_forward_key_event(
            &Keystroke::parse("enter").unwrap()
        ));
        assert!(should_forward_key_event(
            &Keystroke::parse("escape").unwrap()
        ));
        assert!(should_forward_key_event(&Keystroke::parse("up").unwrap()));
        assert!(should_forward_key_event(
            &Keystroke::parse("ctrl-k").unwrap()
        ));
        assert!(should_forward_key_event(
            &Keystroke::parse("alt-1").unwrap()
        ));
    }

    #[test]
    fn truncate_utf8_preserves_multibyte_boundaries() {
        assert_eq!(truncate_utf8("한글abc", 3), "한");
        assert_eq!(truncate_utf8("한글abc", 5), "한");
        assert_eq!(truncate_utf8("한글abc", 6), "한글");
    }
}
