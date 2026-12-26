use super::*;

#[derive(Default)]
pub(in crate::workspace) struct PaneHoverState {
    pane: Option<String>,
    close: Option<String>,
    drag: Option<String>,
}

impl PaneHoverState {
    pub(super) fn is_hovered(&self, pane_id: &str) -> bool {
        self.pane.as_deref() == Some(pane_id)
            || self.close.as_deref() == Some(pane_id)
            || self.drag.as_deref() == Some(pane_id)
    }

    pub(super) fn set_pane(&mut self, pane_id: &str, hovered: bool) -> bool {
        let before = self.is_hovered(pane_id);
        if hovered {
            self.pane = Some(pane_id.to_owned());
        } else if self.pane.as_deref() == Some(pane_id) {
            self.pane = None;
        }
        before != self.is_hovered(pane_id)
    }

    pub(super) fn set_close(&mut self, pane_id: &str, hovered: bool) -> bool {
        let before = self.is_hovered(pane_id);
        if hovered {
            self.close = Some(pane_id.to_owned());
        } else if self.close.as_deref() == Some(pane_id) {
            self.close = None;
        }
        before != self.is_hovered(pane_id)
    }

    pub(super) fn set_drag(&mut self, pane_id: &str, hovered: bool) -> bool {
        let before = self.is_hovered(pane_id);
        if hovered {
            self.drag = Some(pane_id.to_owned());
        } else if self.drag.as_deref() == Some(pane_id) {
            self.drag = None;
        }
        before != self.is_hovered(pane_id)
    }

    pub(in crate::workspace) fn clear(&mut self) -> bool {
        let had = self.pane.is_some() || self.close.is_some() || self.drag.is_some();
        self.pane = None;
        self.close = None;
        self.drag = None;
        had
    }
}

pub(in crate::workspace) struct PaneDrag {
    workspace_id: String,
    tab_id: String,
    pane_id: String,
}

struct PaneDragPreview(String);

impl Render for PaneDragPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.global::<Appearance>().palette();
        div().pt(ui_px(20.)).child(
            div()
                .rounded_md()
                .bg(rgb(theme.panel))
                .border_1()
                .border_color(rgb(theme.accent))
                .px(ui_px(10.))
                .py(ui_px(4.))
                .text_size(ui_px(12.))
                .text_color(rgb(theme.text))
                .max_w(ui_px(220.))
                .truncate()
                .child(self.0.clone()),
        )
    }
}

pub(in crate::workspace) fn find_swap_partner_pane(
    inventory: &Inventory,
    workspace_id: &str,
    tab_id: &str,
    pane_id: &str,
) -> Option<String> {
    let tab = inventory
        .workspaces
        .iter()
        .find(|w| w.workspace_id == workspace_id)?
        .tabs
        .iter()
        .find(|t| t.tab_id == tab_id)?;
    // Prefer a direct leaf sibling inside the same parent Split.
    for node in &tab.nodes {
        if let Some(Node::Split(split)) = node.body.as_ref() {
            let direct_leaves: Vec<&str> = split
                .children
                .iter()
                .filter_map(|&child_idx| {
                    match tab.nodes.get(child_idx as usize)?.body.as_ref()? {
                        Node::PaneId(id) => Some(id.as_str()),
                        Node::Split(_) => None,
                    }
                })
                .collect();
            if let Some(pos) = direct_leaves.iter().position(|id| *id == pane_id)
                && direct_leaves.len() > 1
            {
                let next = direct_leaves[(pos + 1) % direct_leaves.len()];
                return Some(next.to_owned());
            }
        }
    }
    // Fallback: first other leaf in the tab.
    let panes = super::overlays::navigation::collect_panes(tab);
    panes
        .into_iter()
        .find(|entry| entry.pane_id != pane_id)
        .map(|entry| entry.pane_id)
}

