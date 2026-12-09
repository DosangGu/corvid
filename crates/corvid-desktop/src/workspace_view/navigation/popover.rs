use super::super::*;
use super::{Command, LeaderEntry, Overlay, collect_panes};
use corvid_core::navigation::{KeyHint, agent_launcher_hints, pane_mode_hints, tab_mode_hints};
use corvid_extension_host::PluginLauncherItemState;
use corvid_protocol::wire::TabStep;
use gpui::{AnyElement, ElementId, MouseButton};

const LEADER_FOOTER_HINTS: &[KeyHint] = &[
    KeyHint::new("←↓↑→", "Focus pane"),
    KeyHint::new("Ctrl+]", "Send literal"),
    KeyHint::new("Esc", "Cancel"),
];

const COMMANDS_FOOTER_HINTS: &[KeyHint] = &[
    KeyHint::new("↑/↓", "Choose"),
    KeyHint::new("Enter", "Run"),
    KeyHint::new("Esc", "Cancel"),
];

impl WorkspaceView {
    pub(crate) fn navigation_panel(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        if self.leader {
            return Some(self.leader_popover(window, cx));
        }
        match &self.navigation {
            Some(Overlay::Tabs {
                workspace_id,
                tab_id,
            }) => self.tabs_popover(workspace_id, tab_id, window, cx),
            Some(Overlay::Panes(target)) => self.panes_popover(target, window, cx),
            Some(Overlay::PluginLauncher {
                plugin_id,
                title,
                subtitle,
                leader_key,
                items,
                index,
            }) => Some(self.plugin_launcher_popover(
                plugin_id,
                title,
                subtitle.as_deref(),
                leader_key.as_deref(),
                items,
                *index,
                window,
                cx,
            )),
            Some(Overlay::Commands { query, index }) => {
                Some(self.commands_popover(query, *index, window, cx))
            }
            None => None,
        }
    }

