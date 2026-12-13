use crate::runtime::catalog::DeckAction;

use super::*;

pub(super) fn column() -> Div {
    div().flex().flex_col().gap(px(8.))
}
pub(super) fn row() -> Div {
    div().flex().items_center().gap(px(8.))
}
impl Colors {
    pub(super) fn muted(self, text: impl Into<SharedString>) -> Div {
        div()
            .text_color(self.muted)
            .text_size(px(12.))
            .child(text.into())
    }
    pub(super) fn button(
        self,
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        enabled: bool,
    ) -> Stateful<Div> {
        div()
            .id(id)
            .flex_shrink_0()
            .px(px(8.))
            .py(px(5.))
            .rounded_md()
            .border_1()
            .border_color(self.border)
            .bg(self.panel)
            .text_color(if enabled { self.text } else { self.muted })
            .when(enabled, |button| {
                button.cursor_pointer().hover(|style| style.bg(self.hover))
            })
            .child(label.into())
    }
}

impl DeckView {
    pub(super) fn action_button(
        &self,
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        snapshot: &Arc<Snapshot>,
        action: Option<DeckAction>,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let colors = self.colors;
        let enabled = action.is_some() && self.ready(snapshot);
        let snapshot = snapshot.clone();
        colors.button(id, label, enabled).when(enabled, |button| {
            button.on_click(cx.listener(move |view, _, _, cx| {
                if let Some(action) = &action {
                    view.submit(&snapshot, action.clone());
                }
                view.menu = None;
                view.refresh_view();
                cx.notify();
            }))
        })
    }

    pub(super) fn menu_view(&self, cx: &mut Context<Self>) -> Option<Div> {
        let colors = self.colors;
        let (snapshot, slot) = self.menu.as_ref()?;
        let run = slot.run.as_ref()?;
        let cached = snapshot.generation().is_none();
        let host_label = self
            .catalog_view
            .hosts
            .get(&snapshot.host)
            .map(|host| host.label.clone());
        let resolved_provider = self
            .session
            .ai_agents
            .provider_display_name(run.provider_id.as_deref(), run.provider);
        let mut menu = column()
            .id("agent-actions")
            .p(px(16.))
            .w_full()
            .max_w(px(280.))
            .max_h_full()
            .overflow_y_scroll()
            .rounded_lg()
            .border_1()
            .border_color(colors.border)
            .bg(colors.panel)
            .child(
                colors
                    .describe(run, cached, resolved_provider.as_deref())
                    .when_some(host_label, |view, label| view.child(colors.muted(label)))
                    .child(colors.muted(placement_label(Some(slot)))),
            )
            .on_mouse_down_out(cx.listener(|view, _, _, cx| {
                view.menu = None;
                view.refresh_view();
                cx.notify();
            }));
        if slot.revision != 0
            && let Some(run_key) = run.key.as_ref()
        {
            menu = menu.child(self.action_button(
                "pin-agent",
                if slot.pinned { "Unpin" } else { "Pin" },
                snapshot,
                Some(DeckAction::SetPinned {
                    run: run_key.clone(),
                    pinned: !slot.pinned,
                }),
                cx,
            ));
        }
        if let (Some(run_key), Some(attention_id)) =
            (run.key.as_ref(), run.latest_unseen_attention_id.as_ref())
        {
            menu = menu.child(self.action_button(
                "ack-agent",
                "Acknowledge alert",
                snapshot,
                Some(DeckAction::AcknowledgeAttention {
                    run: run_key.clone(),
                    attention_id: attention_id.clone(),
                }),
                cx,
            ));
        }
        Some(
            div()
                .absolute()
                .occlude()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .p(px(8.))
                .bg(colors.scrim)
                .child(menu),
        )
    }

    pub(super) fn expanded(&mut self, window: &Window, cx: &mut Context<Self>) -> Div {
        let colors = self.colors;
        let mut content = column().w_full().flex_1().min_h_0().p(px(16.));
        if self.section == Section::Hosts {
            content = content.child(self.hosts(cx));
        } else if self.section == Section::Notifications {
            content = content.child(self.notifications(cx));
        } else if self.view.snapshot.is_some()
            || !self.deck_order.is_empty()
            || !self.catalog_view.hosts.is_empty()
        {
            let sections = [
                (Section::Slots, "Deck".to_owned()),
                (Section::Overflow, format!("Queue ({})", self.queue_len())),
            ];
            content = content.child(row().children(sections.into_iter().enumerate().map(
                |(index, (section, label))| {
                    colors
                        .button(("section", index), label, true)
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.section = section;
                            view.held.cancel();
                            view.set_page(0);
                            cx.notify();
                        }))
                },
            )));
            content = content.child(match self.section {
                Section::Slots => self.board(window, cx),
                Section::Overflow => self.overflow(window, cx),
                _ => column(),
            });
        } else {
            content = content.child(colors.muted("Connecting to Corvid…"));
        }
        column()
            .size_full()
            .gap_0()
            .child(self.window_header(cx))
            .child(self.header(cx))
            .child(
                div()
                    .id("management-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(content),
            )
            .when(!cfg!(target_os = "macos"), |view| {
                view.child(self.footer(cx))
            })
    }

    fn header(&self, cx: &mut Context<Self>) -> Div {
        let colors = self.colors;
        column()
            .flex_shrink_0()
            .p(px(12.))
            .bg(colors.panel)
            .child(
                row()
                    .flex_wrap()
                    .child(colors.button("hosts", "Hosts", true).on_click(
                        cx.listener(|view, _, window, cx| view.expand(Section::Hosts, window, cx)),
                    ))
                    .child(
                        colors
                            .button("notifications", "Notifications", true)
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.expand(Section::Notifications, window, cx)
                            })),
                    ),
            )
            .child(self.layout_controls(cx))
    }
}
