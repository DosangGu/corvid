use std::cell::Cell;

use super::{Command, CommandSource, Overlay, collect_panes};
use crate::workspace::*;
use corvid_core::navigation::{KeyHint, pane_mode_hints, tab_mode_hints};
use corvid_protocol::wire::TabStep;
use gpui::{
    AnyElement, Bounds, ElementId, FontWeight, HighlightStyle, MouseButton, ScrollHandle,
    StyledText, canvas, fill, point, px, size,
};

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
                scroll,
                revealed_index,
            }) => self.tabs_popover(workspace_id, tab_id, scroll, revealed_index, window, cx),
            Some(Overlay::Panes {
                target,
                scroll,
                revealed_index,
            }) => self.panes_popover(target, scroll, revealed_index, window, cx),
            Some(Overlay::Commands { .. }) | None => None,
        }
    }

    pub(in crate::workspace) fn command_palette_panel(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let Some(Overlay::Commands {
            input,
            query,
            index,
            scroll,
            ..
        }) = &self.navigation
        else {
            return None;
        };
        if self.leader {
            return None;
        }
        let panel = self.command_palette_modal(input, query, *index, scroll, window, cx);
        Some(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_start()
                .justify_center()
                .pt(ui_px(48.))
                .px(ui_px(12.))
                .child(self.overlay_backdrop(cx))
                .child(panel),
        )
    }

    fn leader_popover(&self, window: &Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = cx.global::<Appearance>().palette();
        let rows = self
            .leader_entries()
            .into_iter()
            .enumerate()
            .map(|(row, command)| {
                let mut key_buf = [0u8; 4];
                let key = command.key().encode_utf8(&mut key_buf).to_owned();
                popover_row(("leader-command-row", row), false, theme)
                    .child(div().flex_1().min_w_0().truncate().child(command.label()))
                    .child(key_badge(key, theme))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.run_command(
                            Command::Workspace(command),
                            CommandSource::Direct,
                            window,
                            cx,
                        );
                    }))
                    .into_any_element()
            })
            .collect();
        popover_shell(
            "command-popover-leader",
            window,
            "Commands",
            None,
            "Ctrl+]",
            None,
            None,
            None,
            rows,
            LEADER_FOOTER_HINTS,
            theme,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn tabs_popover(
        &self,
        workspace_id: &str,
        tab_id: &str,
        scroll: &ScrollHandle,
        revealed_index: &Cell<Option<usize>>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let theme = cx.global::<Appearance>().palette();
        let (selected, inventory) = self.navigation_target()?;
        let workspace = inventory.workspaces.iter().find(|workspace| {
            workspace.workspace_id == workspace_id && workspace_id == selected.workspace_id
        })?;
        let ui = self.session.as_ref().map(Session::ui);
        let can_close = ui.as_ref().is_some_and(Ui::can_close);
        let can_reorder = ui.as_ref().is_some_and(Ui::can_reorder_tabs);
        let can_rename = ui.as_ref().is_some_and(|ui| ui.inventory_ready);
        let tab_count = workspace.tabs.len();
        let highlighted_index = workspace
            .tabs
            .iter()
            .position(|tab| tab.tab_id == tab_id)
            .or_else(|| {
                workspace
                    .tabs
                    .iter()
                    .position(|tab| tab.tab_id == selected.tab_id)
            });
        if let Some(index) = should_reveal_index(revealed_index, highlighted_index) {
            scroll.scroll_to_item(index);
        }

        let new_button = action_chip("tabs-new", "+ New (n)", true, theme)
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
                    left = left.child(muted_tag("Current", theme));
                }

                let mut actions = div().flex().flex_none().items_center().gap(ui_px(4.));
                if can_reorder && tab_count > 1 {
                    let can_left = row > 0;
                    let can_right = row + 1 < tab_count;
                    let ws_left = workspace_id.to_owned();
                    let tab_left = tab.tab_id.clone();
                    let left_chip = action_chip(("tab-move-left", row), "←", can_left, theme).when(
                        can_left,
                        |chip| {
                            chip.on_click(cx.listener(move |view, _, _, cx| {
                                cx.stop_propagation();
                                view.reorder_tab_step(
                                    ws_left.clone(),
                                    tab_left.clone(),
                                    TabStep::Left,
                                    cx,
                                );
                            }))
                        },
                    );
                    let ws_right = workspace_id.to_owned();
                    let tab_right = tab.tab_id.clone();
                    let right_chip = action_chip(("tab-move-right", row), "→", can_right, theme)
                        .when(can_right, |chip| {
                            chip.on_click(cx.listener(move |view, _, _, cx| {
                                cx.stop_propagation();
                                view.reorder_tab_step(
                                    ws_right.clone(),
                                    tab_right.clone(),
                                    TabStep::Right,
                                    cx,
                                );
                            }))
                        });
                    actions = actions.child(left_chip).child(right_chip);
                }
                if can_rename {
                    let ws_rename = workspace_id.to_owned();
                    let tab_rename = tab.tab_id.clone();
                    actions = actions.child(
                        action_chip(("tab-rename", row), "Rename", true, theme).on_click(
                            cx.listener(move |view, _, window, cx| {
                                cx.stop_propagation();
                                view.rename_tab_from_overlay(&ws_rename, &tab_rename, window, cx);
                            }),
                        ),
                    );
                }
                if can_close {
                    let ws_close = workspace_id.to_owned();
                    let tab_close = tab.tab_id.clone();
                    actions =
                        actions.child(action_chip(("tab-close", row), "×", true, theme).on_click(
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

                popover_row(("tab-row", row), previewed, theme)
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
            popover_counter_label(highlighted_index, tab_count),
            "Ctrl+] t",
            Some(new_button.into_any_element()),
            None,
            Some(scroll),
            rows,
            tab_mode_hints(can_close, can_reorder, can_rename),
            theme,
        ))
    }

    fn panes_popover(
        &self,
        target: &ViewSelection,
        scroll: &ScrollHandle,
        revealed_index: &Cell<Option<usize>>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let theme = cx.global::<Appearance>().palette();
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
        let pane_count = panes.len();
        let highlighted_index = panes
            .iter()
            .position(|entry| entry.pane_id == target.pane_id);
        if let Some(index) = should_reveal_index(revealed_index, highlighted_index) {
            scroll.scroll_to_item(index);
        }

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
                    left = left.child(muted_tag("Current", theme));
                }

                let split_r_target = row_target.clone();
                let split_d_target = row_target.clone();
                let mut actions = div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(ui_px(4.))
                    .child(
                        action_chip(("pane-split-r", row), "Split →", true, theme).on_click(
                            cx.listener(move |view, _, window, cx| {
                                cx.stop_propagation();
                                view.split_pane_target(
                                    split_r_target.clone(),
                                    SplitAxis::Horizontal,
                                    window,
                                    cx,
                                );
                            }),
                        ),
                    )
                    .child(
                        action_chip(("pane-split-d", row), "Split ↓", true, theme).on_click(
                            cx.listener(move |view, _, window, cx| {
                                cx.stop_propagation();
                                view.split_pane_target(
                                    split_d_target.clone(),
                                    SplitAxis::Vertical,
                                    window,
                                    cx,
                                );
                            }),
                        ),
                    );
                if can_close {
                    let close_target = row_target.clone();
                    actions =
                        actions.child(action_chip(("pane-close", row), "×", true, theme).on_click(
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

                popover_row(("pane-row", row), highlighted, theme)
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
            popover_counter_label(highlighted_index, pane_count),
            "Ctrl+] p",
            None,
            None,
            Some(scroll),
            rows,
            pane_mode_hints(can_close),
            theme,
        ))
    }

    fn command_palette_modal(
        &self,
        input: &Entity<crate::ui::text_input::TextInput>,
        query: &str,
        index: usize,
        scroll: &ScrollHandle,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let theme = cx.global::<Appearance>().palette();
        let items = self.commands(query, cx);
        let recent_count = items
            .iter()
            .take_while(|entry| entry.matched.recent)
            .count();
        let show_sections = query.trim().is_empty() && recent_count > 0;
        let selected = index.min(items.len().saturating_sub(1));
        let match_highlight = HighlightStyle {
            color: Some(rgb(theme.accent).into()),
            font_weight: Some(FontWeight::SEMIBOLD),
            ..Default::default()
        };
        let mut rows = Vec::with_capacity(items.len() + if show_sections { 2 } else { 0 });
        if show_sections {
            rows.push(command_section_header("Recently used", false, theme));
        }
        for (row, entry) in items.into_iter().enumerate() {
            if show_sections && row == recent_count {
                rows.push(command_section_header("Other commands", true, theme));
            }
            let command = entry.item;
            let shortcut = command.shortcut();
            let category = format!("{}:", command.category());
            let label = command.label().to_owned();
            rows.push(
                popover_row(("command-row", row), row == selected, theme)
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap(ui_px(6.))
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(ui_px(12.))
                                    .text_color(rgb(theme.muted))
                                    .child(highlighted_text(
                                        category,
                                        &entry.matched.category_matches,
                                        match_highlight,
                                    )),
                            )
                            .child(div().flex_1().min_w_0().truncate().child(highlighted_text(
                                label,
                                &entry.matched.label_matches,
                                match_highlight,
                            ))),
                    )
                    .when_some(shortcut, |row, shortcut| {
                        row.child(key_badge(shortcut, theme))
                    })
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.run_command(command.clone(), CommandSource::Palette, window, cx);
                    }))
                    .into_any_element(),
            );
        }
        if rows.is_empty() {
            rows.push(
                div()
                    .px(ui_px(8.))
                    .py(ui_px(10.))
                    .text_size(ui_px(12.))
                    .text_color(rgb(theme.muted))
                    .child("No matching commands")
                    .into_any_element(),
            );
        }

        let search_box = div().flex_none().child(input.clone());

        div()
            .id("command-popover-commands")
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .flex()
            .flex_col()
            .w(ui_px(520.))
            .max_w(window.viewport_size().width - ui_px(24.).to_pixels(window.rem_size()))
            .max_h(window.viewport_size().height - ui_px(64.).to_pixels(window.rem_size()))
            .p(ui_px(10.))
            .gap(ui_px(8.))
            .rounded_md()
            .bg(rgb(theme.panel))
            .border_1()
            .border_color(rgb(theme.border))
            .text_color(rgb(theme.text))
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
                            .text_color(rgb(theme.text))
                            .child("Command Palette"),
                    )
                    .child(key_badge(shortcuts::COMMAND_PALETTE_SHORTCUT, theme)),
            )
            .child(search_box)
            .child(
                div()
                    .id("command-palette-rows")
                    .flex()
                    .flex_col()
                    .flex_shrink(1.)
                    .min_h_0()
                    .max_h(ui_px(360.))
                    .gap(ui_px(2.))
                    .overflow_y_scroll()
                    .track_scroll(scroll)
                    .children(rows),
            )
            .child(popover_footer(COMMANDS_FOOTER_HINTS, theme))
    }
}

