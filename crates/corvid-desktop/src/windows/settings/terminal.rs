use std::time::Duration;

use corvid_async::oneshot;
use corvid_client::ControlEndpoint;
use corvid_protocol::ProtocolFault;
use corvid_protocol::wire::{SnapshotPolicyConfig, SnapshotPolicyState};
use gpui::{Context, Div, ParentElement, StatefulInteractiveElement, Styled, div, rgb};

use super::{SettingsView, description, settings_page};
use crate::config::appearance::{Appearance, ThemePalette, ui_px};
use crate::config::terminal_fonts::TerminalFonts;
use crate::ui::widgets::button;

const TTL_PRESETS: &[(u32, &str)] = &[(24, "24 hours"), (168, "7 days"), (720, "30 days")];
const SNAPSHOT_RPC_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Default)]
pub(in crate::windows::settings) struct ColdSnapshotPanelState {
    next_request_id: u64,
    target_key: Option<String>,
    target_label: String,
    loading: bool,
    saving: bool,
    direct_mode: bool,
    unsupported: bool,
    policy_state: Option<SnapshotPolicyState>,
    error: Option<String>,
    feedback: Option<String>,
}

enum SnapshotTarget {
    DirectMode,
    Daemon {
        endpoint: ControlEndpoint,
        label: String,
        key: String,
    },
    Unavailable,
}

impl SettingsView {
    pub(super) fn terminal_settings(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.global::<Appearance>().palette();
        let origin = self.live_origin();
        let zoomed = origin
            .as_ref()
            .and_then(|o| o.view.upgrade())
            .is_some_and(|ws| ws.read(cx).zoom_pane);
        let zoom_label = if zoomed {
            "Show all split panes"
        } else {
            "Zoom active pane"
        };
        let zoom_button = button("toggle-zoom-pane", zoom_label, zoomed, theme);
        let zoom_button = if origin.is_some() {
            zoom_button.on_click(cx.listener(|view, _, _, cx| {
                let Some(origin) = view.live_origin() else {
                    return;
                };
                let terminal = origin.window;
                cx.defer(move |cx| {
                    let _ = terminal.update(cx, |ws, window, cx| {
                        ws.toggle_zoom(window, cx);
                    });
                });
            }))
        } else {
            zoom_button.opacity(0.45).cursor_default()
        };
        settings_page("Terminal")
            .child(zoom_button)
            .child(terminal_clipboard_settings(theme, cx))
            .child(terminal_font_settings(theme, cx))
            .child(self.cold_snapshot_settings_card(theme, cx))
            .child(description(
                "Terminal preferences apply across Corvid windows and persist locally.",
                theme,
            ))
    }

