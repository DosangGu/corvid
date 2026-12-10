use gpui::{
    Div, InteractiveElement, ParentElement, SharedString, Stateful, StatefulInteractiveElement,
    Styled, div, px, rgb,
};

use crate::appearance::ui_px;

pub(crate) const BACKGROUND: u32 = 0x141416;
pub(crate) const PANEL: u32 = 0x18181b;
pub(crate) const BORDER: u32 = 0x27272c;
pub(crate) const ACTIVE_BORDER: u32 = 0x3f3f46;
pub(crate) const TEXT: u32 = 0xededf0;
pub(crate) const MUTED: u32 = 0x8b8b95;
pub(crate) const ACTIVE: u32 = 0xededf0;
pub(crate) const ACTIVE_FILL: u32 = 0x252529;
pub(crate) const HOVER_FILL: u32 = 0x202024;
pub(crate) const NAVIGATION_HIGHLIGHT: u32 = 0xe5a93c;

pub(crate) fn button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    selected: bool,
) -> Stateful<Div> {
    button_frame(id, selected).child(label.into())
}

pub(crate) fn button_frame(id: impl Into<SharedString>, selected: bool) -> Stateful<Div> {
    div()
        .id(id.into())
        .focusable()
        .tab_index(0)
        .focus(|style| style.bg(rgb(ACTIVE_FILL)).text_color(rgb(TEXT)))
        .flex_none()
        .px(ui_px(10.))
        .py(ui_px(5.))
        .rounded_md()
        .bg(rgb(if selected { ACTIVE_FILL } else { PANEL }))
        .text_color(rgb(if selected { ACTIVE } else { MUTED }))
        .text_size(ui_px(13.))
        .whitespace_nowrap()
        .cursor_pointer()
        .hover(|style| style.bg(rgb(HOVER_FILL)).text_color(rgb(TEXT)))
}

pub(crate) fn notice_banner(message: String, bg: u32, border: u32, text: u32) -> Div {
    div()
        .p(ui_px(10.))
        .rounded(px(6.))
        .bg(rgb(bg))
        .border_1()
        .border_color(rgb(border))
        .text_size(ui_px(13.))
        .text_color(rgb(text))
        .child(message)
}

pub(crate) fn pill_badge(label: impl Into<SharedString>, bg: u32, text: u32) -> Div {
    div()
        .px(ui_px(6.))
        .py(ui_px(2.))
        .rounded(px(4.))
        .bg(rgb(bg))
        .text_size(ui_px(11.))
        .text_color(rgb(text))
        .child(label.into())
}