#[allow(clippy::too_many_arguments)]
fn popover_shell(
    id: impl Into<SharedString>,
    window: &Window,
    title: impl Into<SharedString>,
    counter: Option<String>,
    badge: impl Into<SharedString>,
    header_action: Option<AnyElement>,
    top_accessory: Option<AnyElement>,
    scroll: Option<&ScrollHandle>,
    rows: Vec<AnyElement>,
    footer_hints: &[KeyHint],
    theme: ThemePalette,
) -> Stateful<Div> {
    let id = id.into();
    let body_id = SharedString::from(format!("{id}-rows"));
    let scroll_list = div()
        .id(body_id)
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .max_h(ui_px(300.))
        .gap(ui_px(2.))
        .overflow_y_scroll()
        .when_some(scroll, |list, handle| list.track_scroll(handle))
        .children(rows);
    let body = div()
        .relative()
        .flex()
        .flex_shrink(1.)
        .min_h_0()
        .child(scroll_list)
        .when_some(scroll, |container, handle| {
            container.child(vertical_scrollbar(handle.clone(), theme))
        });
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
        .bg(rgb(theme.panel))
        .border_1()
        .border_color(rgb(theme.border))
        .text_color(rgb(theme.text))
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
                        .flex()
                        .items_center()
                        .gap(ui_px(6.))
                        .child(
                            div()
                                .text_size(ui_px(13.))
                                .text_color(rgb(theme.text))
                                .child(title.into()),
                        )
                        .when_some(counter, |header, text| {
                            header.child(
                                div()
                                    .text_size(ui_px(11.))
                                    .text_color(rgb(theme.muted))
                                    .child(text),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(ui_px(6.))
                        .children(header_action)
                        .child(key_badge(badge.into(), theme)),
                ),
        )
        .children(top_accessory)
        .child(body)
        .child(popover_footer(footer_hints, theme))
}

fn should_reveal_index(revealed: &Cell<Option<usize>>, target: Option<usize>) -> Option<usize> {
    let target = target?;
    if revealed.get() == Some(target) {
        return None;
    }
    revealed.set(Some(target));
    Some(target)
}

fn popover_counter_label(highlighted: Option<usize>, total: usize) -> Option<String> {
    if total <= 1 {
        return None;
    }
    let current = highlighted.map_or(1, |index| (index + 1).min(total));
    Some(format!("{current}/{total}"))
}

fn scrollbar_thumb_metrics(
    viewport_height: f32,
    max_offset_y: f32,
    offset_y: f32,
) -> Option<(f32, f32)> {
    if viewport_height <= 0. || max_offset_y <= 0.5 {
        return None;
    }
    let content_height = viewport_height + max_offset_y;
    let thumb_height =
        (viewport_height * (viewport_height / content_height)).clamp(20., viewport_height);
    let progress = (-offset_y / max_offset_y).clamp(0., 1.);
    let thumb_y = (viewport_height - thumb_height) * progress;
    Some((thumb_y, thumb_height))
}

fn vertical_scrollbar(scroll: ScrollHandle, theme: ThemePalette) -> AnyElement {
    let color = gpui::rgba((theme.muted << 8) | 0x73);
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let viewport_h = f32::from(bounds.size.height);
            let max_y = f32::from(scroll.max_offset().y);
            let offset_y = f32::from(scroll.offset().y);
            let Some((thumb_y, thumb_h)) = scrollbar_thumb_metrics(viewport_h, max_y, offset_y)
            else {
                return;
            };
            let thumb_bounds = Bounds::new(
                point(bounds.origin.x, bounds.origin.y + px(thumb_y)),
                size(bounds.size.width, px(thumb_h)),
            );
            window.paint_quad(fill(thumb_bounds, color).corner_radii(px(2.)));
        },
    )
    .absolute()
    .top_0()
    .bottom_0()
    .right(px(1.))
    .w(px(3.))
    .into_any_element()
}

