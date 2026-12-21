use gpui::{
    AppContext, Context, Div, Entity, FocusHandle, InteractiveElement, IntoElement, KeyDownEvent,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Window,
    div, rgb,
};

use crate::config::appearance::{self, Appearance, ThemePalette, ui_px};
use crate::ui::text_input::{InputFilter, TextInput, TextInputEvent, TextInputOptions};
use crate::ui::widgets::button;
use crate::windows::update::DesktopUpdate;
use crate::windows::{DesktopWindows, WorkspaceOrigin};

mod about;
#[path = "appearance.rs"]
mod appearance_page;
mod connections;
mod notifications;
mod shortcuts;
pub(crate) mod terminal;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SettingsPage {
    Connections,
    Appearance,
    Terminal,
    Notifications,
    Shortcuts,
    About,
}

pub(crate) struct SettingsView {
    pub(super) page: SettingsPage,
    pub(super) focus: FocusHandle,
    pub(super) alias_input: Entity<TextInput>,
    _alias_sub: Subscription,
    _origin_sub: Option<Subscription>,
    pub(super) windows: DesktopWindows,
    pub(super) update: Entity<DesktopUpdate>,
    pub(super) origin: Option<WorkspaceOrigin>,
    pub(super) notification_feedback: Option<String>,
    cold_snapshots: terminal::ColdSnapshotPanelState,
}

impl SettingsView {
    pub(crate) fn new(
        page: SettingsPage,
        windows: DesktopWindows,
        update: Entity<DesktopUpdate>,
        origin: Option<WorkspaceOrigin>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        let alias_input = cx.new(|cx| {
            TextInput::new(
                TextInputOptions {
                    placeholder: "OpenSSH alias".into(),
                    max_bytes: 253,
                    filter: InputFilter::SshAlias,
                    trim_on_paste: true,
                    tab_stop: true,
                    ..Default::default()
                },
                window,
                cx,
            )
        });
        let _alias_sub = cx.subscribe_in(
            &alias_input,
            window,
            |view, input, event, _window, cx| match event {
                TextInputEvent::Submit => {
                    let alias = input.read(cx).text().to_owned();
                    let Some(origin) = view.live_origin() else {
                        return;
                    };
                    let terminal = origin.window;
                    cx.defer(move |cx| {
                        let _ = terminal.update(cx, |ws, window, cx| {
                            ws.connect_host(alias, window, cx);
                        });
                    });
                }
                TextInputEvent::Changed { .. } => cx.notify(),
                TextInputEvent::Cleared | TextInputEvent::Focus => {}
            },
        );
        if let Some(origin_ref) = origin.as_ref()
            && let Some(ws) = origin_ref.view.upgrade()
        {
            ws.update(cx, |ws, cx| {
                ws.refresh_hosts(cx);
                #[cfg(windows)]
                ws.refresh_wsl(cx);
            });
            if let Some(initial) = ws.read(cx).current_ssh_alias() {
                alias_input.update(cx, |input, cx| input.set_text(initial, cx));
            }
        }
        let _origin_sub = origin.as_ref().and_then(|o| o.view.upgrade()).map(|ws| {
            cx.observe(&ws, |view, _, cx| {
                if view.page == SettingsPage::Terminal {
                    view.refresh_cold_snapshot_settings(false, cx);
                    cx.notify();
                } else if view.page == SettingsPage::Connections {
                    cx.notify();
                }
            })
        });
        window.focus(&focus, cx);
        let mut view = Self {
            page,
            focus,
            alias_input,
            _alias_sub,
            _origin_sub,
            windows,
            update,
            origin,
            notification_feedback: None,
            cold_snapshots: terminal::ColdSnapshotPanelState::default(),
        };
        if page == SettingsPage::Terminal {
            view.refresh_cold_snapshot_settings(false, cx);
        }
        view
    }

    pub(super) fn live_origin(&self) -> Option<WorkspaceOrigin> {
        if let Some(origin) = self.origin.as_ref()
            && origin.view.upgrade().is_some()
        {
            Some(origin.clone())
        } else {
            self.windows.fallback_workspace_origin()
        }
    }

