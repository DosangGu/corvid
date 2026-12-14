mod banners;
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
            .when_some(
                ui.as_ref().and_then(|ui| self.restore_errors(ui, cx)),
                |root, errors| root.child(errors),
            )
            .when_some(
                ui.as_ref().and_then(|ui| self.legacy_host_banner(ui, cx)),
                |root, banner| root.child(banner),
            )
            .when_some(
                (!showing_placeholder)
                    .then(|| self.connection_banner(ui.as_ref(), cx))
                    .flatten(),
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
            .when_some(
                (!showing_placeholder && !self.switcher_open)
                    .then(|| self.toast_view(cx))
                    .flatten(),
                |root, toast| root.child(toast),
            )
            .when(
                self.switcher_open
                    || self.leader
                    || matches!(
                        self.navigation,
                        Some(
                            navigation::Overlay::Tabs { .. }
                                | navigation::Overlay::Panes(_)
                                | navigation::Overlay::PluginLauncher { .. }
                        )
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
                                    | navigation::Overlay::Panes(_)
                                    | navigation::Overlay::PluginLauncher { .. }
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
