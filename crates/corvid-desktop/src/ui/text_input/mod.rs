use std::ops::Range;

use gpui::prelude::FluentBuilder;
use gpui::{
    App, Bounds, ClipboardItem, ContentMask, Context, ElementInputHandler, EntityInputHandler,
    EventEmitter, FocusHandle, Focusable, InteractiveElement, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Rems, Render,
    ShapedLine, SharedString, StatefulInteractiveElement, Styled, Subscription, TextRun,
    UTF16Selection, UnderlineStyle, Window, canvas, div, fill, point, px, rgb, size,
};

use crate::config::appearance::{Appearance, ui_px};

pub mod buffer;

pub use buffer::{InputFilter, TextBuffer};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextInputEvent {
    Changed { composing: bool },
    Submit,
    Cleared,
    Focus,
}

#[derive(Clone)]
pub struct TextInputOptions {
    pub placeholder: SharedString,
    pub max_bytes: usize,
    pub filter: InputFilter,
    pub trim_on_paste: bool,
    pub clearable: bool,
    pub consume_horizontal_arrows: bool,
    pub bubble_right_at_end: bool,
    pub tab_stop: bool,
    pub read_only: bool,
    pub height: Option<Rems>,
    pub text_size: Option<Pixels>,
}

impl Default for TextInputOptions {
    fn default() -> Self {
        Self {
            placeholder: SharedString::default(),
            max_bytes: 256,
            filter: InputFilter::NoControl,
            trim_on_paste: false,
            clearable: false,
            consume_horizontal_arrows: true,
            bubble_right_at_end: false,
            tab_stop: false,
            read_only: false,
            height: None,
            text_size: None,
        }
    }
}

pub struct TextInput {
    buffer: TextBuffer,
    focus_handle: FocusHandle,
    options: TextInputOptions,
    last_layout: Option<ShapedLine>,
    is_placeholder_layout: bool,
    last_bounds: Option<Bounds<Pixels>>,
    scroll_x: Pixels,
    is_selecting: bool,
    _blur_sub: Subscription,
}

impl TextInput {
    pub fn new(options: TextInputOptions, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let buffer = TextBuffer::new(options.max_bytes, options.filter, options.trim_on_paste);
        let focus_handle = cx.focus_handle();
        let _blur_sub = cx.on_blur(&focus_handle, window, |input, window, cx| {
            input.is_selecting = false;
            if input.buffer.unmark_text() {
                input.emit_change(window, cx, false);
            } else {
                cx.notify();
            }
        });
        Self {
            buffer,
            focus_handle,
            options,
            last_layout: None,
            is_placeholder_layout: false,
            last_bounds: None,
            scroll_x: px(0.),
            is_selecting: false,
            _blur_sub,
        }
    }

    pub fn text(&self) -> &str {
        self.buffer.text()
    }

    pub fn set_text(&mut self, value: impl Into<String>, cx: &mut Context<Self>) {
        self.buffer.set_text(value);
        self.scroll_x = px(0.);
        cx.notify();
    }