    fn leader_popover(&self, window: &Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let rows = self
            .leader_entries()
            .into_iter()
            .enumerate()
            .map(|(row, entry)| match entry {
                LeaderEntry::Core(command) => {
                    let mut key_buf = [0u8; 4];
                    let key = command.key().encode_utf8(&mut key_buf).to_owned();
                    popover_row(("leader-command-row", row), false)
                        .child(div().flex_1().min_w_0().truncate().child(command.label()))
                        .child(key_badge(key))
                        .on_click(cx.listener(move |view, _, window, cx| {
                            view.run_command(Command::Workspace(command), window, cx);
                        }))
                        .into_any_element()
                }
                LeaderEntry::Plugin {
                    plugin_id,
                    action_id,
                    title,
                    key,
                } => popover_row(("leader-command-row", row), false)
                    .child(div().flex_1().min_w_0().truncate().child(title))
                    .child(key_badge(key))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.invoke_plugin_action(
                            &plugin_id,
                            &action_id,
                            corvid_extension_host::ActionOrigin::Command,
                            window,
                            cx,
                        );
                    }))
                    .into_any_element(),
            })
            .collect();
        popover_shell(
            "command-popover-leader",
            window,
            "Commands",
            "Ctrl+]",
            None,
            None,
            rows,
            LEADER_FOOTER_HINTS,
        )
    }

    fn tabs_popover(
        &self,
        workspace_id: &str,
        tab_id: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let (selected, inventory) = self.navigation_target()?;
        let workspace = inventory.workspaces.iter().find(|workspace| {
            workspace.workspace_id == workspace_id && workspace_id == selected.workspace_id
        })?;
        let ui = self.session.as_ref().map(Session::ui);
        let can_close = ui.as_ref().is_some_and(Ui::can_close);
        let can_reorder = ui.as_ref().is_some_and(Ui::can_reorder_tabs);
        let tab_count = workspace.tabs.len();

        let new_button = action_chip("tabs-new", "+ New (n)", true)
            .on_click(cx.listener(|view, _, window, cx| view.new_tab_from_overlay(window, cx)));

        let rows = workspace
            .tabs
            .iter()
            .enumerate()
            .map(|(row, tab)| {
                let previewed = tab.tab_id == tab_id;
                let active = tab.tab_id == selected.tab_id;
                let ws_focus = workspace_id.to_owned();
                let tab_focus = tab.tab_id.clone();

                let mut left = div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap(ui_px(6.))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .child(corvid_core::layout::clean_title(&tab.label)),
                    );
                if active {
                    left = left.child(muted_tag("Current"));
                }

                let mut actions = div().flex().flex_none().items_center().gap(ui_px(4.));
                if can_reorder && tab_count > 1 {
                    let can_left = row > 0;
                    let can_right = row + 1 < tab_count;
                    let ws_left = workspace_id.to_owned();
                    let tab_left = tab.tab_id.clone();
                    let left_chip =
                        action_chip(("tab-move-left", row), "←", can_left).when(can_left, |chip| {
                            chip.on_click(cx.listener(move |view, _, _, cx| {
                                cx.stop_propagation();
                                view.reorder_tab_step(
                                    ws_left.clone(),
                                    tab_left.clone(),
                                    TabStep::Left,
                                    cx,
                                );
                            }))
                        });
                    let ws_right = workspace_id.to_owned();
                    let tab_right = tab.tab_id.clone();
                    let right_chip = action_chip(("tab-move-right", row), "→", can_right).when(
                        can_right,
                        |chip| {
                            chip.on_click(cx.listener(move |view, _, _, cx| {
                                cx.stop_propagation();
                                view.reorder_tab_step(
                                    ws_right.clone(),
                                    tab_right.clone(),
                                    TabStep::Right,
                                    cx,
                                );
                            }))
                        },
                    );
                    actions = actions.child(left_chip).child(right_chip);
                }
                if can_close {
                    let ws_close = workspace_id.to_owned();
                    let tab_close = tab.tab_id.clone();
                    actions = actions.child(action_chip(("tab-close", row), "×", true).on_click(
                        cx.listener(move |view, _, window, cx| {
                            cx.stop_propagation();
                            view.close_highlighted(
                                CloseView {
                                    workspace_id: ws_close.clone(),
                                    tab_id: Some(tab_close.clone()),
                                    ..Default::default()
                                },
                                window,
                                cx,
                            );
                        }),
                    ));
                }

                popover_row(("tab-row", row), previewed)
                    .child(left)
                    .child(actions)
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.focus_tab(&ws_focus, &tab_focus, window, cx);
                    }))
                    .into_any_element()
            })
            .collect();

        Some(popover_shell(
            "command-popover-tabs",
            window,
            "Tabs",
            "Ctrl+] t",
            Some(new_button.into_any_element()),
            None,
            rows,
            tab_mode_hints(can_close, can_reorder),
        ))
    }

    fn panes_popover(
        &self,
        target: &ViewSelection,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let (selected, inventory) = self.navigation_target()?;
        let tab = inventory
            .workspaces
            .iter()
            .find(|workspace| workspace.workspace_id == target.workspace_id)?
            .tabs
            .iter()
            .find(|tab| tab.tab_id == target.tab_id)?;
        let can_close = self
            .session
            .as_ref()
            .map(Session::ui)
            .is_some_and(|ui| ui.can_close());
        let panes = collect_panes(tab);

        let rows = panes
            .into_iter()
            .enumerate()
            .map(|(row, entry)| {
                let highlighted = entry.pane_id == target.pane_id;
                let active = entry.pane_id == selected.pane_id;
                let row_target = ViewSelection {
                    pane_id: entry.pane_id.clone(),
                    ..target.clone()
                };
                let label = if entry.title.is_empty() {
                    format!("Pane {}", entry.ordinal)
                } else {
                    format!(
                        "Pane {} · {}",
                        entry.ordinal,
                        corvid_core::layout::clean_title(&entry.title)
                    )
                };

                let mut left = div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap(ui_px(6.))
                    .child(div().min_w_0().truncate().child(label));
                if active {
                    left = left.child(muted_tag("Current"));
                }

                let split_r_target = row_target.clone();
                let split_d_target = row_target.clone();
                let mut actions = div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(ui_px(4.))
                    .child(
                        action_chip(("pane-split-r", row), "Split →", true).on_click(cx.listener(
                            move |view, _, window, cx| {
                                cx.stop_propagation();
                                view.split_pane_target(
                                    split_r_target.clone(),
                                    SplitAxis::Horizontal,
                                    window,
                                    cx,
                                );
                            },
                        )),
                    )
                    .child(
                        action_chip(("pane-split-d", row), "Split ↓", true).on_click(cx.listener(
                            move |view, _, window, cx| {
                                cx.stop_propagation();
                                view.split_pane_target(
                                    split_d_target.clone(),
                                    SplitAxis::Vertical,
                                    window,
                                    cx,
                                );
                            },
                        )),
                    );
                if can_close {
                    let close_target = row_target.clone();
                    actions = actions.child(action_chip(("pane-close", row), "×", true).on_click(
                        cx.listener(move |view, _, window, cx| {
                            cx.stop_propagation();
                            view.close_highlighted(
                                CloseView {
                                    workspace_id: close_target.workspace_id.clone(),
                                    tab_id: Some(close_target.tab_id.clone()),
                                    pane_id: Some(close_target.pane_id.clone()),
                                    ..Default::default()
                                },
                                window,
                                cx,
                            );
                        }),
                    ));
                }

                popover_row(("pane-row", row), highlighted)
                    .child(left)
                    .child(actions)
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.focus_pane_target(row_target.clone(), window, cx);
                    }))
                    .into_any_element()
            })
            .collect();

        Some(popover_shell(
            "command-popover-panes",
            window,
            "Panes",
            "Ctrl+] p",
            None,
            None,
            rows,
            pane_mode_hints(can_close),
        ))
    }

    #[expect(clippy::too_many_arguments)]
    fn plugin_launcher_popover(
        &self,
        plugin_id: &str,
        title: &str,
        subtitle: Option<&str>,
        leader_key: Option<&str>,
        items: &[PluginLauncherItemState],
        index: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let rows = items
            .iter()
            .enumerate()
            .map(|(row, item)| {
                let plugin_id_tab = plugin_id.to_owned();
                let plugin_id_r = plugin_id.to_owned();
                let plugin_id_d = plugin_id.to_owned();
                let provider_tab = item.provider_id.clone();
                let provider_r = item.provider_id.clone();
                let provider_d = item.provider_id.clone();
                let mut left = div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap(ui_px(6.))
                    .child(div().min_w_0().truncate().child(item.label.clone()));
                if let Some(detail) = &item.detail {
                    left = left.child(muted_tag(detail.clone()));
                }
                popover_row(("launch-agent-row", row), row == index)
                    .child(left)
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(ui_px(4.))
                            .child(
                                action_chip(("launch-agent-split-r", row), "Split →", true)
                                    .on_click(cx.listener(move |view, _, window, cx| {
                                        cx.stop_propagation();
                                        view.launch_agent_by_id(
                                            &plugin_id_r,
                                            &provider_r,
                                            Target::SplitAxis(SplitAxis::Horizontal as i32),
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                action_chip(("launch-agent-split-d", row), "Split ↓", true)
                                    .on_click(cx.listener(move |view, _, window, cx| {
                                        cx.stop_propagation();
                                        view.launch_agent_by_id(
                                            &plugin_id_d,
                                            &provider_d,
                                            Target::SplitAxis(SplitAxis::Vertical as i32),
                                            window,
                                            cx,
                                        );
                                    })),
                            ),
                    )
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.launch_agent_by_id(
                            &plugin_id_tab,
                            &provider_tab,
                            Target::TabLabel(String::new()),
                            window,
                            cx,
                        );
                    }))
                    .into_any_element()
            })
            .collect();

        let shortcut = leader_key
            .map(|k| format!("Ctrl+] {k}"))
            .unwrap_or_default();
        popover_shell(
            "command-popover-agents",
            window,
            title.to_owned(),
            shortcut,
            None,
            subtitle.map(|s| {
                div()
                    .text_size(ui_px(11.))
                    .text_color(rgb(MUTED))
                    .child(s.to_owned())
                    .into_any_element()
            }),
            rows,
            agent_launcher_hints(true),
        )
    }

    fn commands_popover(
        &self,
        query: &str,
        index: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let items = self.commands(query);
        let start = index.saturating_sub(5).min(items.len().saturating_sub(10));
        let mut rows: Vec<AnyElement> = items
            .into_iter()
            .enumerate()
            .skip(start)
            .take(10)
            .map(|(row, command)| {
                let shortcut = command.shortcut();
                let label = command.label().to_owned();
                popover_row(("command-row", row), row == index)
                    .child(div().flex_1().min_w_0().truncate().child(label))
                    .when_some(shortcut, |row, shortcut| row.child(key_badge(shortcut)))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.run_command(command.clone(), window, cx);
                    }))
                    .into_any_element()
            })
            .collect();
        if rows.is_empty() {
            rows.push(
                div()
                    .px(ui_px(8.))
                    .py(ui_px(6.))
                    .text_size(ui_px(12.))
                    .text_color(rgb(MUTED))
                    .child("No matching commands")
                    .into_any_element(),
            );
        }

        let search_box = div()
            .flex_none()
            .px(ui_px(10.))
            .py(ui_px(7.))
            .bg(rgb(BACKGROUND))
            .rounded_md()
            .text_size(ui_px(13.))
            .text_color(rgb(if query.is_empty() { MUTED } else { TEXT }))
            .child(if query.is_empty() {
                "Search commands…".to_owned()
            } else {
                format!("{query}▏")
            });

        popover_shell(
            "command-popover-commands",
            window,
            "Commands",
            "Ctrl+] ?",
            None,
            Some(search_box.into_any_element()),
            rows,
            COMMANDS_FOOTER_HINTS,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn popover_shell(
    id: impl Into<SharedString>,
    window: &Window,
    title: impl Into<SharedString>,
    badge: impl Into<SharedString>,
    header_action: Option<AnyElement>,
    top_accessory: Option<AnyElement>,
    rows: Vec<AnyElement>,
    footer_hints: &[KeyHint],
) -> Stateful<Div> {
    let id = id.into();
    let body_id = SharedString::from(format!("{id}-rows"));
    div()
        .id(id)
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .flex()
        .flex_col()
        .w(ui_px(360.))
        .max_w(window.viewport_size().width - ui_px(16.).to_pixels(window.rem_size()))
        .max_h(window.viewport_size().height - ui_px(54.).to_pixels(window.rem_size()))
        .p(ui_px(8.))
        .gap(ui_px(6.))
        .rounded_md()
        .bg(rgb(PANEL))
        .border_1()
        .border_color(rgb(BORDER))
        .text_color(rgb(TEXT))
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .justify_between()
                .gap(ui_px(8.))
                .px(ui_px(4.))
                .child(
                    div()
                        .text_size(ui_px(13.))
                        .text_color(rgb(TEXT))
                        .child(title.into()),
                )
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(ui_px(6.))
                        .children(header_action)
                        .child(key_badge(badge.into())),
                ),
        )
        .children(top_accessory)
        .child(
            div()
                .id(body_id)
                .flex()
                .flex_col()
                .flex_shrink(1.)
                .min_h_0()
                .max_h(ui_px(300.))
                .gap(ui_px(2.))
                .overflow_y_scroll()
                .children(rows),
        )
        .child(popover_footer(footer_hints))
}

