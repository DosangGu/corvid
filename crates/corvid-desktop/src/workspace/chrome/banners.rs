use super::super::*;
use super::toast::{toast_action_button, toast_card, toast_dismiss_button, toast_dot};

#[derive(Clone, Debug, PartialEq, Eq)]
struct ConnectionBanner {
    message: String,
    reconnect: bool,
    attention: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(in crate::workspace) struct RestoreErrorKey {
    pub workspace_id: String,
    pub tab_id: String,
    pub pane_id: String,
    pub message: String,
}

fn connection_banner_state(host_switching: bool, ui: Option<&Ui>) -> Option<ConnectionBanner> {
    if host_switching {
        return Some(ConnectionBanner {
            message: "Switching connection…".into(),
            reconnect: false,
            attention: false,
        });
    }
    let ui = ui?;
    if ui.ssh_offline {
        return Some(ConnectionBanner {
            message: if ui.message.is_empty() {
                "SSH connection lost.".into()
            } else {
                ui.message.clone()
            },
            reconnect: !ui.changing,
            attention: true,
        });
    }
    if ui.connected && ui.inventory_offline {
        return Some(ConnectionBanner {
            message: "Workspace updates stopped. The terminal is still connected.".into(),
            reconnect: true,
            attention: true,
        });
    }
    if ui.reconnecting {
        return Some(ConnectionBanner {
            message: if ui.message.is_empty() {
                "Reconnecting to the existing Corvid terminal…".into()
            } else {
                ui.message.clone()
            },
            reconnect: false,
            attention: false,
        });
    }
    if !ui.connected && !ui.message.is_empty() {
        return Some(ConnectionBanner {
            message: ui.message.clone(),
            reconnect: false,
            attention: true,
        });
    }
    None
}

pub(super) fn restore_error_entries(
    ui: &Ui,
    zoom_pane: bool,
    dismissed: &std::collections::HashSet<RestoreErrorKey>,
) -> Vec<(RestoreErrorKey, ViewSelection, String)> {
    let Some(inventory) = ui.inventory.as_ref() else {
        return Vec::new();
    };
    ui.restore_results
        .iter()
        .filter_map(|result| {
            let target = result.location.as_ref()?;
            let error = result.error.as_ref()?;
            let shown_in_pane = !(zoom_pane && ui.connected)
                && ui.selected.as_ref().is_some_and(|view| {
                    view.workspace_id == target.workspace_id && view.tab_id == target.tab_id
                });
            if inventory.live(target) || shown_in_pane {
                return None;
            }
            let key = RestoreErrorKey {
                workspace_id: target.workspace_id.clone(),
                tab_id: target.tab_id.clone(),
                pane_id: target.pane_id.clone(),
                message: error.message.clone(),
            };
            if dismissed.contains(&key) {
                return None;
            }
            let tab = inventory
                .workspaces
                .iter()
                .find(|workspace| workspace.workspace_id == target.workspace_id)?
                .tabs
                .iter()
                .find(|tab| tab.tab_id == target.tab_id)?;
            let ordinal = tab
                .nodes
                .iter()
                .filter_map(|node| match &node.body {
                    Some(Node::PaneId(id)) => Some(id),
                    _ => None,
                })
                .position(|id| id == &target.pane_id)?
                + 1;
            Some((
                key,
                target.clone(),
                format!(
                    "{} · Pane {ordinal}: {}",
                    corvid_core::layout::clean_title(&tab.label),
                    crate::error_format::sanitize_desktop_message(&error.message)
                ),
            ))
        })
        .collect()
}

impl WorkspaceView {
    pub(super) fn connection_toast(
        &self,
        ui: Option<&Ui>,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let banner = connection_banner_state(self.host_switch.is_some(), ui)?;
        let theme = cx.global::<Appearance>().palette();
        let (border_color, dot_color) = if banner.attention {
            (theme.attention, theme.attention)
        } else {
            (theme.active_border, theme.accent)
        };
        Some(
            toast_card("connection-banner", border_color, theme)
                .flex()
                .flex_col()
                .gap(ui_px(8.))
                .child(
                    div()
                        .flex()
                        .items_start()
                        .gap(ui_px(10.))
                        .child(toast_dot(dot_color))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(ui_px(12.))
                                .text_color(rgb(theme.text))
                                .child(banner.message),
                        ),
                )
                .when(banner.reconnect, |card| {
                    card.child(div().flex().justify_end().child(
                        toast_action_button("reconnect-ssh", "Reconnect", true, theme).on_click(
                            cx.listener(|view, _, window, cx| view.reconnect_ssh(window, cx)),
                        ),
                    ))
                }),
        )
    }