fn command_section_header(
    title: &'static str,
    top_divider: bool,
    theme: ThemePalette,
) -> AnyElement {
    div()
        .flex_none()
        .px(ui_px(8.))
        .pt(ui_px(if top_divider { 6. } else { 2. }))
        .pb(ui_px(2.))
        .when(top_divider, |header| {
            header
                .mt(ui_px(4.))
                .border_t_1()
                .border_color(rgb(theme.border))
        })
        .text_size(ui_px(11.))
        .text_color(rgb(theme.muted))
        .child(title)
        .into_any_element()
}

fn highlighted_text(
    text: impl Into<SharedString>,
    ranges: &[std::ops::Range<usize>],
    highlight: HighlightStyle,
) -> AnyElement {
    let text = text.into();
    if ranges.is_empty() {
        text.into_any_element()
    } else {
        StyledText::new(text)
            .with_highlights(ranges.iter().cloned().map(|range| (range, highlight)))
            .into_any_element()
    }
}

fn popover_row(id: impl Into<ElementId>, selected: bool, theme: ThemePalette) -> Stateful<Div> {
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
        .text_color(rgb(theme.text))
        .when(selected, |row| row.bg(rgb(theme.active_surface)))
        .hover(move |style| style.bg(rgb(theme.active_surface)))
        .cursor_pointer()
}

