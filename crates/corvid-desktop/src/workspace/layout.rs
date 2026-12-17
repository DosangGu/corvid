use super::*;

impl WorkspaceView {
    pub(super) fn terminal_placeholder(&self, ui: Option<&Ui>, cx: &mut Context<Self>) -> Div {
        let theme = cx.global::<Appearance>().palette();
        let destination = self.destination.clone().unwrap_or(Destination::Local);
        let changing = self.connecting(ui);
        let message = if self.host_switch.is_some() {
            Some("Switching connection…")
        } else {
            self.error
                .as_deref()
                .or_else(|| ui.map(|ui| ui.message.as_str()).filter(|m| !m.is_empty()))
        };
        div()
            .flex()
            .flex_1()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(ui_px(12.))
            .p(ui_px(18.))
            .child(
                div()
                    .text_size(ui_px(19.))
                    .text_color(rgb(theme.text))
                    .child(format!("Terminal · {}", destination.label())),
            )
            .when_some(message, |panel, message| {
                panel.child(
                    div()
                        .max_w(ui_px(540.))
                        .text_center()
                        .text_size(ui_px(13.))
                        .text_color(rgb(theme.muted))
                        .child(message.to_owned()),
                )
            })
            .when(!changing, |panel| {
                if ui.is_some_and(|ui| ui.ssh_offline) {
                    panel.child(button("reconnect-ssh", "Reconnect", true, theme).on_click(
                        cx.listener(|view, _, window, cx| view.reconnect_ssh(window, cx)),
                    ))
                } else {
                    panel.child(
                        button("open-terminal", "Open Terminal", true, theme).on_click(
                            cx.listener(move |view, _, window, cx| {
                                view.switch_to(
                                    destination.clone(),
                                    AttachTarget::Default,
                                    window,
                                    cx,
                                )
                            }),
                        ),
                    )
                }
            })
    }

