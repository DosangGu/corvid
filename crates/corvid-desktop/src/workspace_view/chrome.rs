use super::*;
use corvid_protocol::wire::AgentBadge;
use gpui::{Anchor, MouseButton, anchored, deferred, px};

#[cfg(windows)]
use super::window_controls::{self, window_drag_region};
#[cfg(target_os = "macos")]
use crate::macos::window_drag_region;

#[derive(Clone)]
pub(super) enum MenuAction {
    RestoreAgents,
    Plugin {
        plugin_id: String,
        action_id: String,
    },
    NewWindow,
    Quit,
    Rename,
    NewTab,
    SplitRight,
    SplitDown,
    Zoom,
    Settings,
    Plugins,
    UpgradeDaemon,
    RestartPane,
    RestartAllOutdatedPanes,
    DisconnectOthers,
    Detach,
    ClosePane,
    CloseTab,
    CloseWorkspace,
}

impl WorkspaceView {
    pub(super) fn toggle_menu(
        &mut self,
        create: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.menu_open && self.menu_create == create {
            self.dismiss_overlay(window, cx);
            return;
        }
        self.navigation = None;
        self.set_leader(false, cx);
        self.switcher_open = false;
        self.menu_open = true;
        self.menu_create = create;
        self.menu_index = 0;
        window.focus(&self.setup_focus, cx);
        cx.notify();
    }

    fn menu_items(
        &self,
    ) -> Vec<(
        MenuAction,
        std::borrow::Cow<'static, str>,
        std::borrow::Cow<'static, str>,
    )> {
        let ui = self.session.as_ref().map(Session::ui);
        if self.menu_create {
            return if ui.as_ref().is_some_and(|ui| ui.can_write() && !ui.changing) {
                let mut items = vec![
                    (MenuAction::NewTab, "New tab".into(), "Ctrl+] → t".into()),
                    (
                        MenuAction::SplitRight,
                        "Split right".into(),
                        "Ctrl+] → p → r".into(),
                    ),
                    (
                        MenuAction::SplitDown,
                        "Split down".into(),
                        "Ctrl+] → p → d".into(),
                    ),
                ];
                if ui
                    .as_ref()
                    .is_some_and(|ui| !ui.direct_mode && ui.create_view_agent_supported)
                {
                    for entry in self.extensions.leader_commands() {
                        if let Some(key) = &entry.leader_key {
                            items.push((
                                MenuAction::Plugin {
                                    plugin_id: entry.plugin_id.clone(),
                                    action_id: entry.action_id.clone(),
                                },
                                format!("{}…", entry.title).into(),
                                format!("Ctrl+] → {key}").into(),
                            ));
                        }
                    }
                }
                items
            } else {
                Vec::new()
            };
        }
        let mut items = vec![
            (MenuAction::NewWindow, "New window".into(), "".into()),
            (
                MenuAction::Zoom,
                if self.zoom_pane {
                    "Restore split layout".into()
                } else {
                    "Expand active pane".into()
                },
                "".into(),
            ),
            (MenuAction::Settings, "Settings…".into(), "".into()),
            (MenuAction::Plugins, "Plugins…".into(), "".into()),
        ];
        if ui.as_ref().is_some_and(|ui| {
            !ui.direct_mode && ui.restore_supported && !ui.changing && ui.selected.is_some()
        }) {
            items.push((
                MenuAction::RestoreAgents,
                "Restore workspace agent sessions".into(),
                "".into(),
            ));
        }
        if let Some(ui) = ui.filter(|ui| ui.connected && !ui.changing) {
            if ui.can_write() && ui.naming_supported && ui.inventory_ready {
                items.push((
                    MenuAction::Rename,
                    "Rename tab…".into(),
                    "Ctrl+] → .".into(),
                ));
            }
            if !ui.direct_mode && ui.daemon_upgrade_available.is_some() {
                items.push((
                    MenuAction::UpgradeDaemon,
                    "Upgrade Corvid daemon…".into(),
                    "".into(),
                ));
            }
            if ui.can_restart() {
                let empty_dismissed = std::collections::HashSet::new();
                if active_outdated_terminal(&ui, &empty_dismissed).is_some() {
                    items.push((
                        MenuAction::RestartPane,
                        "Restart pane (upgrade host)…".into(),
                        "".into(),
                    ));
                }
                if let Some(selected) = ui.selected.as_ref()
                    && outdated_locations_in_workspace(&ui, &selected.workspace_id).len() > 1
                {
                    items.push((
                        MenuAction::RestartAllOutdatedPanes,
                        "Restart all legacy panes…".into(),
                        "".into(),
                    ));
                }
            }
            if !ui.direct_mode && ui.can_write() && ui.session_clients_supported {
                items.push((
                    MenuAction::DisconnectOthers,
                    "Disconnect other clients…".into(),
                    "".into(),
                ));
            }
            if !ui.direct_mode {
                items.push((
                    MenuAction::Detach,
                    "Detach · keep terminals running".into(),
                    "".into(),
                ));
            }
            if ui.can_close() {
                items.extend([
                    (
                        MenuAction::ClosePane,
                        "End this terminal…".into(),
                        "".into(),
                    ),
                    (MenuAction::CloseTab, "End this tab…".into(), "".into()),
                    (
                        MenuAction::CloseWorkspace,
                        if ui.direct_mode {
                            "End direct session…".into()
                        } else {
                            "End this workspace…".into()
                        },
                        "".into(),
                    ),
                ]);
            }
        }
        items.push((MenuAction::Quit, "Quit Corvid Desktop".into(), "".into()));
        items
    }

