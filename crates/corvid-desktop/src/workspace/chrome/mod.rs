pub(in crate::workspace) mod banners;
pub(super) mod tab_bar;
pub(super) mod title;
mod title_bar;
pub(super) mod toast;
#[cfg(windows)]
pub(super) mod window_controls;

#[cfg(test)]
pub(in crate::workspace) use banners::test_ui;

use super::*;

impl Render for WorkspaceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        window.set_rem_size(cx.global::<Appearance>().rem_size());
        if let Some(session) = &self.session {
            session.drop_evicted_images(window);
        }
        for live in self.direct_sessions.values() {
            live.session.drop_evicted_images(window);
        }
        let ui = self.synced_ui.clone();
        let transition_in_flight = self.transition_in_flight();
        self.clear_stale_pending_preview(ui.as_ref(), transition_in_flight);
        let selected = ui.as_ref().and_then(|ui| ui.selected.as_ref());
        let highlighted = selected.and_then(|selected| {
            self.navigation
                .as_ref()?
                .highlighted_tab(&selected.workspace_id)
        });
        let daemon_preview_tab = selected
            .zip(highlighted)
            .and_then(|(selected, tab)| (selected.tab_id != tab).then_some(tab));
        let pending_preview = ui.as_ref().zip(selected).and_then(|(ui, selected)| {
            self.pending_preview_tab_for(&selected.workspace_id, ui, transition_in_flight)
                .map(str::to_owned)
        });
        let render_preview_tab = daemon_preview_tab.or(pending_preview.as_deref());
        if let Some(session) = &self.session {
            session.set_preview_tab(daemon_preview_tab);
        }
        if !cx.has_active_drag() {
            self.tab_bar.select(
                highlighted
                    .or(pending_preview.as_deref())
                    .or_else(|| selected.map(|selected| selected.tab_id.as_str())),
                highlighted.is_some() || pending_preview.is_some(),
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
        let keep_terminal = ui
            .as_ref()
            .is_some_and(|ui| ui.connected || (ui.reconnecting && self.terminal.is_some()));
        let showing_placeholder = match ui.as_ref().zip(inventory) {
            Some((ui, _)) => ui.selected.is_none(),
            None => !keep_terminal,
        };
        let content = if let Some((ui, inventory)) = ui.as_ref().zip(inventory) {
            self.terminal_layout(ui, inventory, render_preview_tab, cx)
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
            .font(crate::config::desktop_font::with_symbols(".SystemUIFont"))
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
        let theme = cx.global::<Appearance>().palette();
        #[cfg(target_os = "macos")]
        {
            let window_title = macos_window_title(
                self.destination.as_ref(),
                workspace.map(|w| w.label.as_str()),
            );
            if self.last_window_title.as_deref() != Some(window_title.as_str()) {
                window.set_window_title(&window_title);
                self.last_window_title = Some(window_title);
            }
            let capabilities = self.menu_capabilities(ui.as_ref());
            root = attach_workspace_macos_actions(root, self.windows.clone(), capabilities, cx);
        }
        root.flex()
            .flex_col()
            .size_full()
            .bg(rgb(theme.background))
            .child(self.toolbar(
                ui.as_ref(),
                workspace,
                pending_preview.as_deref(),
                window,
                cx,
            ))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .child(content),
            )
            .when_some(
                self.toast_stack(ui.as_ref(), showing_placeholder, cx),
                |root, stack| root.child(stack),
            )
            .when(
                self.switcher_open
                    || self.leader
                    || matches!(
                        self.navigation,
                        Some(navigation::Overlay::Tabs { .. } | navigation::Overlay::Panes { .. })
                    ),
                |root| root.child(self.overlay_backdrop(cx)),
            )
            .when_some(self.command_palette_panel(window, cx), |root, palette| {
                root.child(palette)
            })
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
                    && (self.leader
                        || matches!(
                            self.navigation,
                            Some(
                                navigation::Overlay::Tabs { .. }
                                    | navigation::Overlay::Panes { .. }
                            )
                        )),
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

#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::workspace) struct WorkspaceMenuCapabilities {
    pub(in crate::workspace) new_tab: bool,
    pub(in crate::workspace) split: bool,
    pub(in crate::workspace) close_pane: bool,
    pub(in crate::workspace) close_tab: bool,
    pub(in crate::workspace) copy_last_output: bool,
    pub(in crate::workspace) search_history: bool,
    pub(in crate::workspace) browse_history: bool,
    pub(in crate::workspace) command_palette: bool,
    pub(in crate::workspace) switch_tab: bool,
    pub(in crate::workspace) rename_tab: bool,
    pub(in crate::workspace) toggle_zoom: bool,
    pub(in crate::workspace) new_workspace: bool,
    pub(in crate::workspace) restore_sessions: bool,
    pub(in crate::workspace) reconnect: bool,
    pub(in crate::workspace) detach: bool,
    pub(in crate::workspace) disconnect_others: bool,
    pub(in crate::workspace) close_workspace: bool,
}

#[cfg(any(target_os = "macos", test))]
impl WorkspaceMenuCapabilities {
    #[allow(clippy::too_many_arguments)]
    pub(in crate::workspace) fn compute(
        ui: Option<&Ui>,
        selected: Option<&ViewSelection>,
        has_terminal: bool,
        is_direct_mode: bool,
        zoom_pane: bool,
        has_creation: bool,
        has_naming: bool,
        active_tab_count: usize,
        active_pane_count: usize,
    ) -> Self {
        let can_write = ui.is_some_and(|ui| ui.can_write() && !ui.changing);
        let can_close = ui.is_some_and(|ui| ui.can_close() && !ui.changing) && selected.is_some();
        let has_nav_target = ui.is_some_and(|ui| {
            ui.connected && ui.can_write() && ui.selected.is_some() && ui.inventory.is_some()
        });
        let inventory_ready = ui.is_some_and(|ui| ui.inventory_ready);
        Self {
            new_tab: can_write,
            split: can_write,
            close_pane: can_close,
            close_tab: can_close,
            copy_last_output: has_terminal,
            search_history: has_terminal,
            browse_history: has_terminal,
            command_palette: !has_creation && !has_naming,
            switch_tab: has_nav_target && active_tab_count > 1,
            rename_tab: can_write && has_nav_target && inventory_ready,
            toggle_zoom: has_terminal && (zoom_pane || active_pane_count > 1),
            new_workspace: !has_creation,
            restore_sessions: ui.is_some_and(|ui| {
                !ui.direct_mode && ui.restore_supported && !ui.changing && ui.selected.is_some()
            }),
            reconnect: ui.is_some_and(|ui| ui.ssh_offline && !ui.changing),
            detach: has_terminal && !is_direct_mode,
            disconnect_others: ui.is_some_and(|ui| {
                !ui.direct_mode
                    && ui.connected
                    && !ui.changing
                    && ui.can_write()
                    && ui.session_clients_supported
            }),
            close_workspace: can_close,
        }
    }
}

#[cfg(any(target_os = "macos", test))]
fn macos_window_title(destination: Option<&Destination>, workspace_label: Option<&str>) -> String {
    let title = title_bar::toolbar_title(destination, workspace_label);
    let cleaned = title.trim();
    if cleaned.is_empty() {
        "Corvid Desktop".to_owned()
    } else {
        format!("Corvid — {cleaned}")
    }
}

#[cfg(target_os = "macos")]
impl WorkspaceView {
    fn menu_capabilities(&self, ui: Option<&Ui>) -> WorkspaceMenuCapabilities {
        let active_nav = self.navigation_target();
        let (active_tab_count, active_pane_count) = active_nav
            .as_ref()
            .and_then(|(sel, inventory)| {
                let workspace = inventory
                    .workspaces
                    .iter()
                    .find(|ws| ws.workspace_id == sel.workspace_id)?;
                let tab_count = workspace.tabs.len();
                let pane_count = workspace
                    .tabs
                    .iter()
                    .find(|tab| tab.tab_id == sel.tab_id)
                    .map_or(0, |tab| {
                        tab.nodes
                            .iter()
                            .filter(|node| matches!(node.body, Some(Node::PaneId(_))))
                            .count()
                    });
                Some((tab_count, pane_count))
            })
            .unwrap_or((0, 0));
        WorkspaceMenuCapabilities::compute(
            ui,
            self.selected.as_ref(),
            self.terminal.is_some(),
            self.is_direct_mode(),
            self.zoom_pane,
            self.creation.is_some(),
            self.naming.is_some(),
            active_tab_count,
            active_pane_count,
        )
    }

    pub(in crate::workspace) fn toggle_command_palette(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(self.navigation, Some(navigation::Overlay::Commands { .. })) {
            self.dismiss_overlay(window, cx);
        } else {
            if self
                .terminal
                .as_ref()
                .is_some_and(|terminal| terminal.read(cx).has_marked_text())
            {
                shortcuts::complete_ime_composition(window, cx);
            }
            self.show_commands(window, cx);
        }
    }
}

#[cfg(target_os = "macos")]
fn attach_workspace_macos_actions(
    root: Stateful<Div>,
    windows: DesktopWindows,
    caps: WorkspaceMenuCapabilities,
    cx: &mut Context<WorkspaceView>,
) -> Stateful<Div> {
    use crate::platform::macos;
    use corvid_core::navigation::WorkspaceCommand;

    let root = macos::attach_window_actions(root, windows);
    root.on_action(cx.listener(|view, _: &macos::SwitchWorkspace, window, cx| {
        view.run_command(
            navigation::Command::Workspace(WorkspaceCommand::Workspaces),
            navigation::CommandSource::Direct,
            window,
            cx,
        );
    }))
    .when(caps.new_tab, |root| {
        root.on_action(cx.listener(|view, _: &macos::NewTab, window, cx| {
            view.run_menu_action(title_bar::MenuAction::NewTab, window, cx);
        }))
    })
    .when(caps.split, |root| {
        root.on_action(cx.listener(|view, _: &macos::SplitRight, window, cx| {
            view.run_menu_action(title_bar::MenuAction::SplitRight, window, cx);
        }))
        .on_action(cx.listener(|view, _: &macos::SplitDown, window, cx| {
            view.run_menu_action(title_bar::MenuAction::SplitDown, window, cx);
        }))
    })
    .when(caps.close_pane, |root| {
        root.on_action(cx.listener(|view, _: &macos::ClosePane, window, cx| {
            view.run_menu_action(title_bar::MenuAction::ClosePane, window, cx);
        }))
    })
    .when(caps.close_tab, |root| {
        root.on_action(cx.listener(|view, _: &macos::CloseTab, window, cx| {
            view.run_menu_action(title_bar::MenuAction::CloseTab, window, cx);
        }))
    })
    .when(caps.copy_last_output, |root| {
        root.on_action(
            cx.listener(|view, _: &macos::CopyLastCommandOutput, window, cx| {
                view.run_command(
                    navigation::Command::CopyLastOutput,
                    navigation::CommandSource::Direct,
                    window,
                    cx,
                );
            }),
        )
    })
    .when(caps.search_history, |root| {
        root.on_action(
            cx.listener(|view, _: &macos::SearchTerminalHistory, window, cx| {
                view.run_command(
                    navigation::Command::History(true),
                    navigation::CommandSource::Direct,
                    window,
                    cx,
                );
            }),
        )
    })
    .when(caps.browse_history, |root| {
        root.on_action(
            cx.listener(|view, _: &macos::BrowseTerminalHistory, window, cx| {
                view.run_command(
                    navigation::Command::History(false),
                    navigation::CommandSource::Direct,
                    window,
                    cx,
                );
            }),
        )
    })
    .when(caps.command_palette, |root| {
        root.on_action(cx.listener(|view, _: &macos::CommandPalette, window, cx| {
            view.toggle_command_palette(window, cx);
        }))
    })
    .when(caps.switch_tab, |root| {
        root.on_action(cx.listener(|view, _: &macos::PreviousTab, window, cx| {
            view.run_command(
                navigation::Command::PreviousTab,
                navigation::CommandSource::Direct,
                window,
                cx,
            );
        }))
        .on_action(cx.listener(|view, _: &macos::NextTab, window, cx| {
            view.run_command(
                navigation::Command::NextTab,
                navigation::CommandSource::Direct,
                window,
                cx,
            );
        }))
    })
    .when(caps.rename_tab, |root| {
        root.on_action(cx.listener(|view, _: &macos::RenameTab, window, cx| {
            view.run_command(
                navigation::Command::RenameTab,
                navigation::CommandSource::Direct,
                window,
                cx,
            );
        }))
    })
    .when(caps.toggle_zoom, |root| {
        root.on_action(cx.listener(|view, _: &macos::ToggleZoomPane, window, cx| {
            view.run_menu_action(title_bar::MenuAction::Zoom, window, cx);
        }))
    })
    .when(caps.new_workspace, |root| {
        root.on_action(cx.listener(|view, _: &macos::NewWorkspace, window, cx| {
            view.run_command(
                navigation::Command::NewWorkspace,
                navigation::CommandSource::Direct,
                window,
                cx,
            );
        }))
    })
    .when(caps.restore_sessions, |root| {
        root.on_action(
            cx.listener(|view, _: &macos::RestoreWorkspaceSessions, window, cx| {
                view.run_menu_action(title_bar::MenuAction::RestoreSessions, window, cx);
            }),
        )
    })
    .when(caps.reconnect, |root| {
        root.on_action(
            cx.listener(|view, _: &macos::ReconnectWorkspace, window, cx| {
                view.run_command(
                    navigation::Command::Reconnect,
                    navigation::CommandSource::Direct,
                    window,
                    cx,
                );
            }),
        )
    })
    .when(caps.detach, |root| {
        root.on_action(cx.listener(|view, _: &macos::DetachWorkspace, window, cx| {
            view.run_menu_action(title_bar::MenuAction::Detach, window, cx);
        }))
    })
    .when(caps.disconnect_others, |root| {
        root.on_action(
            cx.listener(|view, _: &macos::DisconnectOtherClients, window, cx| {
                view.run_menu_action(title_bar::MenuAction::DisconnectOthers, window, cx);
            }),
        )
    })
    .when(caps.close_workspace, |root| {
        root.on_action(cx.listener(|view, _: &macos::CloseWorkspace, window, cx| {
            view.run_menu_action(title_bar::MenuAction::CloseWorkspace, window, cx);
        }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_selection() -> ViewSelection {
        ViewSelection {
            workspace_id: "ws-1".into(),
            tab_id: "tab-1".into(),
            pane_id: "pane-1".into(),
        }
    }

    #[test]
    fn workspace_menu_capabilities_cover_disconnected_direct_connected_and_modal_states() {
        let sel = sample_selection();

        // Disconnected with no session/terminal.
        let disconnected =
            WorkspaceMenuCapabilities::compute(None, None, false, false, false, false, false, 0, 0);
        assert!(!disconnected.new_tab);
        assert!(!disconnected.split);
        assert!(!disconnected.close_pane);
        assert!(!disconnected.close_tab);
        assert!(!disconnected.close_workspace);
        assert!(!disconnected.copy_last_output);
        assert!(!disconnected.search_history);
        assert!(!disconnected.browse_history);
        assert!(disconnected.command_palette);
        assert!(!disconnected.switch_tab);
        assert!(!disconnected.rename_tab);
        assert!(!disconnected.toggle_zoom);
        assert!(disconnected.new_workspace);
        assert!(!disconnected.restore_sessions);
        assert!(!disconnected.reconnect);
        assert!(!disconnected.detach);
        assert!(!disconnected.disconnect_others);

        // Connected daemon workspace with single tab/pane, restore and multi-client supported.
        let mut daemon_ui = test_ui(true, false, "Attached");
        daemon_ui.selected = Some(sel.clone());
        daemon_ui.inventory = Some(Arc::new(Inventory::default()));
        daemon_ui.restore_supported = true;
        daemon_ui.session_clients_supported = true;
        let single = WorkspaceMenuCapabilities::compute(
            Some(&daemon_ui),
            Some(&sel),
            true,
            false,
            false,
            false,
            false,
            1,
            1,
        );
        assert!(single.new_tab);
        assert!(single.split);
        assert!(single.close_pane);
        assert!(single.close_tab);
        assert!(single.close_workspace);
        assert!(single.copy_last_output);
        assert!(single.search_history);
        assert!(single.browse_history);
        assert!(!single.switch_tab);
        assert!(single.rename_tab);
        assert!(!single.toggle_zoom);
        assert!(single.restore_sessions);
        assert!(!single.reconnect);
        assert!(single.detach);
        assert!(single.disconnect_others);

        // Multi-tab / multi-pane enables tab switching and zoom.
        let multi = WorkspaceMenuCapabilities::compute(
            Some(&daemon_ui),
            Some(&sel),
            true,
            false,
            false,
            false,
            false,
            3,
            2,
        );
        assert!(multi.switch_tab);
        assert!(multi.toggle_zoom);

        // Zoomed single-pane still allows restoring zoom.
        let zoomed = WorkspaceMenuCapabilities::compute(
            Some(&daemon_ui),
            Some(&sel),
            true,
            false,
            true,
            false,
            false,
            1,
            1,
        );
        assert!(zoomed.toggle_zoom);

        // Changing view disables mutating workspace/tab/pane actions.
        daemon_ui.changing = true;
        let changing = WorkspaceMenuCapabilities::compute(
            Some(&daemon_ui),
            Some(&sel),
            true,
            false,
            false,
            false,
            false,
            2,
            2,
        );
        assert!(!changing.new_tab);
        assert!(!changing.split);
        assert!(!changing.close_pane);
        assert!(!changing.rename_tab);
        assert!(!changing.restore_sessions);
        assert!(!changing.disconnect_others);

        // Direct mode disables daemon-only lifecycle actions.
        let mut direct_ui = test_ui(true, true, "Direct mode");
        direct_ui.selected = Some(sel.clone());
        direct_ui.inventory = Some(Arc::new(Inventory::default()));
        direct_ui.restore_supported = true;
        direct_ui.session_clients_supported = true;
        let direct = WorkspaceMenuCapabilities::compute(
            Some(&direct_ui),
            Some(&sel),
            true,
            true,
            false,
            false,
            false,
            2,
            2,
        );
        assert!(!direct.restore_sessions);
        assert!(!direct.detach);
        assert!(!direct.disconnect_others);

        // SSH offline enables Reconnect.
        let mut offline_ui = test_ui(false, false, "Offline");
        offline_ui.ssh_offline = true;
        let offline = WorkspaceMenuCapabilities::compute(
            Some(&offline_ui),
            None,
            false,
            false,
            false,
            false,
            false,
            0,
            0,
        );
        assert!(offline.reconnect);

        // Creation / naming modals disable Command Palette (and creation disables New Workspace).
        let creation_modal = WorkspaceMenuCapabilities::compute(
            Some(&daemon_ui),
            Some(&sel),
            true,
            false,
            false,
            true,
            false,
            2,
            2,
        );
        assert!(!creation_modal.command_palette);
        assert!(!creation_modal.new_workspace);

        let naming_modal = WorkspaceMenuCapabilities::compute(
            Some(&daemon_ui),
            Some(&sel),
            true,
            false,
            false,
            false,
            true,
            2,
            2,
        );
        assert!(!naming_modal.command_palette);
        assert!(naming_modal.new_workspace);
    }

    #[test]
    fn macos_window_title_formats_destination_and_workspace() {
        assert_eq!(
            macos_window_title(Some(&Destination::Local), Some("API")),
            "Corvid — Local / API"
        );
        assert_eq!(
            macos_window_title(Some(&Destination::DirectLocal), None),
            "Corvid — Local · Direct"
        );
        assert_eq!(macos_window_title(None, None), "Corvid — Local");
    }
}