fn key_badge(keys: impl Into<SharedString>, theme: ThemePalette) -> Div {
    div()
        .flex_none()
        .px(ui_px(5.))
        .py(ui_px(1.))
        .rounded_sm()
        .bg(rgb(theme.background))
        .border_1()
        .border_color(rgb(theme.border))
        .text_size(ui_px(11.))
        .text_color(rgb(theme.muted))
        .child(keys.into())
}

fn muted_tag(label: impl Into<SharedString>, theme: ThemePalette) -> Div {
    div()
        .flex_none()
        .text_size(ui_px(11.))
        .text_color(rgb(theme.muted))
        .child(label.into())
}

fn action_chip(
    id: impl Into<ElementId>,
    label: &'static str,
    enabled: bool,
    theme: ThemePalette,
) -> Stateful<Div> {
    div()
        .id(id.into())
        .flex_none()
        .px(ui_px(5.))
        .py(ui_px(1.))
        .rounded_sm()
        .text_size(ui_px(11.))
        .text_color(rgb(theme.muted))
        .when(enabled, |chip| {
            chip.cursor_pointer().hover(move |style| {
                style
                    .bg(rgb(theme.hover_surface))
                    .text_color(rgb(theme.text))
            })
        })
        .when(!enabled, |chip| chip.opacity(0.35))
        .child(label)
}