    pub(super) fn menu_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let items = self.menu_items();
        match event.keystroke.key.as_str() {
            "escape" => self.dismiss_overlay(window, cx),
            "up" => self.menu_index = self.menu_index.saturating_sub(1),
            "down" => self.menu_index = (self.menu_index + 1).min(items.len().saturating_sub(1)),
            "enter" => {
                if let Some((action, _, _)) = items.get(self.menu_index).cloned() {
                    self.run_menu_action(action, window, cx);
                }
            }
            _ => {}
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn run_menu_action(&mut self, action: MenuAction, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_overlay(window, cx);
        let ui = self.session.as_ref().map(Session::ui);
        let inventory = ui.as_ref().and_then(|ui| ui.inventory.as_ref());
        let workspace = inventory.and_then(|inventory| {
            inventory.workspaces.iter().find(|workspace| {
                self.selected
                    .as_ref()
                    .is_some_and(|selected| selected.workspace_id == workspace.workspace_id)
            })
        });
        match action {
            MenuAction::RestoreAgents => {
                if let Some(selected) = ui.as_ref().and_then(|ui| ui.selected.clone()) {
                    self.restore_agents(selected, false, None, window, cx);
                }
            }
            MenuAction::Plugin {
                plugin_id,
                action_id,
            } => self.invoke_plugin_action(
                &plugin_id,
                &action_id,
                corvid_extension_host::ActionOrigin::Command,
                window,
                cx,
            ),
            MenuAction::NewWindow => self.new_window(cx),
            MenuAction::Quit => self.windows.quit(cx),
            MenuAction::Rename => self.open_naming(window, cx),
            MenuAction::NewTab => self.create(Target::TabLabel(format!(
                "Shell {}",
                workspace.map_or(1, |workspace| workspace.tabs.len() + 1)
            ))),
            MenuAction::SplitRight => self.create(Target::SplitAxis(SplitAxis::Horizontal as i32)),
            MenuAction::SplitDown => self.create(Target::SplitAxis(SplitAxis::Vertical as i32)),
            MenuAction::Zoom => self.zoom_pane = !self.zoom_pane,
            MenuAction::Settings => self.open_management(management::Page::Connections, window, cx),
            MenuAction::Plugins => self.open_plugins(window, cx),
            MenuAction::UpgradeDaemon => {
                if let Some(session) = &self.session {
                    session.upgrade_daemon();
                }
            }
            MenuAction::RestartPane => {
                let empty_dismissed = std::collections::HashSet::new();
                if let Some(ui) = self.session.as_ref().map(Session::ui)
                    && let Some((_, _, location)) = active_outdated_terminal(&ui, &empty_dismissed)
                {
                    self.confirm_restart_panes(
                        "Restart this pane with the updated terminal host?",
                        vec![location],
                        window,
                        cx,
                    );
                }
            }
            MenuAction::RestartAllOutdatedPanes => {
                if let Some(ui) = self.session.as_ref().map(Session::ui)
                    && let Some(selected) = ui.selected.as_ref()
                {
                    let targets = outdated_locations_in_workspace(&ui, &selected.workspace_id);
                    if !targets.is_empty() {
                        self.confirm_restart_panes(
                            "Restart all legacy panes with the updated terminal host?",
                            targets,
                            window,
                            cx,
                        );
                    }
                }
            }
            MenuAction::DisconnectOthers => self.disconnect_others(window, cx),
            MenuAction::Detach => {
                self.lifetime.stop_active();
                window.focus(&self.setup_focus, cx);
            }
            MenuAction::ClosePane | MenuAction::CloseTab | MenuAction::CloseWorkspace => {
                if let Some(selected) = &self.selected {
                    let (title, tab_id, pane_id) = match action {
                        MenuAction::ClosePane => (
                            "End this terminal?",
                            Some(selected.tab_id.clone()),
                            Some(selected.pane_id.clone()),
                        ),
                        MenuAction::CloseTab => (
                            "End this tab and its terminals?",
                            Some(selected.tab_id.clone()),
                            None,
                        ),
                        _ => (
                            if ui.as_ref().is_some_and(|ui| ui.direct_mode) {
                                "End this direct session and its terminals?"
                            } else {
                                "End this workspace and its terminals?"
                            },
                            None,
                            None,
                        ),
                    };
                    self.confirm_close(
                        title,
                        CloseView {
                            workspace_id: selected.workspace_id.clone(),
                            tab_id,
                            pane_id,
                            ..Default::default()
                        },
                        window,
                        cx,
                    );
                }
            }
        }
        cx.notify();
    }

    fn toolbar(
        &self,
        ui: Option<&Ui>,
        workspace: Option<&WorkspaceState>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let title = toolbar_title(
            self.destination.as_ref(),
            workspace.map(|workspace| workspace.label.as_str()),
        );
        let switcher_on_right = cfg!(target_os = "macos");
        let switcher = |cx: &mut Context<Self>| {
            div()
                .relative()
                .flex_none()
                .max_w(ui_px(250.))
                .child(
                    title::button(
                        button_frame("workspaces", self.switcher_open).max_w(ui_px(250.)),
                        title.clone(),
                        Some("▾"),
                    )
                    .on_click(cx.listener(|view, _, window, cx| view.toggle_switcher(window, cx))),
                )
                .when(self.switcher_open, |trigger| {
                    let position = div().absolute().top_full().mt(ui_px(4.));
                    let (position, anchor) = if switcher_on_right {
                        (position.right_0(), Anchor::TopRight)
                    } else {
                        (position.left_0(), Anchor::TopLeft)
                    };
                    // Keep the picker above the backdrop while laying it out with the trigger.
                    trigger.child(
                        position.child(deferred(
                            anchored()
                                .anchor(anchor)
                                .snap_to_window()
                                .child(self.switcher_panel(window, cx)),
                        )),
                    )
                })
        };
        let tabs = div()
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .when_some(ui.zip(workspace), |bar, (ui, workspace)| {
                bar.child(self.tabs(workspace, ui, window, cx))
            });
        #[cfg(any(windows, target_os = "macos"))]
        let tabs = tabs
            .h_full()
            .when(ui.zip(workspace).is_none(), window_drag_region);
        #[cfg(windows)]
        let drag_region = Some(window_controls::caption_spacer());
        #[cfg(target_os = "macos")]
        let drag_region = Some(window_drag_region(div().w(px(18.)).flex_none().h_full()));
        #[cfg(not(any(windows, target_os = "macos")))]
        let drag_region: Option<Div> = None;

        let bar = div()
            .flex()
            .flex_none()
            .items_center()
            .h(ui_px(40.))
            .gap(ui_px(5.))
            .px(ui_px(8.))
            .bg(rgb(PANEL))
            .border_b_1()
            .border_color(rgb(BORDER))
            .when(cfg!(target_os = "macos"), |bar| bar.min_h(px(40.)))
            .when(
                cfg!(target_os = "macos") && !window.is_fullscreen(),
                |bar| {
                    // AppKit's controls are measured in unscaled points.
                    bar.pl(px(76.))
                },
            )
            .when(!switcher_on_right, |bar| bar.child(switcher(cx)))
            .child(tabs)
            .children(drag_region)
            .when(switcher_on_right, |bar| bar.child(switcher(cx)))
            .when(ui.is_some_and(Ui::can_write), |bar| {
                bar.child(
                    button("create-menu", "+", self.menu_open && self.menu_create).on_click(
                        cx.listener(|view, _, window, cx| view.toggle_menu(true, window, cx)),
                    ),
                )
            })
            .when(
                ui.is_some_and(|ui| ui.connected && !ui.direct_mode),
                |bar| {
                    bar.children(self.extensions.toolbar_items().iter().map(|item| {
                        let plugin_id = item.plugin_id.clone();
                        let action_id = item.action_id.clone();
                        let highlighted = item.highlighted || item.badge_count > 0;
                        button(
                            format!("plugin-toolbar-{}-{}", item.plugin_id, item.item_id),
                            item.label.clone(),
                            highlighted,
                        )
                        .when(highlighted, |btn| btn.text_color(rgb(NAVIGATION_HIGHLIGHT)))
                        .on_click(cx.listener(
                            move |view, _, window, cx| {
                                view.invoke_plugin_action(
                                    &plugin_id,
                                    &action_id,
                                    corvid_extension_host::ActionOrigin::Toolbar,
                                    window,
                                    cx,
                                );
                            },
                        ))
                    }))
                },
            )
            .child(
                div()
                    .relative()
                    .flex_none()
                    .child(
                        button(
                            "commands",
                            "Ctrl+] Commands",
                            self.leader || self.navigation.is_some(),
                        )
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.toggle_commands(window, cx);
                        })),
                    )
                    .when_some(self.navigation_panel(window, cx), |trigger, panel| {
                        trigger.child(
                            div()
                                .absolute()
                                .top_full()
                                .right_0()
                                .mt(ui_px(4.))
                                .child(deferred(
                                    anchored()
                                        .anchor(Anchor::TopRight)
                                        .snap_to_window()
                                        .child(panel),
                                )),
                        )
                    }),
            )
            .child(
                button("workspace-menu", "⋯", self.menu_open && !self.menu_create).on_click(
                    cx.listener(|view, _, window, cx| view.toggle_menu(false, window, cx)),
                ),
            );
        #[cfg(windows)]
        let bar = bar.when(!window.is_fullscreen(), |bar| {
            bar.pr_0()
                // Leave GPUI's top-edge resize hit test clear in restored windows.
                .when(!window.is_maximized(), |bar| bar.pt(px(5.)))
                .child(window_controls::render(window))
        });
        bar
    }

    fn tabs(
        &self,
        workspace: &WorkspaceState,
        ui: &Ui,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let selected = ui.selected.as_ref().map(|view| view.tab_id.as_str());
        let highlighted = self
            .navigation
            .as_ref()
            .and_then(|mode| mode.highlighted_tab(&workspace.workspace_id));
        let inventory = ui.inventory.as_ref();
        let reorder_view = self.session.as_ref().and_then(Session::tab_reorder_view);
        self.tab_bar.render(workspace.tabs.iter().filter_map(|tab| {
            let (target, open) = self.choose(workspace, tab, inventory?)?;
            let active = selected == Some(tab.tab_id.as_str());
            let previewed = highlighted == Some(tab.tab_id.as_str());
            let fill = if previewed {
                BORDER
            } else if active {
                ACTIVE_FILL
            } else {
                PANEL
            };
            let attention = ui.connected
                && ui.inventory_ready
                && inventory?.agents.iter().any(|agent| {
                    agent.terminal_available
                        && agent.badge == AgentBadge::NeedsInput as i32
                        && agent
                            .location
                            .as_ref()
                            .is_some_and(|location| location.tab_id == tab.tab_id)
                });
            let program_summary = (ui.connected && ui.inventory_ready && !attention)
                .then(|| {
                    inventory?
                        .terminals
                        .iter()
                        .filter(|terminal| {
                            terminal.location.as_ref().is_some_and(|location| {
                                location.workspace_id == workspace.workspace_id
                                    && location.tab_id == tab.tab_id
                            })
                        })
                        .filter_map(|terminal| terminal.program_status.as_ref())
                        .max_by_key(|status| status.summary_priority())
                        .map(|status| status.label())
                })
                .flatten();
            let outdated_tab = ui.connected
                && ui.inventory_ready
                && inventory.is_some_and(|inventory| {
                    inventory.terminals.iter().any(|terminal| {
                        terminal.host_outdated
                            && terminal.location.as_ref().is_some_and(|location| {
                                location.workspace_id == workspace.workspace_id
                                    && location.tab_id == tab.tab_id
                            })
                    })
                });
            let title = tab_display_title(&tab.label, program_summary);
            let badge = if attention {
                Some("!")
            } else if outdated_tab {
                Some("•")
            } else {
                None
            };
            let button = title::button(
                button_frame("select-tab", active)
                    .bg(rgb(fill))
                    .when(previewed && !active, |button| button.text_color(rgb(TEXT)))
                    .min_w_0()
                    .flex_shrink(1.),
                title.clone(),
                badge,
            )
            .on_click(cx.listener(move |view, _, window, cx| {
                view.dismiss_overlay(window, cx);
                view.open_pane(target.clone(), open, window, cx);
            }))
            .when_some(reorder_view.clone(), |button, view| {
                tab_bar::TabDrag {
                    window: window.window_handle(),
                    view,
                    workspace: workspace.workspace_id.clone(),
                    tab: tab.tab_id.clone(),
                }
                .title_button(button, title)
            });
            Some((
                tab.tab_id.as_str(),
                div()
                    .id(SharedString::from(tab.tab_id.clone()))
                    .relative()
                    .flex()
                    .flex_none()
                    .items_center()
                    .rounded_md()
                    .bg(rgb(fill))
                    .when(active, |tab| {
                        tab.border_1().border_color(rgb(ACTIVE_BORDER))
                    })
                    .p(px(1.))
                    .max_w(ui_px(240.))
                    .child(button)
                    .when(ui.can_close(), |row| {
                        row.child(Self::close_button(
                            "close-tab",
                            "End this tab and its terminals?",
                            CloseView {
                                workspace_id: workspace.workspace_id.clone(),
                                tab_id: Some(tab.tab_id.clone()),
                                ..Default::default()
                            },
                            cx,
                        ))
                    })
                    .when(reorder_view.is_some(), |row| {
                        row.children(tab_bar::drop_zones(
                            &workspace.workspace_id,
                            &tab.tab_id,
                            cx,
                        ))
                    }),
            ))
        }))
    }

    fn action_menu(&self, cx: &mut Context<Self>) -> Div {
        let panel = div()
            .id("action-menu")
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .flex()
            .flex_col()
            .w(ui_px(350.))
            .max_w_full()
            .p(ui_px(7.))
            .gap(ui_px(2.))
            .rounded_md()
            .bg(rgb(PANEL))
            .border_1()
            .border_color(rgb(BORDER))
            .children(self.menu_items().into_iter().enumerate().map(
                |(index, (action, label, shortcut))| {
                    div()
                        .id(("menu-action", index))
                        .flex()
                        .justify_between()
                        .items_center()
                        .gap(ui_px(12.))
                        .px(ui_px(10.))
                        .py(ui_px(6.))
                        .rounded_md()
                        .bg(rgb(if index == self.menu_index {
                            ACTIVE_FILL
                        } else {
                            PANEL
                        }))
                        .text_size(ui_px(13.))
                        .text_color(rgb(TEXT))
                        .cursor_pointer()
                        .hover(|style| style.bg(rgb(ACTIVE_FILL)))
                        .child(label)
                        .child(
                            div()
                                .text_size(ui_px(11.))
                                .text_color(rgb(MUTED))
                                .child(shortcut),
                        )
                        .on_click(cx.listener(move |view, _, window, cx| {
                            view.run_menu_action(action.clone(), window, cx)
                        }))
                },
            ));
        self.overlay(panel, true, cx)
    }

    fn status_message(&self, ui: Option<&Ui>) -> Option<String> {
        if self.host_switch.is_some() {
            return Some("Switching connection…".into());
        }
        if let Some(error) = &self.error {
            return Some(error.clone());
        }
        ui_status_message(ui?)
    }

    fn restore_errors(&self, ui: &Ui, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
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
                            row.child(
                                button(format!("retry-{}", target.pane_id), "Retry", false)
                                    .on_click(cx.listener(move |view, _, window, cx| {
                                        view.restore_agents(retry.clone(), true, None, window, cx);
                                    })),
                            )
                            .child(
                                button(format!("shell-{}", target.pane_id), "Open shell", false)
                                    .on_click(cx.listener(move |view, _, window, cx| {
                                        view.select(target.clone(), true, window, cx);
                                    })),
                            )
                        })
                })),
        )
    }

    fn legacy_host_banner(&self, ui: &Ui, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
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
                            row.child(
                                button("restart-legacy-pane", "Restart pane", true).on_click(
                                    cx.listener(move |view, _, window, cx| {
                                        view.confirm_restart_panes(
                                            "Restart this pane with the updated terminal host?",
                                            vec![location.clone()],
                                            window,
                                            cx,
                                        );
                                    }),
                                ),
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

impl Render for WorkspaceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        window.set_rem_size(cx.global::<Appearance>().rem_size());
        let ui = self.session.as_ref().map(Session::ui);
        let selected = ui.as_ref().and_then(|ui| ui.selected.as_ref());
        let highlighted = selected.and_then(|selected| {
            self.navigation
                .as_ref()?
                .highlighted_tab(&selected.workspace_id)
        });
        let preview_tab = selected
            .zip(highlighted)
            .and_then(|(selected, tab)| (selected.tab_id != tab).then_some(tab));
        if let Some(session) = &self.session {
            session.set_preview_tab(preview_tab);
        }
        if !cx.has_active_drag() {
            self.tab_bar.select(
                highlighted.or_else(|| selected.map(|selected| selected.tab_id.as_str())),
                highlighted.is_some(),
            );
        }
        let inventory = ui.as_ref().and_then(|ui| ui.inventory.as_ref());
        let workspace = ui
            .as_ref()
            .and_then(|ui| ui.selected.as_ref())
            .and_then(|selected| {
                inventory?
                    .workspaces
                    .iter()
                    .find(|workspace| workspace.workspace_id == selected.workspace_id)
            });
        let status = self.status_message(ui.as_ref());
        let reconnect = !self.connecting(ui.as_ref())
            && ui
                .as_ref()
                .is_some_and(|ui| ui.ssh_offline || ui.inventory_offline);
        let keep_terminal = ui
            .as_ref()
            .is_some_and(|ui| ui.connected || (ui.reconnecting && self.terminal.is_some()));
        let content = if let Some((ui, inventory)) = ui.as_ref().zip(inventory) {
            self.terminal_layout(ui, inventory, preview_tab, cx)
                .into_any_element()
        } else if keep_terminal {
            div()
                .flex_1()
                .min_h_0()
                .children(self.terminal.iter().cloned())
                .into_any_element()
        } else {
            self.terminal_placeholder(ui.as_ref(), cx)
                .into_any_element()
        };
        let mut root = div()
            .id("corvid-workspace")
            .font(crate::desktop_font::with_symbols(".SystemUIFont"))
            .relative()
            .track_focus(&self.setup_focus)
            .capture_key_down(cx.listener(Self::key_down))
            .on_mouse_move(cx.listener(|view, event: &gpui::MouseMoveEvent, _, _| {
                if let Some((_, pending)) = view.pending_pane_pointer.as_mut() {
                    pending.record_move(
                        event.position,
                        event.pressed_button,
                        event.modifiers,
                        pending.surface.0.contains(&event.position),
                    );
                }
            }));
        for button in [
            gpui::MouseButton::Left,
            gpui::MouseButton::Middle,
            gpui::MouseButton::Right,
        ] {
            root = root
                .on_mouse_up(
                    button,
                    cx.listener(move |view, event: &gpui::MouseUpEvent, _, _| {
                        if let Some((_, pending)) = view.pending_pane_pointer.as_mut() {
                            pending.record_release(
                                button,
                                event.position,
                                event.modifiers,
                                pending.surface.0.contains(&event.position),
                            );
                        }
                    }),
                )
                .on_mouse_up_out(
                    button,
                    cx.listener(move |view, event: &gpui::MouseUpEvent, _, _| {
                        if let Some((_, pending)) = view.pending_pane_pointer.as_mut() {
                            pending.record_release(button, event.position, event.modifiers, false);
                        }
                    }),
                );
        }
        root.flex()
            .flex_col()
            .size_full()
            .bg(rgb(BACKGROUND))
            .child(self.toolbar(ui.as_ref(), workspace, window, cx))
            .when_some(
                ui.as_ref().and_then(|ui| self.restore_errors(ui, cx)),
                |root, errors| root.child(errors),
            )
            .when_some(
                ui.as_ref().and_then(|ui| self.legacy_host_banner(ui, cx)),
                |root, banner| root.child(banner),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .child(content),
            )
            .when_some(status, |root, message| {
                root.child(
                    div()
                        .absolute()
                        .bottom_0()
                        .left_0()
                        .right_0()
                        .px(ui_px(12.))
                        .py(ui_px(5.))
                        .bg(rgb(PANEL))
                        .text_size(ui_px(12.))
                        .text_color(rgb(TEXT))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(ui_px(8.))
                        .child(message)
                        .when(reconnect, |row| {
                            row.child(button("reconnect-ssh", "Reconnect", true).on_click(
                                cx.listener(|view, _, window, cx| view.reconnect_ssh(window, cx)),
                            ))
                        }),
                )
            })
            .when(
                self.switcher_open || self.leader || self.navigation.is_some(),
                |root| root.child(self.overlay_backdrop(cx)),
            )
            .when(self.menu_open, |root| root.child(self.action_menu(cx)))
            .when(self.naming.is_some(), |root| {
                root.child(self.naming_panel(cx))
            })
            .when(self.creation.is_some(), |root| {
                root.child(self.creation_panel(window, cx))
            })
            .when(
                self.naming.is_none()
                    && self.creation.is_none()
                    && (self.leader || self.navigation.is_some() || self.switcher_open),
                |root| {
                    let entity = cx.entity();
                    let focus = self.setup_focus.clone();
                    root.child(
                        gpui::canvas(
                            |_, _, _| (),
                            move |bounds, _, window, cx| {
                                window.handle_input(
                                    &focus,
                                    gpui::ElementInputHandler::new(bounds, entity.clone()),
                                    cx,
                                );
                            },
                        )
                        .absolute()
                        .w_0()
                        .h_0(),
                    )
                },
            )
    }
}