pub(in crate::workspace) fn tab_pane_count(
    inventory: &Inventory,
    workspace_id: &str,
    tab_id: &str,
) -> usize {
    inventory
        .workspaces
        .iter()
        .find(|w| w.workspace_id == workspace_id)
        .and_then(|w| w.tabs.iter().find(|t| t.tab_id == tab_id))
        .map_or(0, |tab| {
            tab.nodes
                .iter()
                .filter(|n| matches!(n.body, Some(Node::PaneId(_))))
                .count()
        })
}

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
        cx: &mut Context<Self>,
    ) -> Div {
        let region = div().flex().flex_1().min_w_0().min_h_0().overflow_hidden();
        match tab.nodes.get(index).and_then(|node| node.body.as_ref()) {
            Some(Node::Split(split)) => {
                let vertical = split.axis == SplitAxis::Vertical as i32;
                let theme = cx.global::<Appearance>().palette();
                let mut children = Vec::with_capacity(split.children.len().saturating_mul(2));
                for (position, &child) in split.children.iter().enumerate() {
                    if position > 0 {
                        let divider = div().flex_none().bg(rgb(theme.border));
                        let divider = if vertical {
                            divider.h(gpui::px(1.)).w_full()
                        } else {
                            divider.w(gpui::px(1.)).h_full()
                        };
                        children.push(divider.into_any_element());
                    }
                    children.push(
                        self.panes(tab, child as usize, ui, inventory, cx)
                            .into_any_element(),
                    );
                }
                region
                    .when(vertical, |region| region.flex_col())
                    .children(children)
            }
            Some(Node::PaneId(pane)) => {
                let selected = ui.selected.as_ref().expect("pane tree has a selected tab");
                let target = ViewSelection {
                    tab_id: tab.tab_id.clone(),
                    pane_id: pane.clone(),
                    ..selected.clone()
                };
                let show_terminal = self.show_terminal_view(ui);
                let preview_only = target.tab_id != selected.tab_id;
                let active = pane_shows_live_terminal(show_terminal, selected, &target);
                let live = inventory.live(&target);
                let highlighted = self.pane_highlight(pane);
                let preview_session = self
                    .session
                    .clone()
                    .filter(|_| show_terminal && live && !active);
                let theme = cx.global::<Appearance>().palette();
                let pane_id_for_hover = pane.clone();
                let leaf = div()
                    .id(SharedString::from(format!("pane-{pane}")))
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .overflow_hidden()
                    .when(!preview_only && ui.connected, |leaf| {
                        leaf.on_hover(cx.listener(move |view, hovered: &bool, _, cx| {
                            if view.pane_hover.set_pane(&pane_id_for_hover, *hovered) {
                                cx.notify();
                            }
                        }))
                    });
                let plugin_meta = tab
                    .nodes
                    .get(index)
                    .and_then(|node| node.plugin_pane.as_ref());
                if let Some(plugin_meta) = plugin_meta {
                    let node_title = tab.nodes.get(index).map(|n| n.title.as_str()).unwrap_or("");
                    if preview_only {
                        let leaf = leaf.child(self.plugin_pane_preview_card(
                            node_title,
                            plugin_meta,
                            theme,
                        ));
                        return region.child(leaf);
                    }
                    let show_hover_close = ui.connected
                        && ui.can_close()
                        && self.navigation.is_none()
                        && !self.leader
                        && !self.menu_open
                        && !self.switcher_open
                        && self.naming.is_none()
                        && self.creation.is_none()
                        && self.pane_hover.is_hovered(pane);
                    let close_target = CloseView {
                        workspace_id: target.workspace_id.clone(),
                        tab_id: Some(target.tab_id.clone()),
                        pane_id: Some(target.pane_id.clone()),
                        ..CloseView::default()
                    };
                    let plugin_body = if let Some(plugin_view) = self.plugin_panes.get(pane) {
                        div()
                            .flex_1()
                            .min_h_0()
                            .min_w_0()
                            .child(plugin_view.clone())
                    } else {
                        self.plugin_pane_preview_card(node_title, plugin_meta, theme)
                    };
                    let multi_pane =
                        tab_pane_count(inventory, &target.workspace_id, &target.tab_id) > 1;
                    let show_drag_handle = show_hover_close && ui.can_write() && multi_pane;
                    let show_drop_zones = !preview_only
                        && ui.connected
                        && ui.can_write()
                        && multi_pane
                        && cx.has_active_drag();
                    let drag_title = if node_title.is_empty() {
                        plugin_meta.view_kind.clone()
                    } else {
                        node_title.to_owned()
                    };
                    let leaf = leaf
                        .child(plugin_body)
                        .when(highlighted, |leaf| {
                            leaf.child(
                                div()
                                    .absolute()
                                    .inset_0()
                                    .border_2()
                                    .border_color(rgb(theme.accent)),
                            )
                        })
                        .when(show_drop_zones, |leaf| {
                            leaf.children(self.pane_drop_zones(&target, theme, cx))
                        })
                        .when(show_drag_handle, |leaf| {
                            leaf.child(self.pane_hover_drag_handle(&target, drag_title, theme, cx))
                        })
                        .when(show_hover_close, |leaf| {
                            leaf.child(self.pane_hover_close_button(pane, close_target, theme, cx))
                        });
                    return region.child(leaf);
                }
                if preview_only {
                    let leaf = leaf
                        .when_some(inventory.exit_status(&target), |leaf, status| {
                            leaf.child(self.exited_pane_bar(&target, status, ui, theme, cx))
                        })
                        .child(self.read_only_pane(pane, ui, live, theme, cx));
                    return region.child(leaf);
                }
                let show_hover_close = ui.connected
                    && ui.can_close()
                    && inventory.exit_status(&target).is_none()
                    && self.navigation.is_none()
                    && !self.leader
                    && !self.menu_open
                    && !self.switcher_open
                    && self.naming.is_none()
                    && self.creation.is_none()
                    && self.pane_hover.is_hovered(pane);
                let drag_target = target.clone();
                let multi_pane =
                    tab_pane_count(inventory, &drag_target.workspace_id, &drag_target.tab_id) > 1;
                let close_target = CloseView {
                    workspace_id: target.workspace_id.clone(),
                    tab_id: Some(target.tab_id.clone()),
                    pane_id: Some(target.pane_id.clone()),
                    ..CloseView::default()
                };
                let leaf = leaf
                    .when(active || preview_session.is_some(), |leaf| {
                        leaf.when_some(inventory.exit_status(&target), |leaf, status| {
                            leaf.child(self.exited_pane_bar(&target, status, ui, theme, cx))
                        })
                    })
                    .when(active, |leaf| {
                        leaf.child(
                            div()
                                .flex_1()
                                .min_h_0()
                                .children(self.terminal.iter().cloned()),
                        )
                    })
                    .when_some(preview_session.clone(), |leaf, session| {
                        let target = target.clone();
                        let surface = Rc::new(std::cell::Cell::new(None));
                        let mut panel = div()
                            .id(SharedString::from(format!("preview-{pane}")))
                            .flex_1()
                            .min_h_0()
                            .overflow_hidden()
                            .child(preview(
                                session,
                                pane.clone(),
                                Some(Rc::clone(&surface)),
                                !highlighted,
                                cx,
                            ));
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
                        leaf.child(panel)
                    })
                    .when(!active && preview_session.is_none(), |leaf| {
                        let restore_target = target.clone();
                        let restore_result = ui
                            .restore_results
                            .iter()
                            .find(|result| result.location.as_ref() == Some(&target));
                        let restore_error = restore_result
                            .and_then(|result| result.error.as_ref())
                            .map(|error| crate::error_format::sanitize_desktop_message(&error.message));
                        let saved_snapshot_unix_secs = tab
                            .nodes
                            .get(index)
                            .and_then(|node| node.saved_snapshot_unix_secs);
                        let snapshot_pane_id = uuid::Uuid::parse_str(pane).ok();
                        let clearing_snapshot = snapshot_pane_id
                            .is_some_and(|id| self.clearing_snapshots.contains(&id));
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
                        leaf.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(ui_px(10.))
                                .p(ui_px(12.))
                                .flex_1()
                                .items_center()
                                .justify_center()
                                .when(!live, |panel| {
                                    panel.when_some(saved_snapshot_unix_secs, |panel, saved_secs| {
                                        let stamp = crate::windows::settings::terminal::format_utc_timestamp(saved_secs);
                                        panel.child(pill_badge(
                                            format!("Saved scrollback ({stamp})"),
                                            theme.active_surface,
                                            theme.muted,
                                        ))
                                    })
                                })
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
                                            theme,
                                        )
                                        .on_click(
                                            cx.listener(move |view, _, window, cx| {
                                                view.restore_sessions(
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
                                        theme,
                                    )
                                    .on_click(cx.listener(
                                        move |view, _, window, cx| {
                                            view.select(target.clone(), !live, window, cx);
                                        },
                                    )),
                                )
                                .when(!live && !ui.changing && saved_snapshot_unix_secs.is_some(), |panel| {
                                    if clearing_snapshot {
                                        panel.child(
                                            div()
                                                .text_size(ui_px(12.))
                                                .text_color(rgb(theme.muted))
                                                .child("Clearing saved scrollback..."),
                                        )
                                    } else if let Some(pane_uuid) = snapshot_pane_id {
                                        panel.child(
                                            button(
                                                SharedString::from(format!("clear-snapshot-{pane}")),
                                                "Clear saved scrollback",
                                                false,
                                                theme,
                                            )
                                            .on_click(cx.listener(move |view, _, _, cx| {
                                                view.clear_pane_cold_snapshot(pane_uuid, cx);
                                            })),
                                        )
                                    } else {
                                        panel
                                    }
                                }),
                        )
                    })
                    .when(highlighted, |leaf| {
                        leaf.child(
                            div()
                                .absolute()
                                .inset_0()
                                .border_2()
                                .border_color(rgb(theme.accent)),
                        )
                    })
                    .when(
                        !preview_only
                            && ui.connected
                            && ui.can_write()
                            && multi_pane
                            && cx.has_active_drag(),
                        |leaf| leaf.children(self.pane_drop_zones(&drag_target, theme, cx)),
                    )
                    .when(show_hover_close && ui.can_write() && multi_pane, |leaf| {
                        let title = tab
                            .nodes
                            .get(index)
                            .map(|n| n.title.clone())
                            .filter(|t| !t.is_empty())
                            .unwrap_or_else(|| "Pane".to_owned());
                        leaf.child(self.pane_hover_drag_handle(&drag_target, title, theme, cx))
                    })
                    .when(show_hover_close, |leaf| {
                        leaf.child(self.pane_hover_close_button(pane, close_target, theme, cx))
                    });
                region.child(leaf)
            }
            None => region,
        }
    }

    fn pane_hover_drag_handle(
        &self,
        target: &ViewSelection,
        title: String,
        theme: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let drag_hover_pane = target.pane_id.clone();
        let ws = target.workspace_id.clone();
        let tab = target.tab_id.clone();
        let pane = target.pane_id.clone();
        div()
            .id(SharedString::from(format!("drag-pane-{pane}")))
            .occlude()
            .absolute()
            .top(ui_px(4.))
            .right(ui_px(28.))
            .flex()
            .items_center()
            .justify_center()
            .w(ui_px(20.))
            .h(ui_px(20.))
            .rounded_sm()
            .bg(rgb(theme.panel))
            .border_1()
            .border_color(rgb(theme.border))
            .shadow_sm()
            .text_size(ui_px(11.))
            .line_height(ui_px(11.))
            .text_color(rgb(theme.muted))
            .cursor_grab()
            .hover(move |style| {
                style
                    .bg(rgb(theme.active_surface))
                    .border_color(rgb(theme.active_border))
                    .text_color(rgb(theme.text))
            })
            .on_hover(cx.listener(move |view, hovered: &bool, _, cx| {
                if view.pane_hover.set_drag(&drag_hover_pane, *hovered) {
                    cx.notify();
                }
            }))
            .on_drag(
                PaneDrag {
                    workspace_id: ws,
                    tab_id: tab,
                    pane_id: pane,
                },
                move |_, _, _, cx| cx.new(|_| PaneDragPreview(title.clone())),
            )
            .child("⋮⋮")
    }

    fn pane_drop_zones(
        &self,
        target: &ViewSelection,
        theme: ThemePalette,
        cx: &Context<Self>,
    ) -> [Div; 5] {
        use corvid_protocol::wire::PaneArrangeEdge;
        let accent = theme.accent;
        let tint = gpui::rgba((accent << 8) | 0x38);
        let specs = [
            PaneArrangeEdge::Top,
            PaneArrangeEdge::Bottom,
            PaneArrangeEdge::Left,
            PaneArrangeEdge::Right,
            PaneArrangeEdge::Swap,
        ];
        specs.map(|edge| {
            let ws = target.workspace_id.clone();
            let tab = target.tab_id.clone();
            let target_pane = target.pane_id.clone();
            let drop_ws = ws.clone();
            let drop_tab = tab.clone();
            let drop_target = target_pane.clone();
            div()
                .absolute()
                .map(|z| match edge {
                    PaneArrangeEdge::Top => z.top_0().left_0().right_0().h(gpui::relative(0.25)),
                    PaneArrangeEdge::Bottom => {
                        z.bottom_0().left_0().right_0().h(gpui::relative(0.25))
                    }
                    PaneArrangeEdge::Left => z
                        .top(gpui::relative(0.25))
                        .bottom(gpui::relative(0.25))
                        .left_0()
                        .w(gpui::relative(0.28)),
                    PaneArrangeEdge::Right => z
                        .top(gpui::relative(0.25))
                        .bottom(gpui::relative(0.25))
                        .right_0()
                        .w(gpui::relative(0.28)),
                    _ => z
                        .top(gpui::relative(0.25))
                        .bottom(gpui::relative(0.25))
                        .left(gpui::relative(0.28))
                        .right(gpui::relative(0.28)),
                })
                .border_2()
                .border_color(gpui::transparent_black())
                .can_drop(move |drag, _, _| {
                    drag.downcast_ref::<PaneDrag>().is_some_and(|drag| {
                        drag.workspace_id == ws && drag.tab_id == tab && drag.pane_id != target_pane
                    })
                })
                .drag_over::<PaneDrag>(move |style, _, _, _| {
                    style.border_color(rgb(accent)).bg(tint)
                })
                .on_drop(cx.listener(move |view, drag: &PaneDrag, _, _| {
                    if drag.workspace_id != drop_ws
                        || drag.tab_id != drop_tab
                        || drag.pane_id == drop_target
                    {
                        return;
                    }
                    if let Some(session) = &view.session {
                        session.rearrange_tab_panes(corvid_protocol::wire::RearrangeTabPanes {
                            expected_view_revision: None,
                            workspace_id: drop_ws.clone(),
                            tab_id: drop_tab.clone(),
                            operation: Some(
                                corvid_protocol::wire::rearrange_tab_panes::Operation::MovePane(
                                    corvid_protocol::wire::MoveTabPane {
                                        source_pane_id: drag.pane_id.clone(),
                                        target_pane_id: drop_target.clone(),
                                        edge: edge as i32,
                                    },
                                ),
                            ),
                        });
                    }
                }))
        })
    }

    pub(in crate::workspace) fn flip_active_split_orientation(&mut self) {
        let Some(selected) = self.selected.clone() else {
            return;
        };
        if let Some(session) = &self.session {
            session.rearrange_tab_panes(corvid_protocol::wire::RearrangeTabPanes {
                expected_view_revision: None,
                workspace_id: selected.workspace_id,
                tab_id: selected.tab_id,
                operation: Some(
                    corvid_protocol::wire::rearrange_tab_panes::Operation::FlipSplitAxis(
                        corvid_protocol::wire::FlipSplitAxis {
                            pane_id: selected.pane_id,
                        },
                    ),
                ),
            });
        }
    }

    pub(in crate::workspace) fn swap_active_pane(&mut self) {
        let Some((selected, inventory)) = self.navigation_target() else {
            return;
        };
        let Some(partner) = find_swap_partner_pane(
            &inventory,
            &selected.workspace_id,
            &selected.tab_id,
            &selected.pane_id,
        ) else {
            return;
        };
        if let Some(session) = &self.session {
            session.rearrange_tab_panes(corvid_protocol::wire::RearrangeTabPanes {
                expected_view_revision: None,
                workspace_id: selected.workspace_id,
                tab_id: selected.tab_id,
                operation: Some(
                    corvid_protocol::wire::rearrange_tab_panes::Operation::SwapPanes(
                        corvid_protocol::wire::SwapTabPanes {
                            pane_a_id: selected.pane_id,
                            pane_b_id: partner,
                        },
                    ),
                ),
            });
        }
    }

    fn pane_hover_close_button(
        &self,
        pane: &str,
        target: CloseView,
        theme: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let close_hover_pane = pane.to_owned();
        let mut close_button = div()
            .id(SharedString::from(format!("close-pane-{pane}")))
            .occlude()
            .absolute()
            .top(ui_px(4.))
            .right(ui_px(4.))
            .flex()
            .items_center()
            .justify_center()
            .w(ui_px(20.))
            .h(ui_px(20.))
            .rounded_sm()
            .bg(rgb(theme.panel))
            .border_1()
            .border_color(rgb(theme.border))
            .shadow_sm()
            .text_size(ui_px(13.))
            .line_height(ui_px(13.))
            .text_color(rgb(theme.muted))
            .cursor_pointer()
            .hover(move |style| {
                style
                    .bg(rgb(theme.active_surface))
                    .border_color(rgb(theme.active_border))
                    .text_color(rgb(theme.text))
            })
            .on_hover(cx.listener(move |view, hovered: &bool, _, cx| {
                if view.pane_hover.set_close(&close_hover_pane, *hovered) {
                    cx.notify();
                }
            }));
        for mouse_button in [MouseButton::Left, MouseButton::Middle, MouseButton::Right] {
            close_button =
                close_button.on_mouse_down(mouse_button, |_, _, cx| cx.stop_propagation());
        }
        close_button
            .on_click(cx.listener(move |view, _, window, cx| {
                cx.stop_propagation();
                view.pane_hover.clear();
                view.confirm_close("Close this pane?", target.clone(), window, cx);
            }))
            .child("×")
    }

    fn plugin_pane_preview_card(
        &self,
        title: &str,
        meta: &corvid_protocol::wire::PluginPaneState,
        theme: ThemePalette,
    ) -> Div {
        let heading = if title.is_empty() {
            meta.view_kind.as_str()
        } else {
            title
        };
        div()
            .flex()
            .flex_1()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(ui_px(8.))
            .p(ui_px(16.))
            .bg(rgb(theme.background))
            .child(pill_badge("Plugin pane", theme.active_surface, theme.muted))
            .child(
                div()
                    .text_size(ui_px(15.))
                    .text_color(rgb(theme.text))
                    .child(heading.to_owned()),
            )
            .child(
                div()
                    .text_size(ui_px(12.))
                    .text_color(rgb(theme.muted))
                    .child(format!("{} · {}", meta.plugin_id, meta.view_kind)),
            )
            .when_some(
                meta.status_summary.as_deref().filter(|s| !s.is_empty()),
                |card, summary| {
                    card.child(
                        div()
                            .max_w(ui_px(420.))
                            .text_center()
                            .text_size(ui_px(12.))
                            .text_color(rgb(theme.text))
                            .child(summary.to_owned()),
                    )
                },
            )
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

    fn read_only_pane(
        &self,
        pane: &str,
        ui: &Ui,
        live: bool,
        theme: ThemePalette,
        cx: &App,
    ) -> Div {
        if let Some(session) = self.session.clone().filter(|_| ui.connected && live) {
            div().flex_1().min_h_0().overflow_hidden().child(preview(
                session,
                pane.to_owned(),
                None,
                false,
                cx,
            ))
        } else {
            self.preview_status("No running terminal", theme)
        }
    }

    fn show_terminal_view(&self, ui: &Ui) -> bool {
        ui.keeps_terminal_view()
            && (self.terminal.is_some()
                || ui
                    .selected
                    .as_ref()
                    .zip(ui.inventory.as_ref())
                    .is_some_and(|(sel, inv)| inv.is_plugin_pane(sel)))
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
        let active_is_plugin = inventory.is_plugin_pane(selected);
        if self.zoom_pane && show_terminal && preview_tab.is_none() {
            let theme = cx.global::<Appearance>().palette();
            if active_is_plugin {
                return div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .children(self.plugin_panes.get(&selected.pane_id).cloned());
            }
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
                if let Some(plugin_meta) = node.plugin_pane.as_ref() {
                    return div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_h_0()
                        .child(self.plugin_pane_preview_card(&node.title, plugin_meta, theme));
                }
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
                    .child(self.read_only_pane(pane, ui, inventory.live(&target), theme, cx));
            }
            return self.panes(tab, 0, ui, inventory, cx);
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
            if active_is_plugin {
                return div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .children(self.plugin_panes.get(&selected.pane_id).cloned());
            }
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
            Some(tab)
                if tab
                    .nodes
                    .iter()
                    .any(|node| matches!(&node.body, Some(Node::PaneId(pane)) if *pane == selected.pane_id)) =>
            {
                self.panes(tab, 0, ui, inventory, cx)
            }
            _ if active_is_plugin => div()
                .flex_1()
                .min_h_0()
                .children(self.plugin_panes.get(&selected.pane_id).cloned()),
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

    #[test]
    fn pane_hover_state_handoffs_between_pane_and_close_button_without_flicker() {
        let mut hover = PaneHoverState::default();
        assert!(!hover.is_hovered("pane-a"));

        // Enter pane A.
        assert!(hover.set_pane("pane-a", true));
        assert!(hover.is_hovered("pane-a"));

        // Move onto occluded close button: close enters then pane leaves -> stays hovered without gap.
        assert!(!hover.set_close("pane-a", true));
        assert!(!hover.set_pane("pane-a", false));
        assert!(hover.is_hovered("pane-a"));

        // Move back from close button onto pane A: pane enters then close leaves -> stays hovered.
        assert!(!hover.set_pane("pane-a", true));
        assert!(!hover.set_close("pane-a", false));
        assert!(hover.is_hovered("pane-a"));

        // Reversed handoff order (pane leaves before close enters) still resolves to hovered.
        assert!(hover.set_pane("pane-a", false));
        assert!(hover.set_close("pane-a", true));
        assert!(hover.is_hovered("pane-a"));

        // Leaving close button clears pane A.
        assert!(hover.set_close("pane-a", false));
        assert!(!hover.is_hovered("pane-a"));

        // Sibling transition where B enters before A leaves never clobbers B.
        assert!(hover.set_pane("pane-a", true));
        assert!(hover.set_pane("pane-b", true));
        assert!(!hover.set_pane("pane-a", false));
        assert!(!hover.is_hovered("pane-a"));
        assert!(hover.is_hovered("pane-b"));

        // Explicit clear resets both fields.
        assert!(!hover.set_close("pane-b", true));
        assert!(hover.clear());
        assert!(!hover.is_hovered("pane-b"));
        assert!(!hover.clear());
    }
}
