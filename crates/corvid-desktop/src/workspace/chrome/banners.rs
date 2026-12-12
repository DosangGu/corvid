use super::super::*;

impl WorkspaceView {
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
        Some(
            div()
                .id("restore-errors")
                .flex()
                .flex_col()
                .flex_none()
                .max_h(ui_px(160.))
                .overflow_y_scroll()
                .bg(rgb(PANEL))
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
                                .text_color(rgb(MUTED))
                                .child(message),
                        )
                        .when(!ui.changing, |row| {
                            let theme = cx
                                .global::<crate::config::appearance::Appearance>()
                                .palette();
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
                .bg(rgb(PANEL))
                .border_b_1()
                .border_color(rgb(BORDER))
                .child(
                    div()
                        .min_w_0()
                        .text_xs()
                        .text_color(rgb(TEXT))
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
                            let theme = cx
                                .global::<crate::config::appearance::Appearance>()
                                .palette();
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
                                .text_color(rgb(MUTED))
                                .cursor_pointer()
                                .hover(|style| style.bg(rgb(BORDER)).text_color(rgb(TEXT)))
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
mod tests {
    use super::super::status_bar::test_ui;
    use super::*;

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