fn popover_footer(hints: &[KeyHint], theme: ThemePalette) -> Div {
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
        .border_color(rgb(theme.border))
        .children(hints.iter().map(|hint| {
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(ui_px(4.))
                .child(key_badge(hint.keys, theme))
                .child(
                    div()
                        .text_size(ui_px(11.))
                        .text_color(rgb(theme.muted))
                        .child(hint.label),
                )
        }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reveal_index_fires_on_open_and_selection_change_without_repeating_same_row() {
        let revealed = Cell::new(None);
        assert_eq!(should_reveal_index(&revealed, None), None);
        assert_eq!(should_reveal_index(&revealed, Some(9)), Some(9));
        assert_eq!(should_reveal_index(&revealed, Some(9)), None);
        assert_eq!(should_reveal_index(&revealed, Some(8)), Some(8));
        assert_eq!(should_reveal_index(&revealed, Some(8)), None);
    }

    #[test]
    fn popover_counter_label_omits_single_item_and_clamps_index() {
        assert_eq!(popover_counter_label(Some(0), 0), None);
        assert_eq!(popover_counter_label(Some(0), 1), None);
        assert_eq!(popover_counter_label(Some(9), 10), Some("10/10".to_owned()));
        assert_eq!(popover_counter_label(None, 4), Some("1/4".to_owned()));
        assert_eq!(popover_counter_label(Some(12), 4), Some("4/4".to_owned()));
    }

    #[test]
    fn scrollbar_thumb_metrics_tracks_overflow_bounds_and_scroll_progress() {
        assert_eq!(scrollbar_thumb_metrics(300., 0., 0.), None);
        assert_eq!(scrollbar_thumb_metrics(300., 0.5, 0.), None);
        assert_eq!(scrollbar_thumb_metrics(0., 120., 0.), None);

        let (top_y, top_h) = scrollbar_thumb_metrics(300., 300., 0.).unwrap();
        assert!((top_y - 0.).abs() < 0.01);
        assert!((top_h - 150.).abs() < 0.01);

        let (bottom_y, bottom_h) = scrollbar_thumb_metrics(300., 300., -300.).unwrap();
        assert!((bottom_h - 150.).abs() < 0.01);
        assert!((bottom_y - 150.).abs() < 0.01);

        let (min_y, min_h) = scrollbar_thumb_metrics(300., 10_000., -5_000.).unwrap();
        assert!((min_h - 20.).abs() < 0.01);
        assert!((min_y - 140.).abs() < 0.01);
    }
}