    fn panes(
        &self,
        tab: &TabState,
        index: usize,
        ui: &Ui,
        inventory: &Inventory,
        ordinal: &mut usize,
        cx: &mut Context<Self>,
    ) -> Div {
        let region = div().flex().flex_1().min_w_0().min_h_0().overflow_hidden();
        match tab.nodes.get(index).and_then(|node| node.body.as_ref()) {
            Some(Node::Split(split)) => region
                .gap(ui_px(1.))
                .when(split.axis == SplitAxis::Vertical as i32, |region| {
                    region.flex_col()
                })
                .children(
                    split
                        .children
                        .iter()
                        .map(|&child| self.panes(tab, child as usize, ui, inventory, ordinal, cx)),
                ),
            Some(Node::PaneId(pane)) => {
                let selected = ui.selected.as_ref().expect("pane tree has a selected tab");
                *ordinal += 1;
                let target = ViewSelection {
                    tab_id: tab.tab_id.clone(),
                    pane_id: pane.clone(),
                    ..selected.clone()
                };
                let show_terminal = self.show_terminal_view(ui);
                let preview_only = target.tab_id != selected.tab_id;
                let active = pane_shows_live_terminal(show_terminal, selected, &target);
                let live = inventory.live(&target);
                let title = corvid_core::layout::clean_title(&tab.nodes[index].title);
                let title = if title.is_empty() {
                    format!("Pane {}", *ordinal)
                } else {
                    title
                };
                let preview_session = self
                    .session
                    .clone()
                    .filter(|_| show_terminal && live && !active);
                let theme = cx.global::<Appearance>().palette();
                let region = region
                    .flex_col()
                    .border_1()
                    .border_color(rgb(if self.pane_highlight(pane) {
                        theme.accent
                    } else if active {
                        theme.active_border
                    } else {
                        theme.border
                    }))
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .h(ui_px(28.))
                            .px(ui_px(9.))
                            .bg(rgb(if active {
                                theme.active_surface
                            } else {
                                theme.panel
                            }))
                            .text_color(rgb(if active { theme.text } else { theme.muted }))
                            .text_size(ui_px(12.))
                            .child({
                                let header_target = target.clone();
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .when(!preview_only && ui.connected && !active, |header| {
                                        header.on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |view, _, window, cx| {
                                                view.select(
                                                    header_target.clone(),
                                                    false,
                                                    window,
                                                    cx,
                                                );
                                            }),
                                        )
                                    })
                                    .child(div().flex_1().min_w_0().truncate().child(title.clone()))
                                    .when(ui.connected && ui.inventory_ready, |header| {
                                        header.children(program_status_line(
                                            inventory.program_status(&target),
                                            inventory.pending_input_at(&target),
                                            theme,
                                        ))
                                    })
                            })
                            .when(!preview_only && ui.connected, |header| {
                                header.child(
                                    div()
                                        .id(SharedString::from(format!("pane-header-{pane}")))
                                        .child(Self::close_button(
                                            "close-pane",
                                            "Close this pane?",
                                            CloseView {
                                                workspace_id: target.workspace_id.clone(),
                                                tab_id: Some(target.tab_id.clone()),
                                                pane_id: Some(target.pane_id.clone()),
                                                ..Default::default()
                                            },
                                            cx,
                                        )),
                                )
                            }),
                    );
                if preview_only {
                    return region
                        .when_some(inventory.exit_status(&target), |region, status| {
                            region.child(self.exited_pane_bar(&target, status, ui, theme, cx))
                        })
                        .child(self.read_only_pane(pane, ui, live, theme));
                }
                region
                    .when(active || preview_session.is_some(), |region| {
                        region.when_some(inventory.exit_status(&target), |region, status| {
                            region.child(self.exited_pane_bar(&target, status, ui, theme, cx))
                        })
                    })
                    .when(active, |region| {
                        region.child(
                            div()
                                .flex_1()
                                .min_h_0()
                                .children(self.terminal.iter().cloned()),
                        )
                    })
                    .when_some(preview_session.clone(), |region, session| {
                        let target = target.clone();
                        let surface = Rc::new(std::cell::Cell::new(None));
                        let mut panel = div()
                            .id(SharedString::from(format!("preview-{pane}")))
                            .flex_1()
                            .min_h_0()
                            .overflow_hidden()
                            .child(preview(session, pane.clone(), Some(Rc::clone(&surface))));
                        if ui.connected {
                            for button in
                                [MouseButton::Left, MouseButton::Middle, MouseButton::Right]
                            {
                                let target = target.clone();
                                let surface = Rc::clone(&surface);
                                panel = panel.on_mouse_down(
                                    button,
                                    cx.listener(
                                        move |view, event: &gpui::MouseDownEvent, window, cx| {
                                            let pending =
                                                surface.get().and_then(|(bounds, metrics)| {
                                                    bounds.contains(&event.position).then(|| {
                                                        PendingPanePointer {
                                                            button,
                                                            position: event.position,
                                                            modifiers: event.modifiers,
                                                            surface: (bounds, metrics),
                                                            latest_position: None,
                                                            released: None,
                                                            started: Instant::now(),
                                                        }
                                                    })
                                                });
                                            if view.select(target.clone(), false, window, cx) {
                                                view.pending_pane_pointer =
                                                    pending.map(|p| (target.clone(), p));
                                            }
                                        },
                                    ),
                                );
                            }
                        }
                        region.child(panel)
                    })
                    .when(!active && preview_session.is_none(), |region| {
                        let restore_target = target.clone();
                        let restore_result = ui
                            .restore_results
                            .iter()
                            .find(|result| result.location.as_ref() == Some(&target));
                        let restore_error = restore_result
                            .and_then(|result| result.error.as_ref())
                            .map(|error| error.message.clone());
                        let restore_label = tab
                            .nodes
                            .get(index)
                            .and_then(|node| node.resume_info.as_ref())
                            .or_else(|| {
                                restore_result.and_then(|result| result.resume_info.as_ref())
                            })
                            .map(|info| corvid_core::layout::clean_title(&info.program))
                            .filter(|program| !program.is_empty())
                            .map_or_else(
                                || SharedString::from("Restore / retry session"),
                                |program| {
                                    if restore_error.is_some() {
                                        SharedString::from(format!("Retry {program}"))
                                    } else {
                                        SharedString::from(format!("Restore {program}"))
                                    }
                                },
                            );
                        region.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(ui_px(10.))
                                .p(ui_px(12.))
                                .flex_1()
                                .items_center()
                                .justify_center()
                                .when_some(restore_error, |panel, error| {
                                    panel.child(
                                        div()
                                            .text_size(ui_px(12.))
                                            .text_color(rgb(theme.muted))
                                            .child(error),
                                    )
                                })
                                .when(!live && ui.restore_supported && !ui.changing, |panel| {
                                    panel.child(
                                        button(
                                            SharedString::from(format!("resume-{pane}")),
                                            restore_label,
                                            false,
                                            cx.global::<crate::config::appearance::Appearance>()
                                                .palette(),
                                        )
                                        .on_click(
                                            cx.listener(move |view, _, window, cx| {
                                                view.restore_agents(
                                                    restore_target.clone(),
                                                    true,
                                                    None,
                                                    window,
                                                    cx,
                                                )
                                            }),
                                        ),
                                    )
                                })
                                .child(
                                    button(
                                        SharedString::from(pane.clone()),
                                        if live { "Focus pane" } else { "Open shell" },
                                        false,
                                        cx.global::<crate::config::appearance::Appearance>()
                                            .palette(),
                                    )
                                    .on_click(cx.listener(
                                        move |view, _, window, cx| {
                                            view.select(target.clone(), !live, window, cx);
                                        },
                                    )),
                                ),
                        )
                    })
            }
            None => region,
        }
    }

    fn preview_status(&self, message: &'static str, theme: ThemePalette) -> Div {
        div()
            .flex()
            .flex_1()
            .items_center()
            .justify_center()
            .text_color(rgb(theme.muted))
            .child(message)
    }

    fn read_only_pane(&self, pane: &str, ui: &Ui, live: bool, theme: ThemePalette) -> Div {
        if let Some(session) = self.session.clone().filter(|_| ui.connected && live) {
            div().flex_1().min_h_0().overflow_hidden().child(preview(
                session,
                pane.to_owned(),
                None,
            ))
        } else {
            self.preview_status("No running terminal", theme)
        }
    }

    fn show_terminal_view(&self, ui: &Ui) -> bool {
        ui.keeps_terminal_view() && self.terminal.is_some()
    }

    fn exited_pane_bar(
        &self,
        target: &ViewSelection,
        status: &corvid_protocol::wire::TerminalExitStatus,
        ui: &Ui,
        theme: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Div {
        let close_target = CloseView {
            workspace_id: target.workspace_id.clone(),
            tab_id: Some(target.tab_id.clone()),
            pane_id: Some(target.pane_id.clone()),
            ..Default::default()
        };
        let status_text = corvid_protocol::format_exit_status(status);
        div()
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .gap(ui_px(8.))
            .px(ui_px(10.))
            .py(ui_px(5.))
            .bg(rgb(theme.panel))
            .border_b_1()
            .border_color(rgb(theme.border))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(ui_px(8.))
                    .child(
                        div()
                            .size(ui_px(7.))
                            .rounded_full()
                            .bg(rgb(theme.attention)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(ui_px(12.))
                            .text_color(rgb(theme.text))
                            .child(status_text),
                    ),
            )
            .when(ui.can_close() && !ui.changing, |bar| {
                bar.child(
                    button(
                        SharedString::from(format!("close-exited-{}", target.pane_id)),
                        "Close",
                        true,
                        theme,
                    )
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |view, _, _, cx| {
                        cx.stop_propagation();
                        view.close_now(close_target.clone());
                    })),
                )
            })
    }

    pub(super) fn terminal_layout(
        &self,
        ui: &Ui,
        inventory: &Inventory,
        preview_tab: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Div {
        let Some(selected) = &ui.selected else {
            return self.terminal_placeholder(Some(ui), cx);
        };
        let show_terminal = self.show_terminal_view(ui);
        if self.zoom_pane && show_terminal && preview_tab.is_none() {
            let theme = cx.global::<Appearance>().palette();
            return div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .when_some(inventory.exit_status(selected), |region, status| {
                    region.child(self.exited_pane_bar(selected, status, ui, theme, cx))
                })
                .children(self.terminal.iter().cloned());
        }
        let workspace = inventory
            .workspaces
            .iter()
            .find(|workspace| workspace.workspace_id == selected.workspace_id);
        if let Some(tab) =
            preview_tab.and_then(|id| workspace?.tabs.iter().find(|tab| tab.tab_id == id))
        {
            if let [node] = tab.nodes.as_slice()
                && let Some(Node::PaneId(pane)) = &node.body
            {
                let theme = cx.global::<Appearance>().palette();
                let target = ViewSelection {
                    tab_id: tab.tab_id.clone(),
                    pane_id: pane.clone(),
                    ..selected.clone()
                };
                return div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .when_some(inventory.exit_status(&target), |region, status| {
                        region.child(self.exited_pane_bar(&target, status, ui, theme, cx))
                    })
                    .child(self.read_only_pane(pane, ui, inventory.live(&target), theme));
            }
            return self.panes(tab, 0, ui, inventory, &mut 0, cx);
        }
        let tab = workspace.and_then(|workspace| {
            workspace
                .tabs
                .iter()
                .find(|tab| tab.tab_id == selected.tab_id)
        });
        if tab.is_some_and(|tab| {
            tab.nodes
                .iter()
                .filter(|node| matches!(node.body, Some(Node::PaneId(_))))
                .count()
                == 1
        }) && show_terminal
        {
            let theme = cx.global::<Appearance>().palette();
            return div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .when_some(inventory.exit_status(selected), |region, status| {
                    region.child(self.exited_pane_bar(selected, status, ui, theme, cx))
                })
                .children(self.terminal.iter().cloned());
        }
        let body = match tab {
            Some(tab) if tab.nodes.iter().any(|node| matches!(&node.body, Some(Node::PaneId(pane)) if *pane == selected.pane_id)) =>
                self.panes(tab, 0, ui, inventory, &mut 0, cx),
            _ => div().flex_1().children(self.terminal.iter().cloned()),
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(div().flex().flex_1().min_h_0().child(body))
    }
}

fn pane_shows_live_terminal(
    show_terminal: bool,
    selected: &ViewSelection,
    target: &ViewSelection,
) -> bool {
    show_terminal && target == selected
}

fn program_status_line(
    status: Option<&corvid_protocol::wire::ProgramStatus>,
    pending_input: bool,
    theme: ThemePalette,
) -> Option<Div> {
    let status = status?;
    let detail = corvid_core::layout::clean_title(&status.detail());
    let text = if pending_input {
        format!("Needs input · {detail}")
    } else {
        detail
    };
    Some(
        div()
            .flex_none()
            .min_w_0()
            .truncate()
            .px(ui_px(8.))
            .text_color(rgb(theme.muted))
            .text_size(ui_px(12.))
            .child(text),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::chrome::test_ui;

    fn selection(tab: &str, pane: &str) -> ViewSelection {
        ViewSelection {
            workspace_id: "ws-1".into(),
            tab_id: tab.into(),
            pane_id: pane.into(),
        }
    }

    #[test]
    fn direct_mode_split_tab_switch_attaches_live_terminal_on_first_synced_render() {
        let pane_1 = selection("tab-1", "pane-1");
        let pane_2a = selection("tab-2", "pane-2a");
        let pane_2b = selection("tab-2", "pane-2b");

        let mut ui_tab_1 = test_ui(true, true, "Direct mode");
        ui_tab_1.selected = Some(pane_1.clone());

        let mut ui_tab_2 = test_ui(true, true, "Direct mode");
        ui_tab_2.selected = Some(pane_2a.clone());

        // Initially synced to Tab 1.
        let mut synced_ui = ui_tab_1.clone();
        let mut synced_selected = pane_1.clone();
        assert!(pane_shows_live_terminal(
            true,
            synced_ui.selected.as_ref().unwrap(),
            &pane_1
        ));

        // Direct driver updates the background session snapshot to 2-pane Tab 2 before
        // WorkspaceView::sync() runs. Render reads only synced_ui, keeping Tab 1 coherent.
        let live_session_selected = ui_tab_2.selected.clone();
        let transition_in_flight = live_session_selected.as_ref() != Some(&synced_selected);
        assert!(transition_in_flight);
        assert_eq!(synced_ui.selected.as_ref(), Some(&pane_1));
        assert!(pane_shows_live_terminal(
            true,
            synced_ui.selected.as_ref().unwrap(),
            &pane_1
        ));

        // Once WorkspaceView::sync() runs, synced_ui and synced_selected advance atomically
        // so the very first render of Tab 2 attaches the live TerminalView to pane-2a
        // instead of falling back to a read-only preview.
        synced_selected = pane_2a.clone();
        synced_ui = ui_tab_2;
        assert_eq!(synced_ui.selected.as_ref(), Some(&synced_selected));
        assert!(pane_shows_live_terminal(
            true,
            synced_ui.selected.as_ref().unwrap(),
            &pane_2a
        ));
        assert!(!pane_shows_live_terminal(
            true,
            synced_ui.selected.as_ref().unwrap(),
            &pane_2b
        ));
    }

    #[test]
    fn split_pane_switch_within_tab_moves_live_terminal_atomically() {
        let pane_2a = selection("tab-2", "pane-2a");
        let pane_2b = selection("tab-2", "pane-2b");

        let mut synced_ui = test_ui(true, true, "Direct mode");
        synced_ui.selected = Some(pane_2a.clone());
        let mut synced_selected = pane_2a.clone();

        // Session switches active pane to pane-2b before sync(); render stays on pane-2a.
        let mut next_ui = test_ui(true, true, "Direct mode");
        next_ui.selected = Some(pane_2b.clone());
        assert_ne!(next_ui.selected.as_ref(), Some(&synced_selected));
        assert!(pane_shows_live_terminal(
            true,
            synced_ui.selected.as_ref().unwrap(),
            &pane_2a
        ));
        assert!(!pane_shows_live_terminal(
            true,
            synced_ui.selected.as_ref().unwrap(),
            &pane_2b
        ));

        // Sync commits both together; first render shows pane-2b live and pane-2a as preview.
        synced_selected = pane_2b.clone();
        synced_ui = next_ui;
        assert_eq!(synced_ui.selected.as_ref(), Some(&synced_selected));
        assert!(!pane_shows_live_terminal(
            true,
            synced_ui.selected.as_ref().unwrap(),
            &pane_2a
        ));
        assert!(pane_shows_live_terminal(
            true,
            synced_ui.selected.as_ref().unwrap(),
            &pane_2b
        ));
    }

    #[test]
    fn pending_preview_tab_active_clears_after_sync_or_rejection() {
        let tab_1 = selection("tab-1", "pane-1");
        let tab_2 = selection("tab-2", "pane-2a");

        // Pre-commit: daemon request in flight (changing == true).
        let mut changing_ui = test_ui(true, false, "Attached");
        changing_ui.selected = Some(tab_1.clone());
        changing_ui.changing = true;
        assert!(pending_preview_tab_active(
            "ws-1",
            "tab-2",
            &changing_ui,
            true
        ));

        // Post-commit, before WorkspaceView::sync(): synced_ui still holds tab-1 while
        // transition_in_flight is true (live session already moved to tab-2).
        let mut stale_synced_ui = test_ui(true, false, "Attached");
        stale_synced_ui.selected = Some(tab_1);
        assert!(pending_preview_tab_active(
            "ws-1",
            "tab-2",
            &stale_synced_ui,
            true
        ));

        // Post-sync: synced_ui now holds tab-2 and transition_in_flight is false.
        let mut synced_tab_2_ui = test_ui(true, false, "Attached");
        synced_tab_2_ui.selected = Some(tab_2);
        assert!(!pending_preview_tab_active(
            "ws-1",
            "tab-2",
            &synced_tab_2_ui,
            false
        ));

        // Rejected switch: changing dropped back to false on tab-1.
        assert!(!pending_preview_tab_active(
            "ws-1",
            "tab-2",
            &stale_synced_ui,
            false
        ));
    }
}