    pub(crate) fn set_target(
        &mut self,
        page: SettingsPage,
        origin: Option<WorkspaceOrigin>,
        cx: &mut Context<Self>,
    ) {
        self.page = page;
        if let Some(origin_ref) = origin.as_ref()
            && let Some(ws) = origin_ref.view.upgrade()
        {
            ws.update(cx, |ws, cx| {
                ws.refresh_hosts(cx);
                #[cfg(windows)]
                ws.refresh_wsl(cx);
            });
            let initial = ws.read(cx).current_ssh_alias().unwrap_or_default();
            self.alias_input
                .update(cx, |input, cx| input.set_text(initial, cx));
        }
        self._origin_sub = origin.as_ref().and_then(|o| o.view.upgrade()).map(|ws| {
            cx.observe(&ws, |view, _, cx| {
                if view.page == SettingsPage::Terminal {
                    view.refresh_cold_snapshot_settings(false, cx);
                    cx.notify();
                } else if view.page == SettingsPage::Connections {
                    cx.notify();
                }
            })
        });
        self.origin = origin;
        if page == SettingsPage::Terminal {
            self.refresh_cold_snapshot_settings(false, cx);
        }
        cx.notify();
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if appearance::terminal_shortcut(event, window, cx) {
            return;
        }
        if self.alias_input.read(cx).is_composing() {
            return;
        }
        let key = &event.keystroke;
        if key.key == "escape" {
            self.windows.close_window(window, cx);
            if let Some(origin) = self.live_origin() {
                let terminal = origin.window;
                cx.defer(move |cx| {
                    let _ = terminal.update(cx, |view, window, cx| {
                        window.activate_window();
                        view.focus_terminal(window, cx);
                    });
                });
            }
            cx.stop_propagation();
            return;
        }
        if key.key == "tab" {
            if key.modifiers.shift {
                window.focus_prev(cx);
            } else {
                window.focus_next(cx);
            }
            cx.stop_propagation();
        }
    }
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        window.set_rem_size(cx.global::<Appearance>().rem_size());
        let theme = cx.global::<Appearance>().palette();
        let pages = [
            (SettingsPage::Connections, "Connections"),
            (SettingsPage::Appearance, "Appearance"),
            (SettingsPage::Terminal, "Terminal"),
            (SettingsPage::Notifications, "Notifications"),
            (SettingsPage::Shortcuts, "Shortcuts"),
            (SettingsPage::About, "About"),
        ];
        let root = div()
            .id("management-window")
            .font(crate::config::desktop_font::with_symbols(".SystemUIFont"))
            .track_focus(&self.focus)
            .tab_group()
            .capture_key_down(cx.listener(Self::key_down));
        #[cfg(target_os = "macos")]
        let root = crate::platform::macos::attach_window_actions(root, self.windows.clone());
        root.flex()
            .flex_row()
            .size_full()
            .bg(rgb(theme.background))
            .text_color(rgb(theme.text))
            .text_size(ui_px(13.))
            .child(
                div()
                    .w(ui_px(184.))
                    .flex_none()
                    .h_full()
                    .p(ui_px(12.))
                    .border_r_1()
                    .border_color(rgb(theme.border))
                    .flex()
                    .flex_col()
                    .gap(ui_px(6.))
                    .child(
                        div()
                            .px(ui_px(8.))
                            .py(ui_px(6.))
                            .text_size(ui_px(11.))
                            .text_color(rgb(theme.muted))
                            .child("SETTINGS"),
                    )
                    .children(pages.into_iter().map(|(page, label)| {
                        button(
                            format!("settings-page-{label}"),
                            label,
                            self.page == page,
                            theme,
                        )
                        .on_click(cx.listener(
                            move |view, _, window, cx| {
                                view.page = page;
                                if page == SettingsPage::Terminal {
                                    view.refresh_cold_snapshot_settings(false, cx);
                                }
                                window.focus(&view.focus, cx);
                                cx.notify();
                            },
                        ))
                    })),
            )
            .child(
                div()
                    .id("settings-content")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .overflow_y_scroll()
                    .p(ui_px(24.))
                    .child(match self.page {
                        SettingsPage::Connections => self.connections_section(cx),
                        SettingsPage::Appearance => self.appearance_settings(cx),
                        SettingsPage::Terminal => self.terminal_settings(cx),
                        SettingsPage::Notifications => self.notification_settings(cx),
                        SettingsPage::Shortcuts => shortcuts::shortcuts(theme),
                        SettingsPage::About => self.about_settings(theme),
                    }),
            )
    }
}

pub(super) fn settings_page(title: &'static str) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(ui_px(18.))
        .w_full()
        .max_w(ui_px(560.))
        .child(div().text_size(ui_px(17.)).child(title))
}

pub(super) fn description(text: impl Into<SharedString>, theme: ThemePalette) -> Div {
    div()
        .text_size(ui_px(12.))
        .text_color(rgb(theme.muted))
        .child(text.into())
}