fn popover_row(id: impl Into<ElementId>, selected: bool) -> Stateful<Div> {
    div()
        .id(id.into())
        .flex()
        .flex_none()
        .items_center()
        .justify_between()
        .gap(ui_px(8.))
        .px(ui_px(8.))
        .py(ui_px(5.))
        .rounded_md()
        .text_size(ui_px(13.))
        .text_color(rgb(TEXT))
        .when(selected, |row| row.bg(rgb(ACTIVE_FILL)))
        .hover(|style| style.bg(rgb(ACTIVE_FILL)))
        .cursor_pointer()
}

fn key_badge(keys: impl Into<SharedString>) -> Div {
    div()
        .flex_none()
        .px(ui_px(5.))
        .py(ui_px(1.))
        .rounded_sm()
        .bg(rgb(BACKGROUND))
        .border_1()
        .border_color(rgb(BORDER))
        .text_size(ui_px(11.))
        .text_color(rgb(MUTED))
        .child(keys.into())
}

fn muted_tag(label: impl Into<SharedString>) -> Div {
    div()
        .flex_none()
        .text_size(ui_px(11.))
        .text_color(rgb(MUTED))
        .child(label.into())
}

fn action_chip(id: impl Into<ElementId>, label: &'static str, enabled: bool) -> Stateful<Div> {
    div()
        .id(id.into())
        .flex_none()
        .px(ui_px(5.))
        .py(ui_px(1.))
        .rounded_sm()
        .text_size(ui_px(11.))
        .text_color(rgb(MUTED))
        .when(enabled, |chip| {
            chip.cursor_pointer()
                .hover(|style| style.bg(rgb(HOVER_FILL)).text_color(rgb(TEXT)))
        })
        .when(!enabled, |chip| chip.opacity(0.35))
        .child(label)
}

fn popover_footer(hints: &[KeyHint]) -> Div {
    div()
        .flex()
        .flex_none()
        .flex_wrap()
        .items_center()
        .gap_x(ui_px(10.))
        .gap_y(ui_px(4.))
        .pt(ui_px(6.))
        .px(ui_px(4.))
        .border_t_1()
        .border_color(rgb(BORDER))
        .children(hints.iter().map(|hint| {
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(ui_px(4.))
                .child(key_badge(hint.keys))
                .child(
                    div()
                        .text_size(ui_px(11.))
                        .text_color(rgb(MUTED))
                        .child(hint.label),
                )
        }))
}
