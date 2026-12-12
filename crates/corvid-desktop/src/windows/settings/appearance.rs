use gpui::{
    Context, Div, IntoElement, ParentElement, StatefulInteractiveElement, Styled, div, rgb,
};

use super::{SettingsView, description, settings_page};
use crate::config::appearance::{
    self, Appearance, Change, Scope, TERMINAL_SHORTCUTS, UiTheme, ui_px,
};
use crate::ui::widgets::button;

impl SettingsView {
    pub(super) fn appearance_settings(&self, cx: &mut Context<Self>) -> Div {
        let appearance = cx.global::<Appearance>();
        let theme = appearance.palette();
        let app = appearance.value(Scope::App);
        let terminal = appearance.value(Scope::Terminal);
        settings_page("Appearance")
            .child(self.theme_settings(cx))
            .child(size_setting(
                "App scale",
                "Scales the workspace, settings, and terminal together.",
                format!("{app}%"),
                Scope::App,
                cx,
            ))
            .child(size_setting(
                "Terminal font size",
                "Changes the text in all terminal panes. App scale also applies.",
                format!("{terminal} px"),
                Scope::Terminal,
                cx,
            ))
            .child(description(TERMINAL_SHORTCUTS, theme))
    }

    fn theme_settings(&self, cx: &mut Context<Self>) -> Div {
        let appearance = cx.global::<Appearance>();
        let selected = appearance.theme();
        let palette = appearance.palette();
        div()
            .flex()
            .flex_col()
            .gap(ui_px(6.))
            .child(div().text_size(ui_px(14.)).child("Color theme"))
            .child(description(
                "Applies to the workspace, Agent Deck, and terminal colors.",
                palette,
            ))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(ui_px(6.))
                    .children(UiTheme::ALL.into_iter().map(|theme| {
                        button(
                            format!("ui-theme-{}", theme.label()),
                            theme.label(),
                            selected == theme,
                            palette,
                        )
                        .on_click(cx.listener(
                            move |view, _, window, cx| {
                                view.windows.set_theme(theme, window, cx);
                            },
                        ))
                    })),
            )
    }
}

fn size_setting(
    label: &'static str,
    help: &'static str,
    value: String,
    scope: Scope,
    cx: &mut Context<SettingsView>,
) -> Div {
    let appearance = cx.global::<Appearance>();
    let theme = appearance.palette();
    let controls = [
        ("Decrease", Change::Decrease),
        ("Reset", Change::Reset),
        ("Increase", Change::Increase),
    ]
    .map(|(text, change)| {
        let id = format!("{label}-{text}");
        if appearance.target(scope, change) == appearance.value(scope) {
            div()
                .flex_none()
                .px(ui_px(10.))
                .py(ui_px(5.))
                .text_size(ui_px(13.))
                .text_color(rgb(theme.muted))
                .opacity(0.5)
                .child(text)
                .into_any_element()
        } else {
            button(id, text, false, theme)
                .on_click(move |_, window, cx| appearance::adjust(scope, change, window, cx))
                .into_any_element()
        }
    });
    div()
        .flex()
        .flex_col()
        .gap(ui_px(6.))
        .child(div().text_size(ui_px(14.)).child(label))
        .child(description(help, theme))
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(ui_px(6.))
                .child(div().min_w(ui_px(46.)).text_size(ui_px(14.)).child(value))
                .children(controls),
        )
}