    pub(super) fn restore_errors_toast(
        &self,
        ui: &Ui,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let entries = restore_error_entries(ui, self.zoom_pane, &self.dismissed_restore_errors);
        if entries.is_empty() {
            return None;
        }
        let dismiss_keys: Vec<_> = entries.iter().map(|(key, _, _)| key.clone()).collect();
        let theme = cx.global::<Appearance>().palette();
        Some(
            toast_card("restore-errors", theme.attention, theme)
                .flex()
                .flex_col()
                .gap(ui_px(8.))
                .child(
                    div()
                        .flex()
                        .items_start()
                        .gap(ui_px(10.))
                        .child(toast_dot(theme.attention))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(ui_px(12.))
                                .text_color(rgb(theme.text))
                                .child("Session restore failed"),
                        )
                        .child(
                            toast_dismiss_button("dismiss-restore-errors", theme).on_click(
                                cx.listener(move |view, _, _, cx| {
                                    view.dismissed_restore_errors
                                        .extend(dismiss_keys.iter().cloned());
                                    cx.notify();
                                }),
                            ),
                        ),
                )
                .child(
                    div()
                        .id("restore-errors-list")
                        .flex()
                        .flex_col()
                        .max_h(ui_px(160.))
                        .overflow_y_scroll()
                        .gap(ui_px(6.))
                        .children(entries.into_iter().map(|(_, target, message)| {
                            let retry = target.clone();
                            div()
                                .flex()
                                .items_center()
                                .gap(ui_px(8.))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(ui_px(12.))
                                        .text_color(rgb(theme.muted))
                                        .child(message),
                                )
                                .when(!ui.changing, |row| {
                                    row.child(
                                        div()
                                            .flex()
                                            .flex_none()
                                            .items_center()
                                            .gap(ui_px(6.))
                                            .child(
                                                toast_action_button(
                                                    format!("retry-{}", target.pane_id),
                                                    "Retry",
                                                    false,
                                                    theme,
                                                )
                                                .on_click(cx.listener(
                                                    move |view, _, window, cx| {
                                                        view.restore_sessions(
                                                            retry.clone(),
                                                            true,
                                                            None,
                                                            window,
                                                            cx,
                                                        );
                                                    },
                                                )),
                                            )
                                            .child(
                                                toast_action_button(
                                                    format!("shell-{}", target.pane_id),
                                                    "Open shell",
                                                    false,
                                                    theme,
                                                )
                                                .on_click(cx.listener(
                                                    move |view, _, window, cx| {
                                                        view.select(
                                                            target.clone(),
                                                            true,
                                                            window,
                                                            cx,
                                                        );
                                                    },
                                                )),
                                            ),
                                    )
                                })
                        })),
                ),
        )
    }

    pub(super) fn legacy_host_toast(
        &self,
        ui: &Ui,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        if ui.direct_mode {
            return None;
        }
        let (terminal_id, host_version, location) =
            active_outdated_terminal(ui, &self.dismissed_legacy_hosts)?;
        let label = match host_version {
            Some(version) => format!(
                "Legacy terminal host (v{version}) — restart pane to enable latest features"
            ),
            None => "Legacy terminal host — restart pane to enable latest features".to_owned(),
        };
        let dismiss_id = terminal_id;
        let theme = cx.global::<Appearance>().palette();
        Some(
            toast_card("legacy-host-banner", theme.active_border, theme)
                .flex()
                .flex_col()
                .gap(ui_px(8.))
                .child(
                    div()
                        .flex()
                        .items_start()
                        .gap(ui_px(10.))
                        .child(toast_dot(theme.accent))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(ui_px(12.))
                                .text_color(rgb(theme.text))
                                .child(label),
                        )
                        .child(
                            toast_dismiss_button("dismiss-legacy-host-banner", theme).on_click(
                                cx.listener(move |view, _, _, cx| {
                                    view.dismissed_legacy_hosts.insert(dismiss_id.clone());
                                    cx.notify();
                                }),
                            ),
                        ),
                )
                .when(ui.can_restart(), |card| {
                    card.child(
                        div().flex().justify_end().child(
                            toast_action_button("restart-legacy-pane", "Restart pane", true, theme)
                                .on_click(cx.listener(move |view, _, window, cx| {
                                    view.confirm_restart_panes(
                                        "Restart this pane with the updated terminal host?",
                                        vec![location.clone()],
                                        window,
                                        cx,
                                    );
                                })),
                        ),
                    )
                }),
        )
    }
}