fn ui_status_message(ui: &Ui) -> Option<String> {
    if ui.connected && ui.inventory_offline {
        return Some("Workspace updates stopped. The terminal is still connected.".into());
    }
    if ui.connected && !ui.inventory_ready {
        return Some("Syncing workspaces…".into());
    }
    if ui.connected && ui.changing {
        return Some("Updating terminal view…".into());
    }
    if ui.restore_results.iter().any(|result| {
        result.location == ui.selected
            && result
                .error
                .as_ref()
                .is_some_and(|error| error.message == ui.message)
    }) {
        return None;
    }
    if !ui.connected || (!ui.message.is_empty() && ui.message != "Attached to Corvid daemon") {
        return Some(ui.message.clone());
    }
    None
}

fn workspace_header_title(location: &str, workspace_label: Option<&str>) -> String {
    let location = corvid_core::layout::clean_title(location);
    workspace_label.map_or(location.clone(), |label| {
        format!("{location} / {}", corvid_core::layout::clean_title(label))
    })
}

fn toolbar_title(destination: Option<&Destination>, workspace_label: Option<&str>) -> String {
    let location = destination.map_or("Local", Destination::label);
    if destination.is_some_and(Destination::is_direct) {
        format!("{} · Direct", corvid_core::layout::clean_title(location))
    } else {
        workspace_header_title(location, workspace_label)
    }
}

