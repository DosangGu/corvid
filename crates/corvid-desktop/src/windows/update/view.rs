use std::time::Duration;

use gpui::prelude::FluentBuilder;
use gpui::{
    Animation, AnimationExt, Context, Div, ParentElement, SharedString, StatefulInteractiveElement,
    Styled, div, rgb,
};

use super::{DesktopUpdate, Phase, State};
use crate::config::appearance::{Appearance, ThemePalette, ui_px};
use crate::ui::widgets::button;

impl DesktopUpdate {
    pub(crate) fn update_menu(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.global::<Appearance>().palette();
        let state = &self.state;
        let header = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(ui_px(8.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(ui_px(10.))
                    .child(gpui::img(crate::platform::app_icon::image()).size(ui_px(40.)))
                    .child(div().text_size(ui_px(17.)).child("Corvid Desktop")),
            )
            .child(
                div()
                    .text_color(rgb(theme.text))
                    .child(format!("v{}", env!("CARGO_PKG_VERSION"))),
            );
        let mut card = div()
            .flex()
            .flex_col()
            .gap(ui_px(12.))
            .p(ui_px(16.))
            .rounded_md()
            .border_1()
            .border_color(rgb(theme.border))
            .bg(rgb(theme.panel))
            .child(header)
            .child(hint(
                format!("{} · Stable channel", state.installation_label()),
                theme,
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(ui_px(10.))
                    .text_color(rgb(if state.error.is_some() {
                        theme.attention
                    } else {
                        theme.text
                    }))
                    .when(state.busy(), |row| row.child(loading_indicator(theme)))
                    .child(status(state)),
            );

        if let Some(checked) = state.last_checked.and_then(format_local_time) {
            card = card.child(hint(format!("Last checked at {checked}"), theme));
        }
        if !state.busy() {
            card = card.child(self.update_actions(theme, cx));
        }
        if !state.busy()
            && let Some(release) = &state.release
            && (state.phase == Phase::Current
                || state
                    .installation
                    .as_ref()
                    .ok()
                    .is_some_and(Option::is_some))
        {
            let url = release.url();
            card = card.child(
                button("release-notes", "View release notes ↗", false, theme)
                    .on_click(cx.listener(move |_, _, _, cx| cx.open_url(&url))),
            );
        }
        if let Some(detail) = state
            .error
            .as_ref()
            .map(|error| &error.detail)
            .or_else(|| state.installation.as_ref().err())
        {
            card = card.child(
                button(
                    "update-details",
                    if state.details_open {
                        "Hide details"
                    } else {
                        "Show details"
                    },
                    false,
                    theme,
                )
                .on_click(cx.listener(|view, _, _, cx| {
                    view.state.details_open = !view.state.details_open;
                    cx.notify();
                })),
            );
            if state.details_open {
                card = card.child(hint(wrap_detail(detail), theme));
            }
        }
        div()
            .flex()
            .flex_col()
            .gap(ui_px(12.))
            .child(card)
            .child(hint(installation_hint(state), theme))
            .child(hint(
                "Server updates are managed separately for each connection.",
                theme,
            ))
    }

    fn update_actions(&self, theme: ThemePalette, cx: &mut Context<Self>) -> Div {
        let state = &self.state;
        let mut actions = div().flex().flex_wrap().items_center().gap(ui_px(8.));
        match state.phase {
            Phase::Checking | Phase::Installing => actions,
            Phase::Ready => actions
                .child(
                    button("restart-update", "Restart to apply", true, theme).on_click(
                        cx.listener(|view, _, window, cx| {
                            view.restart_updated_desktop(window, cx);
                        }),
                    ),
                )
                .child(
                    button("defer-update", "Later", false, theme)
                        .on_click(cx.listener(|_, _, window, _| window.remove_window())),
                ),
            _ => {
                if state.phase == Phase::Available
                    && let Some(release) = &state.release
                {
                    match &state.installation {
                        Ok(Some(_)) => {
                            actions = actions.child(
                                button(
                                    "download-update",
                                    if state.error.is_some() {
                                        "Retry update"
                                    } else {
                                        "Download update"
                                    },
                                    true,
                                    theme,
                                )
                                .on_click(cx.listener(|view, _, _, cx| view.download_update(cx))),
                            );
                        }
                        _ => {
                            let url = release.url();
                            actions = actions.child(
                                button("open-update-release", "Open release ↗", true, theme)
                                    .on_click(cx.listener(move |_, _, _, cx| cx.open_url(&url))),
                            );
                        }
                    }
                }
                actions.child(
                    button(
                        "check-updates",
                        if state.error.is_some() && state.phase == Phase::Idle {
                            "Try again"
                        } else {
                            "Check for updates"
                        },
                        state.phase == Phase::Idle,
                        theme,
                    )
                    .on_click(cx.listener(|view, _, _, cx| view.check_for_updates(cx))),
                )
            }
        }
    }
}

fn hint(text: impl Into<SharedString>, theme: ThemePalette) -> Div {
    div()
        .text_size(ui_px(12.))
        .text_color(rgb(theme.muted))
        .child(text.into())
}

fn status(state: &State) -> String {
    if let Some(error) = &state.error {
        return error.summary.into();
    }
    let version = state
        .release
        .as_ref()
        .map(|release| release.version.to_string())
        .unwrap_or_default();
    match state.phase {
        Phase::Idle => "Check for a new version when you are ready.".into(),
        Phase::Checking | Phase::Installing => "Working…".into(),
        Phase::Current => "You are up to date.".into(),
        Phase::Available => format!("Version {version} is available."),
        Phase::Ready => format!("Version {version} is ready. Restart when it suits you."),
    }
}

fn installation_hint(state: &State) -> &'static str {
    if state.cleanup_pending {
        return "Update applied. Earlier Corvid sessions are still in use. Cleanup resumes automatically.";
    }
    if state.phase == Phase::Ready {
        if state
            .installation
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .is_some_and(|install| install.root.is_none())
        {
            return "Restart to open the updated managed copy. Your original portable directory is kept. Terminal jobs keep running.";
        }
        return "Restart to install the verified update and reconnect your terminal jobs. Later keeps the download ready in this session.";
    }
    match &state.installation {
        Ok(Some(install)) if install.root.is_none() => {
            "Updating installs a managed copy in Corvid's default location. Your portable copy is kept. You choose when to restart."
        }
        Ok(Some(_)) => {
            "Download and prepare the update while you work. You choose when to restart Desktop; terminal jobs keep running."
        }
        Ok(None) => {
            "Update this build using the same tool or source checkout you used to install it."
        }
        Err(_) => "Review the installation details before updating with your original installer.",
    }
}

fn loading_indicator(theme: ThemePalette) -> Div {
    let track = 72.;
    let segment = 24.;
    div()
        .relative()
        .flex_none()
        .w(ui_px(track))
        .h(ui_px(4.))
        .overflow_hidden()
        .rounded_full()
        .bg(rgb(theme.border))
        .child(
            div()
                .absolute()
                .w(ui_px(segment))
                .h_full()
                .rounded_full()
                .bg(rgb(theme.text))
                .with_animation(
                    "update-loading",
                    Animation::new(Duration::from_millis(1100)).repeat(),
                    move |bar, progress| bar.left(ui_px((track + segment) * progress - segment)),
                ),
        )
}

fn wrap_detail(detail: &str) -> String {
    let mut wrapped = String::new();
    let mut column = 0;
    for character in detail.chars().take(4096) {
        if character == '\n' || column == 48 {
            wrapped.push('\n');
            column = 0;
        }
        if character != '\n' {
            wrapped.push(character);
            column += 1;
        }
    }
    wrapped
}

fn format_local_time(time: std::time::SystemTime) -> Option<String> {
    jiff::Timestamp::try_from(time).ok().map(|timestamp| {
        let local = timestamp.to_zoned_datetime(jiff::tz::TimeZone::system());
        format!("{:02}:{:02}", local.hour(), local.minute())
    })
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::format_local_time;

    #[test]
    fn formats_local_time_as_hh_mm() {
        let formatted = format_local_time(SystemTime::UNIX_EPOCH).expect("unix epoch converts");
        let bytes = formatted.as_bytes();
        assert_eq!(bytes.len(), 5, "unexpected format: {formatted}");
        assert_eq!(bytes[2], b':', "unexpected separator: {formatted}");
        let hour: u8 = formatted[..2].parse().expect("valid hour");
        let minute: u8 = formatted[3..].parse().expect("valid minute");
        assert!(hour < 24, "hour out of range: {formatted}");
        assert!(minute < 60, "minute out of range: {formatted}");
    }
}