pub(super) fn active_outdated_terminal(
    ui: &Ui,
    dismissed: &std::collections::HashSet<String>,
) -> Option<(String, Option<String>, ViewSelection)> {
    if !ui.connected || !ui.inventory_ready {
        return None;
    }
    let selected = ui.selected.as_ref()?;
    let inventory = ui.inventory.as_ref()?;
    let terminal = inventory.terminals.iter().find(|terminal| {
        terminal.host_outdated
            && terminal.exit_status.is_none()
            && terminal
                .location
                .as_ref()
                .is_some_and(|location| location == selected)
    })?;
    if dismissed.contains(&terminal.terminal_id) {
        return None;
    }
    Some((
        terminal.terminal_id.clone(),
        terminal.host_version.clone(),
        selected.clone(),
    ))
}

pub(super) fn outdated_locations_in_workspace(ui: &Ui, workspace_id: &str) -> Vec<ViewSelection> {
    let Some(inventory) = ui
        .inventory
        .as_ref()
        .filter(|_| ui.connected && ui.inventory_ready)
    else {
        return Vec::new();
    };
    inventory
        .terminals
        .iter()
        .filter(|terminal| terminal.host_outdated && terminal.exit_status.is_none())
        .filter_map(|terminal| {
            terminal
                .location
                .as_ref()
                .filter(|location| location.workspace_id == workspace_id)
                .cloned()
        })
        .collect()
}