fn active_outdated_terminal(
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

fn outdated_locations_in_workspace(ui: &Ui, workspace_id: &str) -> Vec<ViewSelection> {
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

fn tab_display_title(tab_label: &str, program_summary: Option<&str>) -> String {
    let label = corvid_core::layout::clean_title(tab_label);
    program_summary.map_or(label.clone(), |summary| format!("{label} · {summary}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_ui(connected: bool, direct_mode: bool, message: &str) -> Ui {
        Ui {
            restore_supported: false,
            recovery_supported: false,
            restore_results: Vec::new(),
            restore_unavailable: false,
            naming_supported: true,
            split_target_supported: true,
            create_view_agent_supported: false,
            command_history_supported: false,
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
            close_supported: true,
            restart_supported: true,
            reorder_supported: false,
            tab_preview_supported: false,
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

    #[test]
    fn ui_status_message_hides_connected_daemon_and_direct_idle_messages() {
        assert_eq!(
            ui_status_message(&test_ui(true, false, "Attached to Corvid daemon")),
            None
        );
        assert_eq!(ui_status_message(&test_ui(true, true, "")), None);
        assert_eq!(
            ui_status_message(&test_ui(true, true, "Temporary warning")),
            Some("Temporary warning".into())
        );
        assert_eq!(
            ui_status_message(&test_ui(false, true, "Direct terminal closed.")),
            Some("Direct terminal closed.".into())
        );

        let mut reconnecting = test_ui(
            false,
            false,
            "Reconnecting to the existing Corvid terminal…",
        );
        reconnecting.reconnecting = true;
        assert_eq!(
            ui_status_message(&reconnecting),
            Some("Reconnecting to the existing Corvid terminal…".into())
        );
    }

    #[test]
    fn workspace_and_tab_titles_strip_bidi_and_control_chars_preserving_rtl() {
        assert_eq!(
            workspace_header_title("prod\u{202e}box", Some("app\u{202e}\nname")),
            "prodbox / appname"
        );
        assert_eq!(
            tab_display_title("tab\u{2066}one\u{0007}", Some("Working")),
            "tabone · Working"
        );
        assert_eq!(
            workspace_header_title("Local", Some("مشروع")),
            "Local / مشروع"
        );
        assert_eq!(tab_display_title("שלום", None), "שלום");
    }

    #[test]
    fn toolbar_title_distinguishes_direct_and_daemon_destinations() {
        let alias = SshAlias::new("work-box".into()).unwrap();
        assert_eq!(
            toolbar_title(Some(&Destination::DirectLocal), Some("ignored")),
            "Local · Direct"
        );
        assert_eq!(
            toolbar_title(Some(&Destination::DirectSsh(alias.clone())), None),
            "work-box · Direct"
        );
        assert_eq!(
            toolbar_title(Some(&Destination::Local), Some("API")),
            "Local / API"
        );
        assert_eq!(
            toolbar_title(Some(&Destination::Ssh(alias)), None),
            "work-box"
        );
        assert_eq!(toolbar_title(None, None), "Local");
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