    pub(super) fn refresh_cold_snapshot_settings(&mut self, force: bool, cx: &mut Context<Self>) {
        match self.resolve_snapshot_target(cx) {
            SnapshotTarget::DirectMode => {
                if !force
                    && self.cold_snapshots.direct_mode
                    && self.cold_snapshots.target_key.as_deref() == Some("direct")
                {
                    return;
                }
                self.cold_snapshots.next_request_id =
                    self.cold_snapshots.next_request_id.wrapping_add(1);
                self.cold_snapshots.target_key = Some(String::from("direct"));
                self.cold_snapshots.target_label = String::from("Direct Mode");
                self.cold_snapshots.loading = false;
                self.cold_snapshots.saving = false;
                self.cold_snapshots.direct_mode = true;
                self.cold_snapshots.unsupported = false;
                self.cold_snapshots.policy_state = None;
                self.cold_snapshots.error = None;
                self.cold_snapshots.feedback = None;
                cx.notify();
            }
            SnapshotTarget::Unavailable => {
                self.cold_snapshots.loading = false;
                self.cold_snapshots.direct_mode = false;
                self.cold_snapshots.policy_state = None;
                self.cold_snapshots.target_key = None;
                self.cold_snapshots.target_label = String::from("No daemon host");
                self.cold_snapshots.error = Some(String::from(
                    "Connect to a local or remote daemon workspace to configure cold snapshots.",
                ));
                cx.notify();
            }
            SnapshotTarget::Daemon {
                endpoint,
                label,
                key,
            } => {
                let same_target = self.cold_snapshots.target_key.as_deref() == Some(key.as_str());
                if !force
                    && same_target
                    && (self.cold_snapshots.loading
                        || self.cold_snapshots.policy_state.is_some()
                        || self.cold_snapshots.unsupported
                        || self.cold_snapshots.error.is_some())
                {
                    return;
                }
                self.cold_snapshots.next_request_id =
                    self.cold_snapshots.next_request_id.wrapping_add(1);
                let request_id = self.cold_snapshots.next_request_id;
                if !same_target {
                    self.cold_snapshots.policy_state = None;
                    self.cold_snapshots.feedback = None;
                }
                self.cold_snapshots.target_key = Some(key);
                self.cold_snapshots.target_label = label;
                self.cold_snapshots.direct_mode = false;
                self.cold_snapshots.unsupported = false;
                self.cold_snapshots.loading = true;
                self.cold_snapshots.error = None;
                cx.notify();

                let (send, receive) = oneshot::channel();
                if let Err(error) = crate::connection::inventory_runtime::start(
                    "corvid-desktop-snapshot-policy",
                    move || async move {
                        let outcome = match crate::connection::inventory_runtime::timeout(
                            SNAPSHOT_RPC_TIMEOUT,
                            endpoint.snapshot_policy(),
                        )
                        .await
                        {
                            Ok(result) => result.map_err(|error| {
                                let unsupported = is_unsupported_capability_error(&error);
                                (
                                    crate::error_format::format_desktop_error(&error),
                                    unsupported,
                                )
                            }),
                            Err(_) => Err((
                                String::from("Timed out loading cold snapshot settings."),
                                false,
                            )),
                        };
                        let _ = send.send(outcome);
                    },
                ) {
                    self.cold_snapshots.loading = false;
                    self.cold_snapshots.error =
                        Some(format!("Failed to start snapshot settings worker: {error}"));
                    cx.notify();
                    return;
                }

                cx.spawn(async move |view, cx| {
                    let outcome = receive.await;
                    let _ = view.update(cx, |view, cx| {
                        if view.cold_snapshots.next_request_id != request_id {
                            return;
                        }
                        view.cold_snapshots.loading = false;
                        match outcome {
                            Ok(Ok(state)) => {
                                view.cold_snapshots.policy_state = Some(state);
                                view.cold_snapshots.unsupported = false;
                                view.cold_snapshots.error = None;
                            }
                            Ok(Err((_, true))) => {
                                view.cold_snapshots.policy_state = None;
                                view.cold_snapshots.unsupported = true;
                                view.cold_snapshots.error = None;
                            }
                            Ok(Err((message, false))) => {
                                view.cold_snapshots.error = Some(message);
                            }
                            Err(_) => {
                                view.cold_snapshots.error =
                                    Some(String::from("Snapshot settings request was canceled."));
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
        }
    }

    fn update_cold_snapshot_policy(
        &mut self,
        next: SnapshotPolicyConfig,
        feedback: String,
        cx: &mut Context<Self>,
    ) {
        let SnapshotTarget::Daemon { endpoint, .. } = self.resolve_snapshot_target(cx) else {
            return;
        };
        if self.cold_snapshots.saving {
            return;
        }
        self.cold_snapshots.next_request_id = self.cold_snapshots.next_request_id.wrapping_add(1);
        let request_id = self.cold_snapshots.next_request_id;
        self.cold_snapshots.saving = true;
        self.cold_snapshots.error = None;
        self.cold_snapshots.feedback = None;
        cx.notify();

        let (send, receive) = oneshot::channel();
        if let Err(error) = crate::connection::inventory_runtime::start(
            "corvid-desktop-set-snapshot-policy",
            move || async move {
                let outcome = match crate::connection::inventory_runtime::timeout(
                    SNAPSHOT_RPC_TIMEOUT,
                    endpoint.set_snapshot_policy(next),
                )
                .await
                {
                    Ok(result) => {
                        result.map_err(|error| crate::error_format::format_desktop_error(&error))
                    }
                    Err(_) => Err(String::from("Timed out saving cold snapshot settings.")),
                };
                let _ = send.send(outcome);
            },
        ) {
            self.cold_snapshots.saving = false;
            self.cold_snapshots.error =
                Some(format!("Failed to start snapshot policy worker: {error}"));
            cx.notify();
            return;
        }

        cx.spawn(async move |view, cx| {
            let outcome = receive.await;
            let _ = view.update(cx, |view, cx| {
                if view.cold_snapshots.next_request_id != request_id {
                    return;
                }
                view.cold_snapshots.saving = false;
                match outcome {
                    Ok(Ok(state)) => {
                        view.cold_snapshots.policy_state = Some(state);
                        view.cold_snapshots.feedback = Some(feedback);
                    }
                    Ok(Err(message)) => {
                        view.cold_snapshots.error = Some(message);
                    }
                    Err(_) => {
                        view.cold_snapshots.error =
                            Some(String::from("Snapshot settings update was canceled."));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn clear_all_cold_snapshots(&mut self, cx: &mut Context<Self>) {
        let SnapshotTarget::Daemon { endpoint, .. } = self.resolve_snapshot_target(cx) else {
            return;
        };
        if self.cold_snapshots.saving {
            return;
        }
        self.cold_snapshots.next_request_id = self.cold_snapshots.next_request_id.wrapping_add(1);
        let request_id = self.cold_snapshots.next_request_id;
        self.cold_snapshots.saving = true;
        self.cold_snapshots.error = None;
        self.cold_snapshots.feedback = None;
        cx.notify();

        let (send, receive) = oneshot::channel();
        if let Err(error) = crate::connection::inventory_runtime::start(
            "corvid-desktop-clear-all-snapshots",
            move || async move {
                let outcome = match crate::connection::inventory_runtime::timeout(
                    SNAPSHOT_RPC_TIMEOUT,
                    async {
                        let cleared = endpoint.clear_snapshots(None).await?;
                        let refreshed = endpoint.snapshot_policy().await?;
                        Ok::<_, anyhow::Error>((cleared, refreshed))
                    },
                )
                .await
                {
                    Ok(result) => {
                        result.map_err(|error| crate::error_format::format_desktop_error(&error))
                    }
                    Err(_) => Err(String::from("Timed out clearing saved snapshots.")),
                };
                let _ = send.send(outcome);
            },
        ) {
            self.cold_snapshots.saving = false;
            self.cold_snapshots.error =
                Some(format!("Failed to start snapshot cleanup worker: {error}"));
            cx.notify();
            return;
        }

        cx.spawn(async move |view, cx| {
            let outcome = receive.await;
            let _ = view.update(cx, |view, cx| {
                if view.cold_snapshots.next_request_id != request_id {
                    return;
                }
                view.cold_snapshots.saving = false;
                match outcome {
                    Ok(Ok((cleared, state))) => {
                        view.cold_snapshots.policy_state = Some(state);
                        let noun = if cleared.removed_count == 1 {
                            "snapshot"
                        } else {
                            "snapshots"
                        };
                        view.cold_snapshots.feedback = Some(format!(
                            "Cleared {} saved {noun} ({}).",
                            cleared.removed_count,
                            format_bytes(cleared.freed_bytes),
                        ));
                    }
                    Ok(Err(message)) => {
                        view.cold_snapshots.error = Some(message);
                    }
                    Err(_) => {
                        view.cold_snapshots.error =
                            Some(String::from("Snapshot clear request was canceled."));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn resolve_snapshot_target(&self, cx: &gpui::App) -> SnapshotTarget {
        if let Some(ws) = self.live_origin().and_then(|o| o.view.upgrade()) {
            let workspace = ws.read(cx);
            if workspace.is_direct_mode() {
                return SnapshotTarget::DirectMode;
            }
            if let Some((endpoint, label)) = workspace.current_daemon_endpoint() {
                let key = endpoint_target_key(&endpoint);
                return SnapshotTarget::Daemon {
                    endpoint,
                    label,
                    key,
                };
            }
            return SnapshotTarget::Unavailable;
        }
        if let Ok(runtime) = corvid_client::runtime_path(None) {
            let endpoint = ControlEndpoint::Local(runtime);
            let key = endpoint_target_key(&endpoint);
            return SnapshotTarget::Daemon {
                endpoint,
                label: String::from("Local daemon"),
                key,
            };
        }
        SnapshotTarget::Unavailable
    }

    fn cold_snapshot_settings_card(&self, theme: ThemePalette, cx: &mut Context<Self>) -> Div {
        let mut card = div()
            .flex()
            .flex_col()
            .gap(ui_px(8.))
            .p(ui_px(12.))
            .rounded_md()
            .border_1()
            .border_color(rgb(theme.border))
            .bg(rgb(theme.panel))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(ui_px(8.))
                    .child(
                        div()
                            .text_color(rgb(theme.text))
                            .child("Cold scrollback snapshots"),
                    )
                    .child(description(self.cold_snapshots.target_label.clone(), theme)),
            );

        if self.cold_snapshots.direct_mode {
            return card.child(description(
                "Cold scrollback snapshots require a Corvid daemon and are disabled in Direct Mode.",
                theme,
            ));
        }

        if self.cold_snapshots.unsupported {
            return card
                .child(description(
                    "This daemon does not support cold scrollback snapshot persistence (cold_snapshot.v1). Upgrade the daemon to enable reboot scrollback recovery.",
                    theme,
                ))
                .child(
                    button("cold-snapshots-refresh", "Retry", false, theme).on_click(
                        cx.listener(|view, _, _, cx| {
                            view.refresh_cold_snapshot_settings(true, cx);
                        }),
                    ),
                );
        }

        if self.cold_snapshots.loading && self.cold_snapshots.policy_state.is_none() {
            return card.child(description(
                "Loading cold snapshot settings from daemon...",
                theme,
            ));
        }

        if let Some(state) = &self.cold_snapshots.policy_state {
            let policy = state.policy.unwrap_or_default();
            let toggle_label = if policy.enabled && !state.locked_off {
                "Save scrollback across reboots: On"
            } else {
                "Save scrollback across reboots: Off"
            };
            let locked_or_saving = state.locked_off || self.cold_snapshots.saving;
            let mut toggle_btn = button(
                "cold-snapshots-toggle",
                toggle_label,
                policy.enabled && !state.locked_off,
                theme,
            );
            if !locked_or_saving {
                let mut next = policy;
                next.enabled = !policy.enabled;
                let msg = if next.enabled {
                    String::from("Cold scrollback persistence enabled.")
                } else {
                    String::from("Cold scrollback persistence disabled and saved files purged.")
                };
                toggle_btn = toggle_btn.on_click(cx.listener(move |view, _, _, cx| {
                    view.update_cold_snapshot_policy(next, msg.clone(), cx);
                }));
            }
            card = card.child(toggle_btn);

            if state.locked_off {
                let reason = state
                    .locked_reason
                    .as_deref()
                    .unwrap_or("Locked off by daemon configuration.");
                card = card.child(description(reason.to_owned(), theme));
            } else if policy.enabled {
                let kitty_label = if policy.include_kitty_images {
                    "Include Kitty graphics images: On"
                } else {
                    "Include Kitty graphics images: Off"
                };
                let mut kitty_btn = button(
                    "cold-snapshots-kitty",
                    kitty_label,
                    policy.include_kitty_images,
                    theme,
                );
                if !self.cold_snapshots.saving {
                    let mut next = policy;
                    next.include_kitty_images = !policy.include_kitty_images;
                    let msg = if next.include_kitty_images {
                        String::from("Kitty graphics images will be saved in snapshots.")
                    } else {
                        String::from("Kitty graphics images will be stripped from saved snapshots.")
                    };
                    kitty_btn = kitty_btn.on_click(cx.listener(move |view, _, _, cx| {
                        view.update_cold_snapshot_policy(next, msg.clone(), cx);
                    }));
                }
                card = card.child(kitty_btn);

                card = card.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(ui_px(6.))
                        .child(description("Retention:", theme))
                        .children(TTL_PRESETS.iter().map(|&(hours, label)| {
                            let active = policy.ttl_hours == hours;
                            let mut preset_btn =
                                button(format!("cold-snapshots-ttl-{hours}"), label, active, theme);
                            if !self.cold_snapshots.saving && !active {
                                let mut next = policy;
                                next.ttl_hours = hours;
                                preset_btn =
                                    preset_btn.on_click(cx.listener(move |view, _, _, cx| {
                                        view.update_cold_snapshot_policy(
                                            next,
                                            format!("Retention set to {label}."),
                                            cx,
                                        );
                                    }));
                            }
                            preset_btn
                        })),
                );
            }

            card = card.child(description(format_storage_summary(state), theme));

            let mut actions = div().flex().flex_wrap().gap(ui_px(8.));
            if state.stored_panes > 0 {
                let mut clear_btn = button(
                    "cold-snapshots-clear-all",
                    "Clear all saved snapshots",
                    false,
                    theme,
                );
                if !self.cold_snapshots.saving {
                    clear_btn = clear_btn.on_click(cx.listener(|view, _, _, cx| {
                        view.clear_all_cold_snapshots(cx);
                    }));
                }
                actions = actions.child(clear_btn);
            }
            let mut refresh_btn = button("cold-snapshots-refresh", "Refresh", false, theme);
            if !self.cold_snapshots.loading && !self.cold_snapshots.saving {
                refresh_btn = refresh_btn.on_click(cx.listener(|view, _, _, cx| {
                    view.refresh_cold_snapshot_settings(true, cx);
                }));
            }
            card = card.child(actions.child(refresh_btn));
        } else if self.cold_snapshots.error.is_some() {
            card = card.child(
                button("cold-snapshots-refresh", "Retry", false, theme).on_click(cx.listener(
                    |view, _, _, cx| {
                        view.refresh_cold_snapshot_settings(true, cx);
                    },
                )),
            );
        }

        if let Some(feedback) = &self.cold_snapshots.feedback {
            card = card.child(description(feedback.clone(), theme));
        }
        if let Some(error) = &self.cold_snapshots.error {
            card = card.child(description(error.clone(), theme));
        }

        card.child(description(
            "Disabled by default. Opt in to save bounded terminal scrollback locally across daemon restarts and reboots; disabling immediately deletes saved snapshot files.",
            theme,
        ))
    }
}

fn endpoint_target_key(endpoint: &ControlEndpoint) -> String {
    match endpoint {
        ControlEndpoint::Local(path) => format!("local:{}", path.display()),
        ControlEndpoint::Ssh(alias) => format!("ssh:{}", alias.as_str()),
        ControlEndpoint::Wsl(distro) => format!("wsl:{}", distro.as_str()),
    }
}

pub(crate) fn is_unsupported_capability_error(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<ProtocolFault>()
        .is_some_and(|fault| fault.code == "UnsupportedCapability")
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

pub(crate) fn format_storage_summary(state: &SnapshotPolicyState) -> String {
    let policy = state.policy.unwrap_or_default();
    let max_mb = policy.max_total_bytes / (1024 * 1024);
    let pane_word = if state.stored_panes == 1 {
        "pane"
    } else {
        "panes"
    };
    format!(
        "Stored snapshots: {} {pane_word} ({} / {max_mb} MiB budget)",
        state.stored_panes,
        format_bytes(state.stored_bytes),
    )
}

pub(crate) fn format_utc_timestamp(unix_secs: u64) -> String {
    let secs_of_day = unix_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    // Howard Hinnant's civil-from-days algorithm.
    let z = (unix_secs / 86_400) as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02} {hour:02}:{minute:02} UTC")
}

fn terminal_clipboard_settings(theme: ThemePalette, cx: &mut Context<SettingsView>) -> Div {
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
        .border_color(rgb(theme.border))
        .bg(rgb(theme.panel))
        .child(div().text_color(rgb(theme.text)).child("Clipboard"))
        .child(
            button("terminal-clipboard-write", label, enabled, theme).on_click(cx.listener(
                move |_, _, window, cx| {
                    TerminalFonts::set_clipboard_write_async(!enabled, window, cx);
                },
            )),
        )
        .child(description(
            "Programs in the focused terminal pane, including SSH sessions, can copy text to this computer.",
            theme,
        ))
}

fn terminal_font_settings(theme: ThemePalette, cx: &mut Context<SettingsView>) -> Div {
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
        .border_color(rgb(theme.border))
        .bg(rgb(theme.panel))
        .child(div().text_color(rgb(theme.text)).child("Monospace font"))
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
                        theme,
                    )
                    .on_click(cx.listener(|_, _, window, cx| {
                        TerminalFonts::set_font_async(None, window, cx);
                    })),
                )
                .children(available.into_iter().map(|family| {
                    let active = selected.as_ref() == Some(&family);
                    let next = family.clone();
                    button(format!("font-{family}"), family, active, theme).on_click(cx.listener(
                        move |_, _, window, cx| {
                            TerminalFonts::set_font_async(Some(next.clone()), window, cx);
                        },
                    ))
                })),
        )
        .child(
            div()
                .text_size(ui_px(12.))
                .text_color(rgb(theme.muted))
                .child("Only installed monospace fonts are listed."),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_utc_timestamps_bytes_and_storage_summary() {
        assert_eq!(format_utc_timestamp(0), "1970-01-01 00:00 UTC");
        assert_eq!(format_utc_timestamp(1_700_000_000), "2023-11-14 22:13 UTC");
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(2048), "2.0 KiB");
        assert_eq!(format_bytes(3 * 1024 * 1024), "3.0 MiB");

        let one = SnapshotPolicyState {
            policy: Some(SnapshotPolicyConfig {
                enabled: true,
                include_kitty_images: false,
                ttl_hours: 168,
                max_total_bytes: 64 * 1024 * 1024,
                checkpoint_interval_secs: 60,
            }),
            stored_panes: 1,
            stored_bytes: 4096,
            ..Default::default()
        };
        assert_eq!(
            format_storage_summary(&one),
            "Stored snapshots: 1 pane (4.0 KiB / 64 MiB budget)"
        );

        let two = SnapshotPolicyState {
            stored_panes: 2,
            stored_bytes: 2 * 1024 * 1024,
            ..one
        };
        assert_eq!(
            format_storage_summary(&two),
            "Stored snapshots: 2 panes (2.0 MiB / 64 MiB budget)"
        );
    }

    #[test]
    fn classifies_unsupported_capability_fault() {
        let unsupported: anyhow::Error =
            ProtocolFault::new("UnsupportedCapability", "missing capability").into();
        let other: anyhow::Error = ProtocolFault::new("DaemonUnavailable", "down").into();
        assert!(is_unsupported_capability_error(&unsupported));
        assert!(!is_unsupported_capability_error(&other));
    }
}