#[cfg(test)]
pub(in crate::workspace) fn test_ui(connected: bool, direct_mode: bool, message: &str) -> Ui {
    Ui {
        restore_supported: false,
        recovery_supported: false,
        restore_results: Vec::new(),
        restore_unavailable: false,
        create_view_launch_supported: false,
        plugin_panes_supported: false,
        host_id: None,
        epoch: None,
        endpoint: None,
        terminal_id: None,
        selected: None,
        inventory: None,
        inventory_ready: true,
        message: message.into(),
        connected,
        changing: false,
        restart_supported: true,
        session_clients_supported: false,
        closed_view: false,
        reconnecting: false,
        ssh_offline: false,
        reconnect_target: None,
        inventory_offline: false,
        remote_host: None,
        daemon_upgrade_available: None,
        direct_mode,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_banner_hides_view_change_and_inventory_sync_and_surfaces_degraded_states() {
        assert_eq!(
            connection_banner_state(true, None),
            Some(ConnectionBanner {
                message: "Switching connection…".into(),
                reconnect: false,
                attention: false,
            })
        );

        let mut changing = test_ui(true, false, "Attached to Corvid daemon");
        changing.changing = true;
        assert_eq!(connection_banner_state(false, Some(&changing)), None);

        let mut syncing = test_ui(true, false, "Attached to Corvid daemon");
        syncing.inventory_ready = false;
        assert_eq!(connection_banner_state(false, Some(&syncing)), None);

        assert_eq!(
            connection_banner_state(false, Some(&test_ui(true, true, "Temporary warning"))),
            None
        );

        let mut inv_offline = test_ui(true, false, "Attached to Corvid daemon");
        inv_offline.inventory_offline = true;
        assert_eq!(
            connection_banner_state(false, Some(&inv_offline)),
            Some(ConnectionBanner {
                message: "Workspace updates stopped. The terminal is still connected.".into(),
                reconnect: true,
                attention: true,
            })
        );

        let mut ssh_offline = test_ui(false, false, "SSH disconnected");
        ssh_offline.ssh_offline = true;
        assert_eq!(
            connection_banner_state(false, Some(&ssh_offline)),
            Some(ConnectionBanner {
                message: "SSH disconnected".into(),
                reconnect: true,
                attention: true,
            })
        );

        let mut reconnecting = test_ui(
            false,
            false,
            "Reconnecting to the existing Corvid terminal…",
        );
        reconnecting.reconnecting = true;
        assert_eq!(
            connection_banner_state(false, Some(&reconnecting)),
            Some(ConnectionBanner {
                message: "Reconnecting to the existing Corvid terminal…".into(),
                reconnect: false,
                attention: false,
            })
        );

        assert_eq!(
            connection_banner_state(
                false,
                Some(&test_ui(false, true, "Direct terminal closed."))
            ),
            Some(ConnectionBanner {
                message: "Direct terminal closed.".into(),
                reconnect: false,
                attention: true,
            })
        );
    }

    #[test]
    fn outdated_terminal_detection_respects_per_terminal_dismissal_and_workspace_scope() {
        let mut ui = test_ui(true, false, "");
        let sel1 = ViewSelection {
            workspace_id: "w1".into(),
            tab_id: "t1".into(),
            pane_id: "p1".into(),
        };
        let sel2 = ViewSelection {
            workspace_id: "w1".into(),
            tab_id: "t2".into(),
            pane_id: "p2".into(),
        };
        let other_ws = ViewSelection {
            workspace_id: "w2".into(),
            tab_id: "t3".into(),
            pane_id: "p3".into(),
        };
        ui.selected = Some(sel1.clone());
        ui.inventory = Some(Arc::new(Inventory {
            terminals: vec![
                corvid_protocol::wire::TerminalState {
                    terminal_id: "term-old-1".into(),
                    location: Some(sel1.clone()),
                    host_version: Some("0.8.2".into()),
                    host_outdated: true,
                    ..Default::default()
                },
                corvid_protocol::wire::TerminalState {
                    terminal_id: "term-old-2".into(),
                    location: Some(sel2.clone()),
                    host_version: None,
                    host_outdated: true,
                    ..Default::default()
                },
                corvid_protocol::wire::TerminalState {
                    terminal_id: "term-other-ws".into(),
                    location: Some(other_ws),
                    host_version: Some("0.8.2".into()),
                    host_outdated: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        }));

        let mut dismissed = std::collections::HashSet::new();
        assert_eq!(
            active_outdated_terminal(&ui, &dismissed),
            Some(("term-old-1".into(), Some("0.8.2".into()), sel1.clone()))
        );
        assert_eq!(outdated_locations_in_workspace(&ui, "w1"), vec![sel1, sel2]);

        dismissed.insert("term-old-1".into());
        assert_eq!(active_outdated_terminal(&ui, &dismissed), None);
    }

    #[test]
    fn restore_error_entries_respects_live_shown_and_dismissed_state() {
        let sel1 = ViewSelection {
            workspace_id: "w1".into(),
            tab_id: "t1".into(),
            pane_id: "p1".into(),
        };
        let sel2 = ViewSelection {
            workspace_id: "w1".into(),
            tab_id: "t2".into(),
            pane_id: "p2".into(),
        };
        let sel2_live = ViewSelection {
            workspace_id: "w1".into(),
            tab_id: "t2".into(),
            pane_id: "p3".into(),
        };
        let mut ui = test_ui(true, false, "");
        ui.selected = Some(sel1.clone());
        ui.inventory = Some(Arc::new(Inventory {
            workspaces: vec![corvid_protocol::wire::WorkspaceState {
                workspace_id: "w1".into(),
                label: "Work".into(),
                tabs: vec![
                    corvid_protocol::wire::TabState {
                        tab_id: "t1".into(),
                        label: "First".into(),
                        nodes: vec![corvid_protocol::wire::LayoutNodeState {
                            body: Some(Node::PaneId("p1".into())),
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                    corvid_protocol::wire::TabState {
                        tab_id: "t2".into(),
                        label: "Second".into(),
                        nodes: vec![
                            corvid_protocol::wire::LayoutNodeState {
                                body: Some(Node::PaneId("p2".into())),
                                ..Default::default()
                            },
                            corvid_protocol::wire::LayoutNodeState {
                                body: Some(Node::PaneId("p3".into())),
                                ..Default::default()
                            },
                        ],
                        ..Default::default()
                    },
                ],
            }],
            terminals: vec![corvid_protocol::wire::TerminalState {
                terminal_id: "term-3".into(),
                location: Some(sel2_live.clone()),
                ..Default::default()
            }],
            ..Default::default()
        }));
        ui.restore_results = vec![
            corvid_protocol::wire::PaneRestoreResult {
                location: Some(sel1.clone()),
                error: Some(corvid_protocol::wire::RpcError {
                    message: "exit 1".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            corvid_protocol::wire::PaneRestoreResult {
                location: Some(sel2.clone()),
                error: Some(corvid_protocol::wire::RpcError {
                    message: "exit 2".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            corvid_protocol::wire::PaneRestoreResult {
                location: Some(sel2_live),
                error: Some(corvid_protocol::wire::RpcError {
                    message: "stale".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        ];

        let mut dismissed = std::collections::HashSet::new();
        // When not zoomed, `sel1` is shown in-pane, `sel2_live` is live, so only `sel2` surfaces.
        let entries = restore_error_entries(&ui, false, &dismissed);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].1, sel2);
        assert_eq!(entries[0].2, "Second · Pane 1: exit 2");

        // When zoomed while connected, active pane error also surfaces.
        let zoomed_entries = restore_error_entries(&ui, true, &dismissed);
        assert_eq!(zoomed_entries.len(), 2);

        // Dismissing excludes that exact error key...
        dismissed.insert(entries[0].0.clone());
        assert!(restore_error_entries(&ui, false, &dismissed).is_empty());

        // ...but a changed error message for the same pane resurfaces it.
        ui.restore_results[1].error.as_mut().unwrap().message = "exit 3".into();
        let updated = restore_error_entries(&ui, false, &dismissed);
        assert_eq!(updated.len(), 1);
        assert_eq!(updated[0].2, "Second · Pane 1: exit 3");
    }

    #[test]
    fn exited_terminals_are_excluded_from_outdated_host_banners() {
        let mut ui = test_ui(true, false, "");
        let exited_sel = ViewSelection {
            workspace_id: "w1".into(),
            tab_id: "t1".into(),
            pane_id: "p1".into(),
        };
        let live_sel = ViewSelection {
            workspace_id: "w1".into(),
            tab_id: "t2".into(),
            pane_id: "p2".into(),
        };
        ui.selected = Some(exited_sel.clone());
        ui.inventory = Some(Arc::new(Inventory {
            terminals: vec![
                corvid_protocol::wire::TerminalState {
                    terminal_id: "term-exited".into(),
                    location: Some(exited_sel),
                    host_version: Some("0.8.2".into()),
                    host_outdated: true,
                    exit_status: Some(corvid_protocol::wire::TerminalExitStatus {
                        exit_code: 1,
                        signal: None,
                    }),
                    ..Default::default()
                },
                corvid_protocol::wire::TerminalState {
                    terminal_id: "term-live".into(),
                    location: Some(live_sel.clone()),
                    host_version: Some("0.8.2".into()),
                    host_outdated: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        }));

        let dismissed = std::collections::HashSet::new();
        assert_eq!(active_outdated_terminal(&ui, &dismissed), None);
        assert_eq!(outdated_locations_in_workspace(&ui, "w1"), vec![live_sel]);
    }
}