    pub fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.buffer.text().is_empty() && !self.buffer.is_composing() {
            return;
        }
        self.buffer.set_text("");
        self.scroll_x = px(0.);
        window.invalidate_character_coordinates();
        cx.emit(TextInputEvent::Cleared);
        cx.emit(TextInputEvent::Changed { composing: false });
        cx.notify();
    }

    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        self.buffer.select_all();
        cx.notify();
    }

    pub fn set_read_only(&mut self, read_only: bool, cx: &mut Context<Self>) {
        if self.options.read_only != read_only {
            self.options.read_only = read_only;
            cx.notify();
        }
    }

    pub fn is_composing(&self) -> bool {
        self.buffer.is_composing()
    }

    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        self.focus_handle.focus(window, cx);
    }

    fn emit_change(&mut self, window: &mut Window, cx: &mut Context<Self>, composing: bool) {
        window.invalidate_character_coordinates();
        cx.emit(TextInputEvent::Changed { composing });
        cx.notify();
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        let Some(bounds) = self.last_bounds else {
            return self.buffer.text().len();
        };
        let Some(layout) = &self.last_layout else {
            return 0;
        };
        if self.is_placeholder_layout || self.buffer.text().is_empty() {
            return 0;
        }
        let x = position.x - bounds.origin.x + self.scroll_x;
        layout.closest_index_for_x(x)
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.button != MouseButton::Left {
            return;
        }
        self.focus_handle.focus(window, cx);
        cx.emit(TextInputEvent::Focus);
        if !self.options.read_only {
            self.is_selecting = true;
            let unmarked = self.buffer.unmark_text();
            let offset = self.index_for_mouse_position(event.position);
            if event.click_count >= 2 {
                self.buffer.select_all();
            } else {
                self.buffer.move_to(offset, event.modifiers.shift);
            }
            window.invalidate_character_coordinates();
            if unmarked {
                cx.emit(TextInputEvent::Changed { composing: false });
            }
            cx.notify();
        }
        cx.stop_propagation();
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.pressed_button != Some(MouseButton::Left) {
            if self.is_selecting {
                self.is_selecting = false;
                cx.notify();
            }
            return;
        }
        if self.is_selecting && !self.options.read_only {
            let offset = self.index_for_mouse_position(event.position);
            self.buffer.move_to(offset, true);
            cx.notify();
        }
    }

    fn on_mouse_up(&mut self, event: &MouseUpEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if event.button == MouseButton::Left && self.is_selecting {
            self.is_selecting = false;
            cx.notify();
        }
    }

    fn select_all_with_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.select_all();
        window.invalidate_character_coordinates();
        cx.notify();
    }

    fn copy_selection_to_clipboard(&mut self, cx: &mut Context<Self>) {
        if let Some(selected) = self.buffer.copy_selection() {
            cx.write_to_clipboard(ClipboardItem::new_string(selected));
        }
    }

    fn cut_selection_to_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(selected) = self.buffer.cut_selection() {
            cx.write_to_clipboard(ClipboardItem::new_string(selected));
            self.emit_change(window, cx, false);
        }
    }

    fn paste_from_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(item) = cx.read_from_clipboard()
            && let Some(text) = item.text()
            && self.buffer.paste(&text)
        {
            self.emit_change(window, cx, false);
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.options.read_only || self.buffer.is_composing() {
            return;
        }
        let key = crate::config::shortcuts::key(&event.keystroke);
        let mods = &event.keystroke.modifiers;
        let primary = (mods.control || (cfg!(target_os = "macos") && mods.platform)) && !mods.alt;

        if primary && !mods.shift {
            match key {
                "a" => {
                    self.select_all_with_window(window, cx);
                    cx.stop_propagation();
                    return;
                }
                "c" => {
                    self.copy_selection_to_clipboard(cx);
                    cx.stop_propagation();
                    return;
                }
                "x" => {
                    self.cut_selection_to_clipboard(window, cx);
                    cx.stop_propagation();
                    return;
                }
                "v" => {
                    self.paste_from_clipboard(window, cx);
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }

        let no_cmd_mods = !mods.control && !mods.alt && !mods.platform;
        match key {
            "enter" if no_cmd_mods && !mods.shift => {
                if !event.is_held {
                    cx.emit(TextInputEvent::Submit);
                }
                cx.stop_propagation();
            }
            "backspace" if no_cmd_mods => {
                if self.buffer.backspace() {
                    self.emit_change(window, cx, false);
                }
                cx.stop_propagation();
            }
            "delete" if no_cmd_mods => {
                if self.buffer.delete() {
                    self.emit_change(window, cx, false);
                }
                cx.stop_propagation();
            }
            "home" if no_cmd_mods => {
                self.buffer.move_home(mods.shift);
                window.invalidate_character_coordinates();
                cx.notify();
                cx.stop_propagation();
            }
            "end" if no_cmd_mods => {
                self.buffer.move_end(mods.shift);
                window.invalidate_character_coordinates();
                cx.notify();
                cx.stop_propagation();
            }
            "left" if no_cmd_mods && self.options.consume_horizontal_arrows => {
                self.buffer.move_left(mods.shift);
                window.invalidate_character_coordinates();
                cx.notify();
                cx.stop_propagation();
            }
            "right" if no_cmd_mods && self.options.consume_horizontal_arrows => {
                if !mods.shift
                    && self.options.bubble_right_at_end
                    && self.buffer.selection().is_empty()
                    && self.buffer.cursor() == self.buffer.text().len()
                {
                    return;
                }
                self.buffer.move_right(mods.shift);
                window.invalidate_character_coordinates();
                cx.notify();
                cx.stop_propagation();
            }
            _ => {}
        }
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<TextInputEvent> for TextInput {}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let (text, actual) = self.buffer.text_for_range(range_utf16);
        *actual_range = Some(actual);
        Some(text)
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let (range, reversed) = self.buffer.selected_text_range();
        Some(UTF16Selection { range, reversed })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.buffer.marked_text_range()
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.buffer.unmark_text() {
            self.emit_change(window, cx, false);
        }
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.options.read_only {
            return;
        }
        if self.buffer.replace_text_in_range(range_utf16, text) {
            self.emit_change(window, cx, false);
        }
    }

    fn paste(&mut self, item: ClipboardItem, window: &mut Window, cx: &mut Context<Self>) {
        if self.options.read_only {
            return;
        }
        if let Some(text) = item.text()
            && self.buffer.paste(&text)
        {
            self.emit_change(window, cx, false);
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.options.read_only {
            return;
        }
        if self.buffer.replace_and_mark_text_in_range(
            range_utf16,
            new_text,
            new_selected_range_utf16,
        ) {
            let composing = self.buffer.is_composing();
            self.emit_change(window, cx, composing);
        }
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        if self.is_placeholder_layout || self.buffer.text().is_empty() {
            return Some(Bounds::new(
                point(bounds.origin.x, bounds.origin.y),
                size(px(2.), bounds.size.height),
            ));
        }
        let layout = self.last_layout.as_ref()?;
        let range = self.buffer.range_from_utf16(&range_utf16);
        let start_x = layout.x_for_index(range.start);
        let end_x = layout.x_for_index(range.end);
        let left = bounds.origin.x - self.scroll_x + start_x.min(end_x);
        let width = (end_x - start_x).abs().max(px(2.));
        Some(Bounds::new(
            point(left, bounds.origin.y),
            size(width, bounds.size.height),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point_px: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let bounds = self.last_bounds?;
        if self.is_placeholder_layout || self.buffer.text().is_empty() {
            return Some(0);
        }
        let layout = self.last_layout.as_ref()?;
        let x = point_px.x - bounds.origin.x + self.scroll_x;
        let byte_idx = layout.closest_index_for_x(x);
        Some(self.buffer.offset_to_utf16(byte_idx))
    }

    fn accepts_text_input(&self, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        !self.options.read_only
    }
}

impl Render for TextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl gpui::IntoElement {
        let palette = cx.global::<Appearance>().palette();
        let focused = self.focus_handle.is_focused(window);
        let entity = cx.entity();
        let focus_handle = self.focus_handle.clone();
        let height = self.options.height.unwrap_or_else(|| ui_px(32.));
        let font_size = self
            .options
            .text_size
            .unwrap_or_else(|| ui_px(13.).to_pixels(window.rem_size()));
        let show_clear =
            self.options.clearable && !self.buffer.text().is_empty() && !self.options.read_only;

        let input = div()
            .flex()
            .items_center()
            .gap(ui_px(6.))
            .w_full()
            .h(height)
            .px(ui_px(10.))
            .rounded(px(6.))
            .bg(rgb(palette.panel))
            .border_1()
            .border_color(rgb(if focused {
                palette.active_border
            } else {
                palette.border
            }))
            .track_focus(&self.focus_handle)
            .when(self.options.tab_stop, |el| el.tab_index(0))
            .cursor_text()
            .on_key_down(cx.listener(Self::on_key_down));
        #[cfg(target_os = "macos")]
        let input = input
            .when(
                !self.options.read_only
                    && !self.buffer.is_composing()
                    && !self.buffer.selection().is_empty(),
                |el| {
                    el.on_action(cx.listener(
                        |input, _: &crate::platform::macos::Cut, window, cx| {
                            input.cut_selection_to_clipboard(window, cx);
                        },
                    ))
                },
            )
            .when(
                !self.buffer.is_composing() && !self.buffer.selection().is_empty(),
                |el| {
                    el.on_action(
                        cx.listener(|input, _: &crate::platform::macos::Copy, _, cx| {
                            input.copy_selection_to_clipboard(cx);
                        }),
                    )
                },
            )
            .when(
                !self.options.read_only && !self.buffer.is_composing(),
                |el| {
                    el.on_action(cx.listener(
                        |input, _: &crate::platform::macos::Paste, window, cx| {
                            input.paste_from_clipboard(window, cx);
                        },
                    ))
                },
            )
            .when(!self.buffer.is_composing(), |el| {
                el.on_action(cx.listener(
                    |input, _: &crate::platform::macos::SelectAll, window, cx| {
                        input.select_all_with_window(window, cx);
                    },
                ))
            });
        input
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .child(
                div().flex_1().min_w_0().h_full().child(
                    canvas(
                        {
                            let entity = entity.clone();
                            move |bounds, window, cx| {
                                entity.update(cx, |input, cx| {
                                    let is_empty = input.buffer.text().is_empty();
                                    let display_text: SharedString = if is_empty {
                                        input.options.placeholder.clone()
                                    } else {
                                        input.buffer.text().to_owned().into()
                                    };
                                    let text_color = rgb(if is_empty || input.options.read_only {
                                        palette.muted
                                    } else {
                                        palette.text
                                    });
                                    let style = window.text_style();
                                    let mut runs = Vec::new();
                                    if is_empty {
                                        runs.push(TextRun {
                                            len: display_text.len(),
                                            font: style.font(),
                                            color: text_color.into(),
                                            background_color: None,
                                            underline: None,
                                            strikethrough: None,
                                        });
                                    } else if let Some(marked) = input.buffer.marked_range() {
                                        let len = display_text.len();
                                        let m_start = marked.start.min(len);
                                        let m_end = marked.end.min(len);
                                        if m_start > 0 {
                                            runs.push(TextRun {
                                                len: m_start,
                                                font: style.font(),
                                                color: text_color.into(),
                                                background_color: None,
                                                underline: None,
                                                strikethrough: None,
                                            });
                                        }
                                        if m_end > m_start {
                                            runs.push(TextRun {
                                                len: m_end - m_start,
                                                font: style.font(),
                                                color: text_color.into(),
                                                background_color: None,
                                                underline: Some(UnderlineStyle {
                                                    thickness: px(1.),
                                                    color: Some(text_color.into()),
                                                    wavy: false,
                                                }),
                                                strikethrough: None,
                                            });
                                        }
                                        if m_end < len {
                                            runs.push(TextRun {
                                                len: len - m_end,
                                                font: style.font(),
                                                color: text_color.into(),
                                                background_color: None,
                                                underline: None,
                                                strikethrough: None,
                                            });
                                        }
                                    } else {
                                        runs.push(TextRun {
                                            len: display_text.len(),
                                            font: style.font(),
                                            color: text_color.into(),
                                            background_color: None,
                                            underline: None,
                                            strikethrough: None,
                                        });
                                    }

                                    let shaped = window.text_system().shape_line(
                                        display_text,
                                        font_size,
                                        &runs,
                                        None,
                                    );

                                    if !is_empty && bounds.size.width > px(0.) {
                                        let caret_x = shaped.x_for_index(input.buffer.cursor());
                                        let margin = px(4.);
                                        let visible_w = bounds.size.width;
                                        if caret_x - input.scroll_x > visible_w - margin {
                                            input.scroll_x =
                                                (caret_x - visible_w + margin).max(px(0.));
                                        } else if caret_x < input.scroll_x {
                                            input.scroll_x = (caret_x - margin).max(px(0.));
                                        }
                                        let max_scroll =
                                            (shaped.width - visible_w + margin).max(px(0.));
                                        if input.scroll_x > max_scroll {
                                            input.scroll_x = max_scroll;
                                        }
                                    } else {
                                        input.scroll_x = px(0.);
                                    }

                                    input.last_layout = Some(shaped.clone());
                                    input.is_placeholder_layout = is_empty;
                                    input.last_bounds = Some(bounds);

                                    let selection =
                                        if !is_empty && input.focus_handle.is_focused(window) {
                                            let sel = input.buffer.selection();
                                            (!sel.is_empty()).then(|| {
                                                (
                                                    shaped.x_for_index(sel.start),
                                                    shaped.x_for_index(sel.end),
                                                )
                                            })
                                        } else {
                                            None
                                        };
                                    let caret_x = if input.focus_handle.is_focused(window)
                                        && !input.options.read_only
                                    {
                                        Some(if is_empty {
                                            px(0.)
                                        } else {
                                            shaped.x_for_index(input.buffer.cursor())
                                        })
                                    } else {
                                        None
                                    };
                                    let scroll_x = input.scroll_x;
                                    let _ = cx;
                                    (shaped, selection, caret_x, scroll_x, font_size)
                                })
                            }
                        },
                        move |bounds,
                              (shaped, selection, caret_x, scroll_x, font_size),
                              window,
                              cx| {
                            window.handle_input(
                                &focus_handle,
                                ElementInputHandler::new(bounds, entity.clone()),
                                cx,
                            );
                            let line_height = font_size * 1.35;
                            let text_y = bounds.origin.y
                                + ((bounds.size.height - line_height) * 0.5).max(px(0.));
                            window.with_content_mask(Some(ContentMask { bounds }), |window| {
                                if let Some((start_x, end_x)) = selection {
                                    let left = bounds.origin.x - scroll_x + start_x.min(end_x);
                                    let width = (end_x - start_x).abs();
                                    if width > px(0.) {
                                        let mut sel_color: gpui::Hsla = rgb(palette.accent).into();
                                        sel_color.a = 0.28;
                                        window.paint_quad(fill(
                                            Bounds::new(
                                                point(left, text_y),
                                                size(width, line_height),
                                            ),
                                            sel_color,
                                        ));
                                    }
                                }
                                let _ = shaped.paint(
                                    point(bounds.origin.x - scroll_x, text_y),
                                    line_height,
                                    gpui::TextAlign::Left,
                                    None,
                                    window,
                                    cx,
                                );
                                if let Some(cx_pos) = caret_x {
                                    let x = (bounds.origin.x - scroll_x + cx_pos)
                                        .min(bounds.origin.x + bounds.size.width - px(1.5));
                                    window.paint_quad(fill(
                                        Bounds::new(point(x, text_y), size(px(1.5), line_height)),
                                        rgb(palette.accent),
                                    ));
                                }
                            });
                        },
                    )
                    .size_full(),
                ),
            )
            .when(show_clear, |el| {
                el.child(
                    div()
                        .id("text-input-clear")
                        .px(ui_px(4.))
                        .rounded(px(4.))
                        .text_size(ui_px(12.))
                        .text_color(rgb(palette.muted))
                        .cursor_pointer()
                        .hover(|style| style.text_color(rgb(palette.text)))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(cx.listener(|input, _, window, cx| {
                            input.clear(window, cx);
                            input.focus(window, cx);
                        }))
                        .child("×"),
                )
            })
    }
}
