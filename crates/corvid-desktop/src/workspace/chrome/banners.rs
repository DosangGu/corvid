use super::super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
struct ConnectionBanner {
    message: String,
    reconnect: bool,
    attention: bool,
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

impl WorkspaceView {
    pub(super) fn connection_banner(
        &self,
        ui: Option<&Ui>,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let banner = connection_banner_state(self.host_switch.is_some(), ui)?;
        let theme = cx.global::<Appearance>().palette();
        let dot_color = if banner.attention {
            theme.attention
        } else {
            theme.accent
        };
        Some(
            div()
                .id("connection-banner")
                .flex()
                .flex_none()
                .items_center()
                .justify_between()
                .gap(ui_px(10.))
                .px(ui_px(12.))
                .py(ui_px(6.))
                .bg(rgb(theme.panel))
                .border_b_1()
                .border_color(rgb(theme.border))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(ui_px(8.))
                        .min_w_0()
                        .child(
                            div()
                                .w(ui_px(7.))
                                .h(ui_px(7.))
                                .rounded_full()
                                .flex_none()
                                .bg(rgb(dot_color)),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .text_xs()
                                .text_color(rgb(theme.text))
                                .truncate()
                                .child(banner.message),
                        ),
                )
                .when(banner.reconnect, |row| {
                    row.child(button("reconnect-ssh", "Reconnect", true, theme).on_click(
                        cx.listener(|view, _, window, cx| view.reconnect_ssh(window, cx)),
                    ))
                }),
        )
    }

    pub(super) fn restore_errors(&self, ui: &Ui, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let inventory = ui.inventory.as_ref()?;
        let errors: Vec<_> = ui
            .restore_results
            .iter()
            .filter_map(|result| {
                let target = result.location.as_ref()?;
                let error = result.error.as_ref()?;
                let shown_in_pane = !(self.zoom_pane && ui.connected)
                    && ui.selected.as_ref().is_some_and(|view| {
                        view.workspace_id == target.workspace_id && view.tab_id == target.tab_id
                    });
                if inventory.live(target) || shown_in_pane {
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
                    target.clone(),
                    format!(
                        "{} · Pane {ordinal}: {}",
                        corvid_core::layout::clean_title(&tab.label),
                        corvid_core::layout::clean_title(&error.message)
                    ),
                ))
            })
            .collect();
        if errors.is_empty() {
            return None;
        }
        let theme = cx.global::<Appearance>().palette();
        Some(
            div()
                .id("restore-errors")
                .flex()
                .flex_col()
                .flex_none()
                .max_h(ui_px(160.))
                .overflow_y_scroll()
                .bg(rgb(theme.panel))
                .p(ui_px(8.))
                .gap(ui_px(6.))
                .children(errors.into_iter().map(|(target, message)| {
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
                                button(format!("retry-{}", target.pane_id), "Retry", false, theme)
                                    .on_click(cx.listener(move |view, _, window, cx| {
                                        view.restore_agents(retry.clone(), true, None, window, cx);
                                    })),
                            )
                            .child(
                                button(
                                    format!("shell-{}", target.pane_id),
                                    "Open shell",
                                    false,
                                    theme,
                                )
                                .on_click(cx.listener(
                                    move |view, _, window, cx| {
                                        view.select(target.clone(), true, window, cx);
                                    },
                                )),
                            )
                        })
                })),
        )
    }

    pub(super) fn legacy_host_banner(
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
            div()
                .id("legacy-host-banner")
                .flex()
                .flex_none()
                .items_center()
                .justify_between()
                .gap(ui_px(10.))
                .px(ui_px(12.))
                .py(ui_px(6.))
                .bg(rgb(theme.panel))
                .border_b_1()
                .border_color(rgb(theme.border))
                .child(
                    div()
                        .min_w_0()
                        .text_xs()
                        .text_color(rgb(theme.text))
                        .truncate()
                        .child(label),
                )
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(ui_px(6.))
                        .when(ui.can_restart(), |row| {
                            row.child(
                                button("restart-legacy-pane", "Restart pane", true, theme)
                                    .on_click(cx.listener(move |view, _, window, cx| {
                                        view.confirm_restart_panes(
                                            "Restart this pane with the updated terminal host?",
                                            vec![location.clone()],
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                        })
                        .child(
                            div()
                                .id("dismiss-legacy-host-banner")
                                .px(ui_px(6.))
                                .rounded_md()
                                .text_size(ui_px(15.))
                                .text_color(rgb(theme.muted))
                                .cursor_pointer()
                                .hover(move |style| {
                                    style.bg(rgb(theme.border)).text_color(rgb(theme.text))
                                })
                                .child("×")
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    view.dismissed_legacy_hosts.insert(dismiss_id.clone());
                                    cx.notify();
                                })),
                        ),
                ),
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
        .filter(|terminal| terminal.host_outdated)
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
}
