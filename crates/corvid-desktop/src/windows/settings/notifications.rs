use gpui::{Context, Div, ParentElement, StatefulInteractiveElement, Styled, div, rgb};

use super::{SettingsView, description, settings_page};
use crate::config::appearance::{Appearance, ThemePalette, ui_px};
use crate::platform::notifications::{Availability, NotificationCapabilities, now_ms};
use crate::ui::widgets::button;

impl SettingsView {
    pub(super) fn notification_settings(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.global::<Appearance>().palette();
        let caps = self.windows.notification_capabilities();
        let settings = self.windows.notification_settings();
        let now = now_ms();
        let paused = settings.is_paused(now);

        let mut page = settings_page("Notifications")
            .child(status_card(caps, theme))
            .child(toggle_card(
                "Delivery",
                &[
                    (
                        "enable-notifications",
                        "OS notifications",
                        settings.enabled,
                        NotificationToggle::Enabled,
                    ),
                    (
                        "notify-terminal-osc",
                        "Terminal OSC notifications (OSC 9 / 777 / 99)",
                        settings.terminal_osc,
                        NotificationToggle::TerminalOsc,
                    ),
                    (
                        "notify-plugins",
                        "Plugin notifications",
                        settings.plugins,
                        NotificationToggle::Plugins,
                    ),
                    (
                        "notify-input",
                        "Questions and approvals",
                        settings.input,
                        NotificationToggle::Input,
                    ),
                    (
                        "notify-responses",
                        "New responses",
                        settings.responses,
                        NotificationToggle::Responses,
                    ),
                    (
                        "notify-failures",
                        "Errors",
                        settings.failures,
                        NotificationToggle::Failures,
                    ),
                ],
                caps.sound.ready().then_some(settings.sound),
                theme,
                cx,
            ))
            .child(actions_card(caps, paused, theme, cx));

        if let Some(feedback) = &self.notification_feedback {
            page = page.child(description(feedback.clone(), theme));
        }

        page.child(description(
            "OS notifications use your platform's native notification service and only send when the target pane or window is inactive.",
            theme,
        ))
    }
}

#[derive(Clone, Copy)]
enum NotificationToggle {
    Enabled,
    TerminalOsc,
    Plugins,
    Input,
    Responses,
    Failures,
    Sound,
}

fn status_card(caps: NotificationCapabilities, theme: ThemePalette) -> Div {
    let status = match caps.delivery {
        Availability::Ready => {
            if caps.activation.ready() {
                "Native OS notifications are active. Clicking a notification focuses its terminal pane."
            } else {
                "Native OS notifications are active. Click-to-focus is not advertised by this desktop environment."
            }
        }
        Availability::Starting => "Checking OS notification availability…",
        Availability::Unavailable => {
            if cfg!(target_os = "macos") {
                "OS notifications are unavailable outside Corvid.app or when disabled in System Settings."
            } else if cfg!(windows) {
                "OS notifications are disabled in Windows Settings."
            } else {
                "No org.freedesktop.Notifications service is available on the current D-Bus session."
            }
        }
        Availability::Unsupported => "Native OS notifications are unsupported on this platform.",
    };
    div()
        .flex()
        .flex_col()
        .gap(ui_px(6.))
        .p(ui_px(12.))
        .rounded_md()
        .border_1()
        .border_color(rgb(theme.border))
        .bg(rgb(theme.panel))
        .child(div().text_color(rgb(theme.text)).child("System status"))
        .child(description(status, theme))
}

fn toggle_card(
    title: &'static str,
    rows: &[(&'static str, &'static str, bool, NotificationToggle)],
    sound: Option<bool>,
    theme: ThemePalette,
    cx: &mut Context<SettingsView>,
) -> Div {
    let mut card = div()
        .flex()
        .flex_col()
        .gap(ui_px(8.))
        .p(ui_px(12.))
        .rounded_md()
        .border_1()
        .border_color(rgb(theme.border))
        .bg(rgb(theme.panel))
        .child(div().text_color(rgb(theme.text)).child(title));

    for &(id, label, enabled, toggle) in rows {
        card = card.child(toggle_button(id, label, enabled, toggle, theme, cx));
    }
    if let Some(sound_enabled) = sound {
        card = card.child(toggle_button(
            "notify-sound",
            "Play notification sound",
            sound_enabled,
            NotificationToggle::Sound,
            theme,
            cx,
        ));
    }
    card
}

fn toggle_button(
    id: &'static str,
    label: &'static str,
    enabled: bool,
    toggle: NotificationToggle,
    theme: ThemePalette,
    cx: &mut Context<SettingsView>,
) -> impl gpui::IntoElement {
    let text = format!("{label}: {}", if enabled { "On" } else { "Off" });
    button(id, text, enabled, theme).on_click(cx.listener(move |view, _, _, cx| {
        let mut next = view.windows.notification_settings();
        match toggle {
            NotificationToggle::Enabled => next.enabled = !next.enabled,
            NotificationToggle::TerminalOsc => next.terminal_osc = !next.terminal_osc,
            NotificationToggle::Plugins => next.plugins = !next.plugins,
            NotificationToggle::Input => next.input = !next.input,
            NotificationToggle::Responses => next.responses = !next.responses,
            NotificationToggle::Failures => next.failures = !next.failures,
            NotificationToggle::Sound => next.sound = !next.sound,
        }
        view.notification_feedback =
            view.windows
                .update_notification_settings(next)
                .err()
                .map(|error| {
                    format!(
                        "Could not save notification preferences: {}",
                        crate::error_format::format_desktop_error(&error)
                    )
                });
        cx.notify();
    }))
}

fn actions_card(
    caps: NotificationCapabilities,
    paused: bool,
    theme: ThemePalette,
    cx: &mut Context<SettingsView>,
) -> Div {
    let pause_label = if paused {
        "Resume notifications"
    } else {
        "Pause for 1 hour"
    };
    let mut row = div().flex().flex_wrap().gap(ui_px(8.)).child(
        button("pause-notifications", pause_label, paused, theme).on_click(cx.listener(
            move |view, _, _, cx| {
                let mut next = view.windows.notification_settings();
                let now = now_ms();
                next.paused_until_ms = if next.is_paused(now) {
                    0
                } else {
                    now.saturating_add(60 * 60 * 1000)
                };
                view.notification_feedback = view
                    .windows
                    .update_notification_settings(next)
                    .err()
                    .map(|error| {
                        format!(
                            "Could not update pause state: {}",
                            crate::error_format::format_desktop_error(&error)
                        )
                    });
                cx.notify();
            },
        )),
    );
    if caps.delivery.ready() {
        row = row.child(
            button(
                "send-test-notification",
                "Send test notification",
                false,
                theme,
            )
            .on_click(cx.listener(|view, _, _, cx| {
                view.notification_feedback = Some(match view.windows.send_test_notification() {
                    Ok(()) => "Test notification sent.".to_owned(),
                    Err(error) => format!(
                        "Could not send test notification: {}",
                        crate::error_format::sanitize_desktop_message(&error.to_string())
                    ),
                });
                cx.notify();
            })),
        );
    }
    div()
        .flex()
        .flex_col()
        .gap(ui_px(8.))
        .p(ui_px(12.))
        .rounded_md()
        .border_1()
        .border_color(rgb(theme.border))
        .bg(rgb(theme.panel))
        .child(div().text_color(rgb(theme.text)).child("Controls"))
        .child(row)
}
