use super::super::*;
use super::banners::{active_outdated_terminal, outdated_locations_in_workspace};
use gpui::{Anchor, MouseButton, anchored, deferred, px};

#[cfg(windows)]
use super::window_controls::{self, window_drag_region};
#[cfg(target_os = "macos")]
use crate::platform::macos::window_drag_region;

#[derive(Clone)]
pub(in crate::workspace) enum MenuAction {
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
    pub(in crate::workspace) fn toggle_menu(
        &mut self,
        create: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.menu_open && self.menu_create == create {
            self.dismiss_overlay(window, cx);
            return;
        }
        self.clear_overlays(cx);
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
                    .is_some_and(|ui| !ui.direct_mode && ui.create_view_launch_supported)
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
                "Restore workspace sessions".into(),
                "".into(),
            ));
        }
        if let Some(ui) = ui.filter(|ui| ui.connected && !ui.changing) {
            if ui.can_write() && ui.inventory_ready {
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

    pub(in crate::workspace) fn menu_key(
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
            MenuAction::Settings => self.open_settings(
                crate::windows::settings::SettingsPage::Connections,
                window,
                cx,
            ),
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

    pub(super) fn toolbar(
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
                    super::title::button(
                        button_frame(
                            "workspaces",
                            self.switcher_open,
                            cx.global::<crate::config::appearance::Appearance>()
                                .palette(),
                        )
                        .max_w(ui_px(250.)),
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

        let theme = cx.global::<Appearance>().palette();
        let bar = div()
            .flex()
            .flex_none()
            .items_center()
            .h(ui_px(40.))
            .gap(ui_px(5.))
            .px(ui_px(8.))
            .bg(rgb(theme.panel))
            .border_b_1()
            .border_color(rgb(theme.border))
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
                    button(
                        "create-menu",
                        "+",
                        self.menu_open && self.menu_create,
                        theme,
                    )
                    .on_click(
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
                            theme,
                        )
                        .when(highlighted, |btn| {
                            btn.text_color(rgb(theme.navigation_highlight))
                        })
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
                            theme,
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
                button(
                    "workspace-menu",
                    "⋯",
                    self.menu_open && !self.menu_create,
                    theme,
                )
                .on_click(cx.listener(|view, _, window, cx| view.toggle_menu(false, window, cx))),
            );
        #[cfg(windows)]
        let bar = bar.when(!window.is_fullscreen(), |bar| {
            bar.pr_0()
                // Leave GPUI's top-edge resize hit test clear in restored windows.
                .when(!window.is_maximized(), |bar| bar.pt(px(5.)))
                .child(window_controls::render(window, theme))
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
        let theme = cx.global::<Appearance>().palette();
        self.tab_bar.render(
            workspace.tabs.iter().filter_map(|tab| {
                let (target, open) = self.choose(workspace, tab, inventory?)?;
                let active = selected == Some(tab.tab_id.as_str());
                let previewed = highlighted == Some(tab.tab_id.as_str());
                let fill = if previewed {
                    theme.border
                } else if active {
                    theme.active_surface
                } else {
                    theme.panel
                };
                let attention = ui.connected
                    && ui.inventory_ready
                    && inventory?.terminals.iter().any(|terminal| {
                        terminal.program_status.as_ref().is_some_and(|status| {
                            status.phase == corvid_protocol::wire::ProgramPhase::Blocked as i32
                        }) && terminal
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
                let button = super::title::button(
                    button_frame("select-tab", active, theme)
                        .bg(rgb(fill))
                        .when(previewed && !active, |button| {
                            button.text_color(rgb(theme.text))
                        })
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
                            tab.border_1().border_color(rgb(theme.active_border))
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
            }),
            theme,
        )
    }

    pub(super) fn action_menu(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.global::<Appearance>().palette();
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
            .bg(rgb(theme.panel))
            .border_1()
            .border_color(rgb(theme.border))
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
                            theme.active_surface
                        } else {
                            theme.panel
                        }))
                        .text_size(ui_px(13.))
                        .text_color(rgb(theme.text))
                        .cursor_pointer()
                        .hover(move |style| style.bg(rgb(theme.active_surface)))
                        .child(label)
                        .child(
                            div()
                                .text_size(ui_px(11.))
                                .text_color(rgb(theme.muted))
                                .child(shortcut),
                        )
                        .on_click(cx.listener(move |view, _, window, cx| {
                            view.run_menu_action(action.clone(), window, cx)
                        }))
                },
            ));
        self.overlay(panel, true, cx)
    }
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

fn tab_display_title(tab_label: &str, program_summary: Option<&str>) -> String {
    let label = corvid_core::layout::clean_title(tab_label);
    program_summary.map_or(label.clone(), |summary| format!("{label} · {summary}"))
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
