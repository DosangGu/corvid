use gpui::{Context, Div, ParentElement, StatefulInteractiveElement, Styled, div, rgb};

use super::{SettingsView, description, settings_page};
use crate::appearance::ui_px;
use crate::terminal_fonts::TerminalFonts;
use crate::ui::widgets::{BORDER, MUTED, PANEL, TEXT, button};

impl SettingsView {
    pub(super) fn terminal_settings(&self, cx: &mut Context<Self>) -> Div {
        let zoomed = self
            .origin
            .view
            .upgrade()
            .is_some_and(|ws| ws.read(cx).zoom_pane);
        let zoom_label = if zoomed {
            "Show all split panes"
        } else {
            "Zoom active pane"
        };
        settings_page("Terminal")
            .child(
                button("toggle-zoom-pane", zoom_label, zoomed).on_click(cx.listener(
                    |view, _, _, cx| {
                        let terminal = view.origin.window;
                        cx.defer(move |cx| {
                            let _ = terminal.update(cx, |ws, window, cx| {
                                ws.toggle_zoom(window, cx);
                            });
                        });
                    },
                )),
            )
            .child(terminal_clipboard_settings(cx))
            .child(terminal_font_settings(cx))
            .child(description(
                "Terminal preferences apply across Corvid windows and persist locally.",
            ))
    }
}

fn terminal_clipboard_settings(cx: &mut Context<SettingsView>) -> Div {
    let enabled = cx.global::<TerminalFonts>().allows_clipboard_write_cached();
    let label = if enabled {
        "Allow OSC 52 clipboard writes: On"
    } else {
        "Allow OSC 52 clipboard writes: Off"
    };
    div()
        .flex()
        .flex_col()
        .gap(ui_px(8.))
        .p(ui_px(12.))
        .rounded_md()
        .border_1()
        .border_color(rgb(BORDER))
        .bg(rgb(PANEL))
        .child(div().text_color(rgb(TEXT)).child("Clipboard"))
        .child(
            button("terminal-clipboard-write", label, enabled).on_click(cx.listener(
                move |_, _, window, cx| {
                    TerminalFonts::set_clipboard_write_async(!enabled, window, cx);
                },
            )),
        )
        .child(description(
            "Programs in the focused terminal pane, including SSH sessions, can copy text to this computer.",
        ))
}

fn terminal_font_settings(cx: &mut Context<SettingsView>) -> Div {
    let fonts = cx.global::<TerminalFonts>();
    let selected = fonts.selected().cloned();
    let default_family = fonts.default_family().clone();
    let available: Vec<_> = fonts.available().to_vec();

    div()
        .flex()
        .flex_col()
        .gap(ui_px(8.))
        .p(ui_px(12.))
        .rounded_md()
        .border_1()
        .border_color(rgb(BORDER))
        .bg(rgb(PANEL))
        .child(div().text_color(rgb(TEXT)).child("Monospace font"))
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap(ui_px(8.))
                .child(
                    button(
                        "font-default",
                        format!("Default ({default_family})"),
                        selected.is_none(),
                    )
                    .on_click(cx.listener(|_, _, window, cx| {
                        TerminalFonts::set_font_async(None, window, cx);
                    })),
                )
                .children(available.into_iter().map(|family| {
                    let active = selected.as_ref() == Some(&family);
                    let next = family.clone();
                    button(format!("font-{family}"), family, active).on_click(cx.listener(
                        move |_, _, window, cx| {
                            TerminalFonts::set_font_async(Some(next.clone()), window, cx);
                        },
                    ))
                })),
        )
        .child(
            div()
                .text_size(ui_px(12.))
                .text_color(rgb(MUTED))
                .child("Only installed monospace fonts are listed."),
        )
}
