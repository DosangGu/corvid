use super::*;
use gpui::{Animation, AnimationExt, TextRun, linear_color_stop, linear_gradient, svg};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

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
    pub(super) fn focus_action(
        &self,
        snapshot: &Arc<Snapshot>,
        slot: Option<&PresentedSlot>,
        run: Option<&PresentedRun>,
    ) -> Option<FocusAction> {
        if !self.ready(snapshot) {
            return None;
        }
        let run = run?;
        if snapshot.host == self.session.catalog.current_host
            && !self.session.background.desktop.connected()
            && let (Some(slot), Some(binding)) = (slot, &self.binding)
            && let Some(body) = snapshot.focus(slot, binding)
        {
            return Some(FocusAction::Companion(snapshot.clone(), Box::new(body)));
        }
        let key = snapshot.live_key(run)?;
        snapshot.desktop_run_target(key)?;
        Some(FocusAction::Desktop(snapshot.clone(), key.clone()))
    }

    pub(super) fn card(
        &self,
        snapshot: &Arc<Snapshot>,
        slot: &PresentedSlot,
        index: usize,
        width: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        self.run_card(
            snapshot,
            slot.run.as_ref(),
            Some(slot),
            index,
            width,
            window,
            cx,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_card(
        &self,
        snapshot: &Arc<Snapshot>,
        run: Option<&PresentedRun>,
        slot: Option<&PresentedSlot>,
        index: usize,
        width: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let colors = self.colors;
        let cached = snapshot.generation().is_none();
        let action = self.focus_action(snapshot, slot, run);
        let height = if self.window.expanded {
            width
        } else {
            crate::shell::KEY_HEIGHT
        };
        let face = colors.card_face(
            run,
            cached,
            self.selected == index,
            index,
            width,
            height,
            window,
        );
        let mut card = self.attach_card_action(face, index, action, cx);
        if let Some(run) = run {
            card = card.when(self.menu.is_none(), |card| {
                RunDetails::attach(card, run, cx)
            });
            let mut captured = slot.cloned().unwrap_or_else(|| PresentedSlot {
                run: Some(run.clone()),
                ..Default::default()
            });
            captured.run = Some(run.clone());
            let snapshot = snapshot.clone();
            card = card.on_mouse_down(
                MouseButton::Right,
                cx.listener(move |view, _, _, cx| {
                    view.held.cancel();
                    view.menu = Some((snapshot.clone(), captured.clone()));
                    cx.notify();
                }),
            );
        }
        card
    }

    pub(super) fn attach_card_action(
        &self,
        face: Div,
        index: usize,
        action: Option<FocusAction>,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let colors = self.colors;
        let mut card = face.id(("agent", index));
        if let Some(action) = action {
            card = card
                .cursor_pointer()
                .when(self.selected != index, |card| {
                    card.hover(|style| style.border_color(colors.muted))
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |view, _, _, cx| {
                        view.selected = index;
                        view.held.press(Input::Pointer, index, action.clone());
                        cx.notify();
                    }),
                )
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(move |view, _, _, cx| {
                        if let Some(action) = view.held.release(Input::Pointer, index) {
                            view.activate(action);
                        }
                        cx.notify();
                    }),
                );
        }
        card
    }

    fn action_button(
        &self,
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        snapshot: &Arc<Snapshot>,
        body: Option<Body>,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let colors = self.colors;
        let enabled = body.is_some() && self.ready(snapshot);
        let snapshot = snapshot.clone();
        colors.button(id, label, enabled).when(enabled, |button| {
            button.on_click(cx.listener(move |view, _, _, cx| {
                if let Some(body) = &body {
                    view.submit(&snapshot, body.clone());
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
                    .describe(run, cached)
                    .when_some(host_label, |view, label| view.child(colors.muted(label)))
                    .child(colors.muted(placement_label(Some(slot)))),
            )
            .on_mouse_down_out(cx.listener(|view, _, _, cx| {
                view.menu = None;
                view.refresh_view();
                cx.notify();
            }));
        if slot.revision != 0 {
            menu = menu.child(self.action_button(
                "pin-agent",
                if slot.pinned { "Unpin" } else { "Pin" },
                snapshot,
                snapshot.pin(slot),
                cx,
            ));
        }
        if run.latest_unseen_attention_id.is_some() {
            menu = menu.child(self.action_button(
                "ack-agent",
                "Acknowledge alert",
                snapshot,
                snapshot.acknowledge(run),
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
        let mut content = column().flex_1().min_h_0().p(px(16.));
        if self.section == Section::Hosts {
            content = content.child(self.hosts(cx));
        } else if self.section == Section::Notifications {
            content = content.child(self.notifications(cx));
        } else if self.view.snapshot.is_some()
            || !self.deck_order.is_empty()
            || !self.catalog_view.hosts.is_empty()
        {
            let multi_host = self.catalog_view.hosts.len() > 1;
            let ended_entries: Vec<String> = self
                .catalog_view
                .hosts
                .values()
                .flat_map(|host| {
                    host.pages.first().into_iter().flat_map(move |snapshot| {
                        snapshot.data.recent_ended.iter().map(move |run| {
                            if multi_host {
                                format!("{} · Run · {}", host.label, short_id(&run.agent_run_id))
                            } else {
                                format!("Run · {}", short_id(&run.agent_run_id))
                            }
                        })
                    })
                })
                .collect();
            let sections = [
                (Section::Slots, "Deck".to_owned()),
                (Section::Overflow, format!("Queue ({})", self.queue_len())),
                (Section::History, "Run history".to_owned()),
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
                Section::History => {
                    let empty = ended_entries.is_empty();
                    column()
                        .children(ended_entries.into_iter().map(|label| colors.muted(label)))
                        .when(empty, |view| {
                            view.child(colors.muted("No runs removed from the Deck yet."))
                        })
                }
                _ => column(),
            });
        } else {
            content = content.child(colors.muted("Connecting to companion…"));
        }
        #[cfg(windows)]
        if self.pairing.is_open() {
            content = column().p(px(16.)).child(self.pair_form(cx));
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
        let mut header = column().flex_shrink_0().p(px(12.)).bg(colors.panel).child(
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
        );
        if !cfg!(target_os = "macos")
            && let Some(code) = self.connection_issue()
        {
            header = header.child(colors.muted(format!("Connection issue ({code})")));
        }
        if let Some(snapshot) = &self.view.snapshot
            && !self.session.background.desktop.connected()
        {
            header = header.child(colors.muted("Target terminal")).child(
                row().flex_wrap().children(
                    snapshot
                        .data
                        .bindings
                        .iter()
                        .filter(|binding| snapshot.contains_binding(binding))
                        .enumerate()
                        .map(|(index, binding)| {
                            let binding = binding.clone();
                            let selected = self.binding.as_ref() == Some(&binding);
                            colors
                                .button(
                                    ("binding", index),
                                    binding_label(&binding),
                                    self.ready(snapshot),
                                )
                                .when(selected, |button| button.text_color(colors.accent))
                                .when(self.ready(snapshot), |button| {
                                    button.on_click(cx.listener(move |view, _, _, cx| {
                                        view.binding = Some(binding.clone());
                                        view.held.cancel();
                                        cx.notify();
                                    }))
                                })
                        }),
                ),
            );
            #[cfg(windows)]
            if snapshot.can_pair_wezterm {
                header = header.child(
                    colors
                        .button("pair", "Pair WezTerm…", self.ready(snapshot))
                        .when(self.ready(snapshot), |button| {
                            button.on_click(cx.listener(|view, _, _, cx| {
                                view.pairing.open(&view.session.signal);
                                cx.notify();
                            }))
                        }),
                );
            }
        }
        header.child(self.layout_controls(cx))
    }

    fn connection_issue(&self) -> Option<&str> {
        self.view
            .snapshot
            .as_ref()?
            .data
            .issue_code
            .as_deref()
            .filter(|code| safe_code(code))
    }

    fn board(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let width = f32::from(window.viewport_size().width) - 32.;
        let columns = ((width + 12.) / 164.).floor().clamp(1., 6.) as usize;
        let edge = ((width - 12. * (columns - 1) as f32) / columns as f32).clamp(100., 212.);
        row().flex_wrap().gap(px(12.)).children(
            self.mini_tiles()
                .iter()
                .enumerate()
                .map(|(index, tile)| self.tile_card(*tile, index, edge, window, cx)),
        )
    }

    fn overflow(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let colors = self.colors;
        let mut view = column().child(
            row()
                .child(
                    colors
                        .button("previous", "Previous", self.page > 0)
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.set_page(view.page.saturating_sub(1));
                            view.held.cancel();
                            cx.notify();
                        })),
                )
                .child(colors.muted(format!("Page {} of {}", self.page + 1, self.queue_pages())))
                .child(
                    colors
                        .button("next", "Next", self.page + 1 < self.queue_pages())
                        .on_click(cx.listener(|view, _, _, cx| {
                            if view.page + 1 < view.queue_pages() {
                                view.set_page(view.page + 1);
                            }
                            view.held.cancel();
                            cx.notify();
                        })),
                ),
        );
        let tiles = self.queue_tiles();
        view = view.child(
            row().flex_wrap().children(
                tiles
                    .iter()
                    .enumerate()
                    .map(|(index, tile)| self.tile_card(*tile, index, 150., window, cx)),
            ),
        );
        let page_size = corvid_companion::PRESENTATION_PAGE_SIZE as usize;
        let mut suppressed = false;
        for (index, (snapshot, run)) in self
            .hidden_runs()
            .skip(self.page as usize * page_size)
            .take(page_size)
            .enumerate()
        {
            suppressed = true;
            view = view.child(self.action_button(
                ("readd", index),
                format!("Re-add {}", short_id(&run.agent_run_id)),
                snapshot,
                snapshot.readd(run),
                cx,
            ));
        }
        if tiles.is_empty() && !suppressed {
            view = view.child(colors.muted("No queued agents on this page."));
        }
        view
    }

    fn hosts(&mut self, cx: &mut Context<Self>) -> Div {
        let colors = self.colors;
        let mut content = column().child(
            colors
                .button("refresh-hosts", "Refresh hosts", true)
                .on_click(cx.listener(|view, _, _, cx| {
                    view.session.catalog.refresh_hosts();
                    view.refresh_view();
                    cx.notify();
                })),
        );
        for (index, (&host_id, host)) in self.catalog_view.hosts.iter().enumerate() {
            let display = Display {
                link: host.link,
                snapshot: host.pages.first().cloned(),
                ..Default::default()
            };
            let mut header_row = row()
                .child(host.label.clone())
                .child(colors.muted(connection_text(&display).unwrap_or("Live")));
            if host.needs_reconnect() {
                header_row = header_row.child(
                    colors
                        .button(("reconnect-host", index), "Reconnect", true)
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.session.catalog.reconnect_host(host_id);
                            cx.notify();
                        })),
                );
            }
            let mut entry = column()
                .p(px(12.))
                .bg(colors.panel)
                .rounded_lg()
                .child(header_row);
            for (snapshot, run) in host.runs().take(crate::catalog::HOST_PREVIEW_LIMIT) {
                entry = entry.child(colors.muted(format!(
                    "{} · {} · {} pending",
                    run.key
                        .as_ref()
                        .map_or_else(|| "unknown".into(), |key| short_id(&key.agent_run_id)),
                    status(run, snapshot.generation().is_none()).0,
                    run.pending_requests
                )));
            }
            let omitted = host
                .runs()
                .count()
                .saturating_sub(crate::catalog::HOST_PREVIEW_LIMIT);
            if omitted > 0 {
                entry = entry.child(colors.muted(format!("{omitted} additional runs in the Deck")));
            }
            content = content.child(entry);
        }
        content
    }

    fn notifications(&self, cx: &mut Context<Self>) -> Div {
        let colors = self.colors;
        let background = self.session.background.view.borrow().clone();
        let settings = &background.settings;
        let capabilities = background.capabilities;
        let choices = [
            ("Show OS notifications", settings.enabled),
            ("Questions and approvals", settings.input),
            ("New responses", settings.responses),
            ("Errors", settings.failures),
            ("Sound", settings.sound),
            ("Start Agent Deck at login", settings.start_at_login),
        ];
        let mut view = column()
            .when(cfg!(target_os = "macos"), |view| {
                view.child(
                    column()
                        .p(px(12.))
                        .rounded_lg()
                        .bg(colors.panel)
                        .child(div().font_weight(FontWeight::SEMIBOLD).child("Deck status"))
                        .child(
                            colors
                                .muted(self.status_message().unwrap_or_else(|| "Connected".into())),
                        )
                        .when_some(self.connection_issue(), |status, code| {
                            status.child(colors.muted(format!("Connection issue ({code})")))
                        }),
                )
            })
            .children(
                choices
                    .into_iter()
                    .enumerate()
                    .filter(|(index, _)| match index {
                        4 => capabilities.sound.ready(),
                        5 => capabilities.login_startup.ready(),
                        _ => true,
                    })
                    .map(|(index, (label, enabled))| {
                        colors
                            .button(
                                ("setting", index),
                                format!("{} {label}", if enabled { "☑" } else { "☐" }),
                                true,
                            )
                            .on_click(cx.listener(move |view, _, _, cx| {
                                let mut settings =
                                    view.session.background.view.borrow().settings.clone();
                                let value = match index {
                                    0 => &mut settings.enabled,
                                    1 => &mut settings.input,
                                    2 => &mut settings.responses,
                                    3 => &mut settings.failures,
                                    4 => &mut settings.sound,
                                    _ => &mut settings.start_at_login,
                                };
                                *value = !*value;
                                view.session.background.configure(settings);
                                cx.notify();
                            }))
                    }),
            )
            .child(
                row()
                    .flex_wrap()
                    .child(
                        colors
                            .button(
                                "pause",
                                if settings.paused_until_ms > now_ms() {
                                    "Resume notifications"
                                } else {
                                    "Pause for 1 hour"
                                },
                                true,
                            )
                            .on_click(cx.listener(|view, _, _, cx| {
                                let mut settings =
                                    view.session.background.view.borrow().settings.clone();
                                settings.paused_until_ms = if settings.paused_until_ms > now_ms() {
                                    0
                                } else {
                                    now_ms().saturating_add(3_600_000)
                                };
                                view.session.background.configure(settings);
                                cx.notify();
                            })),
                    )
                    .child(
                        colors
                            .button(
                                "test-notification",
                                "Send test notification",
                                capabilities.notifications.ready(),
                            )
                            .when(capabilities.notifications.ready(), |button| {
                                button.on_click(cx.listener(|view, _, _, _| {
                                    view.session.background.test_notification()
                                }))
                            }),
                    )
                    .child(
                        colors
                            .button("quit", "Quit Corvid Agent Deck", true)
                            .on_click(cx.listener(|view, _, _, _| view.session.signal.quit())),
                    ),
            );
        if !background.status.is_empty() {
            view = view.child(colors.muted(background.status));
        }
        if let Some(notice) = &self.selected_notice {
            let focus_error = background
                .history
                .iter()
                .find(|entry| !notice.summary && entry.key == notice.key)
                .and_then(|entry| entry.focus_error.clone());
            let key = notice.key.run();
            let snapshot = self
                .notification_target(&key)
                .filter(|_| !notice.summary)
                .cloned();
            view = view.child(
                column()
                    .child(notice.title.clone())
                    .child(colors.muted(notice.body.clone()))
                    .when_some(focus_error, |detail, error| {
                        detail.child(colors.muted(error))
                    })
                    .child(
                        colors
                            .button(
                                "focus-notification",
                                "Open existing terminal in Desktop",
                                snapshot.is_some(),
                            )
                            .when_some(snapshot, |button, snapshot| {
                                button.on_click(cx.listener(move |view, _, _, cx| {
                                    view.focus_run(snapshot.clone(), key.clone(), false);
                                    cx.notify();
                                }))
                            }),
                    ),
            );
        }
        view = view.child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .child("Recent notifications"),
        );
        if background.history.is_empty() {
            view = view.child(colors.muted("New agent notifications will appear here."));
        }
        view.children(
            background
                .history
                .into_iter()
                .enumerate()
                .map(|(index, notice)| {
                    column().child(
                        colors
                            .button(("notice", index), notice.title.clone(), true)
                            .flex()
                            .flex_col()
                            .items_start()
                            .gap(px(2.))
                            .child(
                                colors
                                    .muted(notice.body.clone())
                                    .max_w_full()
                                    .text_size(px(11.))
                                    .truncate(),
                            )
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.selected_notice = Some(notice.clone());
                                cx.notify();
                            })),
                    )
                }),
        )
    }
}

impl Colors {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn card_face(
        self,
        run: Option<&PresentedRun>,
        cached: bool,
        selected: bool,
        index: usize,
        width: f32,
        height: f32,
        window: &Window,
    ) -> Div {
        let status = run.map(|run| status(run, cached).1);
        let color = status.map(|status| self.status(status));
        let face = div()
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(4.))
            .rounded_lg()
            .border_color(color.unwrap_or(self.border))
            .when(run.is_none(), |face| face.border_1())
            .when_some(color, |face, color| {
                let (top, bottom) = if status == Some(StatusColor::Muted) {
                    (0.118, 0.047)
                } else {
                    (0.227, 0.075)
                };
                face.border_2().bg(linear_gradient(
                    180.,
                    linear_color_stop(gpui::Rgba { a: top, ..color }, 0.),
                    linear_color_stop(gpui::Rgba { a: bottom, ..color }, 1.),
                ))
            })
            .when_some(run, |face, run| {
                let muted = status == Some(StatusColor::Muted);
                let title_color = if muted { self.muted } else { self.text };
                let title = card_title(run);
                let font_size = if height <= crate::shell::KEY_HEIGHT + 1.0 {
                    px(11.)
                } else {
                    px(12.)
                };
                let available_width = (width - 18.0).max(20.0);
                let mut hasher = DefaultHasher::new();
                index.hash(&mut hasher);
                title.hash(&mut hasher);
                available_width.to_bits().hash(&mut hasher);
                let anim_seed = hasher.finish();
                face.child(
                    svg()
                        .path(status.map(status_icon).unwrap_or(chrome::STATUS_IDLE))
                        .size(px((width.min(height) * 0.42).clamp(26., 68.)))
                        .text_color(title_color),
                )
                .child(self.marquee_title(
                    title,
                    anim_seed,
                    available_width,
                    font_size,
                    title_color,
                    window,
                ))
            })
            .when(
                run.is_some_and(|run| working_with_unverified_input(run, cached)),
                |face| {
                    face.child(
                        div()
                            .absolute()
                            .top(px(5.))
                            .right(px(5.))
                            .size(px(7.))
                            .rounded_full()
                            .bg(self.working),
                    )
                },
            );

        // Selection surrounds the status border instead of replacing its color.
        div()
            .w(px(width))
            .h(px(height))
            .flex_shrink_0()
            .p(px(2.))
            .rounded(px(11.))
            .border_1()
            .border_color(if selected && run.is_some() {
                self.text
            } else {
                rgba(0x00000000)
            })
            .bg(if run.is_some() {
                self.panel
            } else {
                self.empty_card
            })
            .child(face)
    }

    fn marquee_title(
        self,
        title: &str,
        anim_seed: u64,
        available_width: f32,
        font_size: gpui::Pixels,
        color: gpui::Rgba,
        window: &Window,
    ) -> Div {
        let run = TextRun {
            len: title.len(),
            font: card_font(window),
            color: color.into(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let line = window.text_system().shape_line(
            SharedString::from(title.to_owned()),
            font_size,
            &[run],
            None,
        );
        let overflow = (f32::from(line.width) - available_width).max(0.0);
        if overflow <= 0.5 {
            return div()
                .w_full()
                .px(px(4.))
                .flex()
                .justify_center()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_size(font_size)
                .text_color(color)
                .child(title.to_owned());
        }
        let label = div()
            .whitespace_nowrap()
            .flex_shrink_0()
            .text_size(font_size)
            .text_color(color)
            .child(title.to_owned())
            .with_animation(
                ElementId::Name(SharedString::from(format!("card-title-{anim_seed:x}"))),
                Animation::new(marquee_duration(overflow)).repeat(),
                move |el, delta| el.ml(px(-marquee_offset(delta, overflow))),
            );
        div()
            .w_full()
            .px(px(4.))
            .overflow_hidden()
            .flex()
            .items_center()
            .child(label)
    }
}

const MARQUEE_PAUSE_SECS: f32 = 1.2;
const MARQUEE_SPEED_PX_PER_SEC: f32 = 30.0;
const MARQUEE_MIN_TRAVEL_SECS: f32 = 0.6;

fn card_title(run: &PresentedRun) -> &str {
    run.session_title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .unwrap_or("Untitled")
}

#[cfg(target_os = "macos")]
fn card_font(window: &Window) -> gpui::Font {
    window.text_style().font()
}

#[cfg(not(target_os = "macos"))]
fn card_font(window: &Window) -> gpui::Font {
    let mut font = window.text_style().font();
    font.family = "Segoe UI".into();
    font
}

fn marquee_duration(overflow: f32) -> Duration {
    let travel = (overflow.max(0.0) / MARQUEE_SPEED_PX_PER_SEC).max(MARQUEE_MIN_TRAVEL_SECS);
    Duration::from_secs_f32(2.0 * MARQUEE_PAUSE_SECS + 2.0 * travel)
}

fn marquee_offset(progress: f32, overflow: f32) -> f32 {
    if overflow <= 0.0 {
        return 0.0;
    }
    let progress = progress.clamp(0.0, 1.0);
    let travel = (overflow / MARQUEE_SPEED_PX_PER_SEC).max(MARQUEE_MIN_TRAVEL_SECS);
    let total = 2.0 * MARQUEE_PAUSE_SECS + 2.0 * travel;
    let elapsed = progress * total;
    if elapsed <= MARQUEE_PAUSE_SECS {
        0.0
    } else if elapsed <= MARQUEE_PAUSE_SECS + travel {
        overflow * ((elapsed - MARQUEE_PAUSE_SECS) / travel)
    } else if elapsed <= 2.0 * MARQUEE_PAUSE_SECS + travel {
        overflow
    } else {
        let back = elapsed - (2.0 * MARQUEE_PAUSE_SECS + travel);
        overflow * (1.0 - back / travel).clamp(0.0, 1.0)
    }
}

fn status_icon(status: StatusColor) -> &'static str {
    match status {
        StatusColor::Working => chrome::STATUS_WORKING,
        StatusColor::Attention => chrome::STATUS_ATTENTION,
        StatusColor::Response => chrome::STATUS_RESPONSE,
        StatusColor::Error => chrome::STATUS_ERROR,
        StatusColor::Muted => chrome::STATUS_IDLE,
    }
}

fn placement_label(slot: Option<&PresentedSlot>) -> String {
    match slot.filter(|slot| slot.revision != 0) {
        Some(slot) => format!(
            "Slot {:02} · {}",
            slot.slot_id,
            if slot.pinned { "Pinned" } else { "Unpinned" },
        ),
        None => "Queued · No slot assigned".into(),
    }
}

struct RunDetails {
    deck: gpui::Entity<DeckView>,
    key: PresentedRunKey,
}

impl RunDetails {
    fn attach(card: Stateful<Div>, run: &PresentedRun, cx: &Context<DeckView>) -> Stateful<Div> {
        let Some(key) = run.key.clone() else {
            return card;
        };
        let deck = cx.entity();
        card.tooltip(move |_, cx| {
            cx.new(|cx| {
                cx.observe(&deck, |_, _, cx| cx.notify()).detach();
                Self {
                    deck: deck.clone(),
                    key: key.clone(),
                }
            })
            .into()
        })
    }

    fn content(&self, deck: &DeckView) -> Option<Div> {
        let host = deck
            .catalog_view
            .hosts
            .get(&Uuid::parse_str(&self.key.host_id).ok()?)?;
        let (snapshot, run) = host
            .runs()
            .find(|(_, run)| run.key.as_ref() == Some(&self.key))?;
        let slot = snapshot
            .data
            .slots
            .iter()
            .find(|slot| slot.run.as_ref() == Some(run));
        Some(
            deck.colors
                .describe(run, false)
                .child(deck.colors.muted(host.label.clone()))
                .child(deck.colors.muted(placement_label(slot))),
        )
    }
}

impl Render for RunDetails {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let deck = self.deck.read(cx);
        let colors = deck.colors;
        self.content(deck)
            .unwrap_or_else(|| colors.muted("Agent no longer displayed"))
            .w(window.viewport_size().width.min(px(280.)))
            .p(px(12.))
            .bg(colors.panel)
            .text_color(colors.text)
            .text_size(px(12.))
            .border_1()
            .border_color(colors.border)
            .rounded_md()
    }
}

fn provider(run: &PresentedRun) -> &str {
    if let Some(name) = corvid_agent_deck_core::provider::known_display_name(run.provider) {
        return name;
    }
    if let Some(app) = run
        .program_status
        .as_ref()
        .map(|status| status.app.trim())
        .filter(|app| !app.is_empty())
    {
        return app;
    }
    if let Some(title) = run
        .session_title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
    {
        return title;
    }
    "Agent"
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StatusColor {
    Muted,
    Working,
    Attention,
    Response,
    Error,
}

fn badge(raw: i32) -> (&'static str, StatusColor) {
    match AgentBadge::try_from(raw) {
        Ok(AgentBadge::Working) => ("Working", StatusColor::Working),
        Ok(AgentBadge::NeedsInput) => ("Needs input", StatusColor::Attention),
        Ok(AgentBadge::ResponseObserved) => ("New response", StatusColor::Response),
        Ok(AgentBadge::Ready) => ("Ready", StatusColor::Muted),
        Ok(AgentBadge::Interrupted) => ("Interrupted", StatusColor::Attention),
        Ok(AgentBadge::Error) => ("Error", StatusColor::Error),
        Ok(AgentBadge::Ended) => ("Ended", StatusColor::Muted),
        _ => ("Unknown", StatusColor::Muted),
    }
}
fn working_with_unverified_input(run: &PresentedRun, cached: bool) -> bool {
    availability_label(RunAvailability::try_from(run.availability).ok(), cached).is_none()
        && run.pending_requests == 0
        && run.unverified_requests > 0
        && run.collection == AgentCollection::Healthy as i32
        && PromptObservation::try_from(run.prompt_observation)
            .is_ok_and(PromptObservation::confirms_execution)
}

fn status(run: &PresentedRun, cached: bool) -> (&'static str, StatusColor) {
    if let Some(label) =
        availability_label(RunAvailability::try_from(run.availability).ok(), cached)
    {
        return (label, StatusColor::Muted);
    }
    if working_with_unverified_input(run, cached) {
        return ("Check terminal · Working", StatusColor::Attention);
    }
    if run.pending_requests == 0 && run.unverified_requests > 0 {
        if run.collection == AgentCollection::Healthy as i32
            && run.prompt_observation == PromptObservation::Responded as i32
        {
            return ("Check terminal · New response", StatusColor::Attention);
        }
        return ("Check terminal", StatusColor::Attention);
    }
    if run.pending_requests == 0
        && let Some(status) = run
            .program_status
            .as_ref()
            .filter(|status| status.phase() == corvid_protocol::wire::ProgramPhase::Blocked)
    {
        return (status.label(), StatusColor::Attention);
    }
    match prompt_detail(run) {
        Some(PromptObservation::Submitted) => ("Working (inferred)", StatusColor::Working),
        Some(PromptObservation::Responded) => badge(AgentBadge::ResponseObserved as i32),
        Some(observation) if observation.confirms_execution() => badge(AgentBadge::Working as i32),
        _ if matches!(
            AgentBadge::try_from(run.last_badge),
            Ok(AgentBadge::Unknown | AgentBadge::Unspecified)
        ) =>
        {
            run.program_status.as_ref().map_or_else(
                || badge(run.last_badge),
                |status| (status.label(), StatusColor::Muted),
            )
        }
        _ => badge(run.last_badge),
    }
}
impl Colors {
    fn status(self, color: StatusColor) -> gpui::Rgba {
        match color {
            StatusColor::Muted => self.muted,
            StatusColor::Working => self.working,
            StatusColor::Attention => self.attention,
            StatusColor::Response => self.response,
            StatusColor::Error => self.error,
        }
    }

    fn describe(self, run: &PresentedRun, cached: bool) -> Div {
        let (label, color) = status(run, cached);
        let title = run.session_title.as_deref().unwrap_or("Untitled session");
        let mut view = column()
            .child(div().truncate().child(title.to_owned()))
            .child(div().text_color(self.status(color)).child(label))
            .child(self.muted(provider(run).to_owned()))
            .child(self.muted(evidence_label(run)))
            .child(self.muted(format!(
                "{} pending · {} unverified · {} unseen",
                run.pending_requests, run.unverified_requests, run.unseen_attention
            )));
        if let Some(status) = &run.program_status {
            view = view.child(self.muted(status.detail()));
        }
        if let Some(age) = run.prompt_observed_unix_ms.and_then(observation_age) {
            view = view.child(self.muted(format!("Prompt activity observed {age} ago")));
        } else if let Some(age) = run.last_observed_unix_ms.and_then(observation_age) {
            view = view.child(self.muted(format!("Observed {age} ago")));
        }
        view
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn available(badge: AgentBadge) -> PresentedRun {
        PresentedRun {
            availability: RunAvailability::Available as i32,
            last_badge: badge as i32,
            ..Default::default()
        }
    }

    #[test]
    fn app_status_is_passive_and_a_recovered_prompt_updates_an_uncertain_card() {
        use corvid_protocol::wire::{ProgramPhase, ProgramStatus, ProgramWaitKind};

        let mut run = available(AgentBadge::Unknown);
        run.collection = AgentCollection::GapDetected as i32;
        run.program_status = Some(ProgramStatus {
            phase: ProgramPhase::Blocked as i32,
            wait_kind: ProgramWaitKind::Auth as i32,
            ..Default::default()
        });
        assert_eq!(
            status(&run, false),
            ("App waiting for login", StatusColor::Attention)
        );
        run.last_badge = AgentBadge::NeedsInput as i32;
        run.pending_requests = 1;
        assert_eq!(status(&run, false), ("Needs input", StatusColor::Attention));
        run.pending_requests = 0;
        run.last_badge = AgentBadge::Unknown as i32;
        run.unverified_requests = 1;
        run.collection = AgentCollection::Healthy as i32;
        run.prompt_observation = PromptObservation::Responded as i32;
        assert_eq!(
            status(&run, false),
            ("Check terminal · New response", StatusColor::Attention)
        );
    }

    #[test]
    fn blocked_program_status_surfaces_attention_when_working_without_pending_requests() {
        use corvid_protocol::wire::{ProgramPhase, ProgramStatus, ProgramWaitKind};

        let mut run = available(AgentBadge::Working);
        run.collection = AgentCollection::Healthy as i32;
        run.program_status = Some(ProgramStatus {
            phase: ProgramPhase::Blocked as i32,
            wait_kind: ProgramWaitKind::Permission as i32,
            ..Default::default()
        });
        assert_eq!(
            status(&run, false),
            ("App waiting for permission", StatusColor::Attention)
        );

        run.pending_requests = 1;
        run.last_badge = AgentBadge::NeedsInput as i32;
        assert_eq!(status(&run, false), ("Needs input", StatusColor::Attention));
    }

    #[test]
    fn live_prompt_observations_fill_unknown_status_until_stronger_evidence_arrives() {
        let mut run = available(AgentBadge::Unknown);
        run.collection = AgentCollection::Healthy as i32;
        assert_eq!(status(&run, false), ("Unknown", StatusColor::Muted));
        run.prompt_observation = PromptObservation::Submitted as i32;
        assert_eq!(
            status(&run, false),
            ("Working (inferred)", StatusColor::Working)
        );
        for observation in [
            PromptObservation::ModelRequested,
            PromptObservation::ModelAttemptFinished,
            PromptObservation::ToolExecuted,
        ] {
            run.prompt_observation = observation as i32;
            assert_eq!(status(&run, false), ("Working", StatusColor::Working));
        }
        run.prompt_observation = PromptObservation::Responded as i32;
        assert_eq!(status(&run, false), ("New response", StatusColor::Response));
        assert_eq!(status(&run, true), ("Cached", StatusColor::Muted));
        run.collection = AgentCollection::GapDetected as i32;
        assert_eq!(status(&run, false), ("Unknown", StatusColor::Muted));
        run.collection = AgentCollection::Healthy as i32;
        run.unverified_requests = 1;
        assert_eq!(
            status(&run, false),
            ("Check terminal · New response", StatusColor::Attention)
        );
        run.pending_requests = 1;
        run.last_badge = AgentBadge::NeedsInput as i32;
        assert_eq!(status(&run, false), ("Needs input", StatusColor::Attention));
    }

    #[test]
    fn only_observed_responses_use_the_completion_color() {
        for badge in [
            AgentBadge::Working,
            AgentBadge::NeedsInput,
            AgentBadge::ResponseObserved,
            AgentBadge::Ready,
            AgentBadge::Interrupted,
            AgentBadge::Error,
            AgentBadge::Ended,
            AgentBadge::Unknown,
            AgentBadge::Unspecified,
        ] {
            assert_eq!(
                status(&available(badge), false).1 == StatusColor::Response,
                badge == AgentBadge::ResponseObserved,
            );
        }
    }

    #[test]
    fn unavailable_observations_never_show_live_status_colors() {
        for badge in [
            AgentBadge::Working,
            AgentBadge::NeedsInput,
            AgentBadge::ResponseObserved,
        ] {
            let mut run = available(badge);
            assert_eq!(status(&run, true), ("Cached", StatusColor::Muted));
            for availability in [
                RunAvailability::Offline,
                RunAvailability::Historical,
                RunAvailability::CheckNeeded,
                RunAvailability::Unspecified,
            ] {
                run.availability = availability as i32;
                assert_eq!(status(&run, false).1, StatusColor::Muted);
            }
            run.availability = i32::MAX;
            assert_eq!(status(&run, false), ("Check needed", StatusColor::Muted));
        }
    }

    #[test]
    fn unverified_requests_override_an_observed_response() {
        let mut run = available(AgentBadge::ResponseObserved);
        run.unverified_requests = 1;
        assert_eq!(
            status(&run, false),
            ("Check terminal", StatusColor::Attention)
        );
        run.availability = RunAvailability::Offline as i32;
        assert_eq!(status(&run, false), ("Offline", StatusColor::Muted));
    }

    #[test]
    fn confirmed_work_is_visible_alongside_unverified_input_only_on_live_cards() {
        let mut run = available(AgentBadge::Unknown);
        run.collection = AgentCollection::Healthy as i32;
        run.unverified_requests = 1;
        run.prompt_observation = PromptObservation::ToolExecuted as i32;

        assert_eq!(
            status(&run, false),
            ("Check terminal · Working", StatusColor::Attention)
        );
        assert!(working_with_unverified_input(&run, false));
        assert!(!working_with_unverified_input(&run, true));
        assert_eq!(evidence_label(&run), "Tool execution observed");

        run.last_badge = AgentBadge::NeedsInput as i32;
        run.pending_requests = 1;
        assert_eq!(status(&run, false), ("Needs input", StatusColor::Attention));
        assert!(!working_with_unverified_input(&run, false));
    }

    #[test]
    fn unknown_provider_and_badge_have_neutral_fallbacks() {
        assert_eq!(status_icon(StatusColor::Muted), chrome::STATUS_IDLE);
        let mut run = available(AgentBadge::Unknown);
        run.last_badge = i32::MAX;
        assert_eq!(status(&run, false), ("Unknown", StatusColor::Muted));
    }

    #[test]
    fn provider_labels_and_status_icons_load_assets() {
        use corvid_protocol::wire::AgentProvider;
        use gpui::{AssetSource, SvgRenderer};

        for (raw, label) in [
            (AgentProvider::Claude as i32, "Claude"),
            (AgentProvider::Codex as i32, "Codex"),
            (AgentProvider::Antigravity as i32, "Antigravity"),
            (AgentProvider::Terminal as i32, "Agent"),
            (AgentProvider::Unspecified as i32, "Agent"),
            (99, "Agent"),
        ] {
            let mut run = available(AgentBadge::Ready);
            run.provider = raw;
            assert_eq!(provider(&run), label);
        }

        let mut terminal_with_app = available(AgentBadge::Working);
        terminal_with_app.provider = AgentProvider::Terminal as i32;
        terminal_with_app.program_status = Some(corvid_protocol::wire::ProgramStatus {
            app: "cargo".to_owned(),
            ..Default::default()
        });
        assert_eq!(provider(&terminal_with_app), "cargo");

        let mut terminal_with_title = available(AgentBadge::Ready);
        terminal_with_title.provider = AgentProvider::Terminal as i32;
        terminal_with_title.session_title = Some("build".to_owned());
        assert_eq!(provider(&terminal_with_title), "build");

        let renderer = SvgRenderer::new(Arc::new(chrome::DeckAssets));
        for (color, asset) in [
            (StatusColor::Working, chrome::STATUS_WORKING),
            (StatusColor::Attention, chrome::STATUS_ATTENTION),
            (StatusColor::Response, chrome::STATUS_RESPONSE),
            (StatusColor::Error, chrome::STATUS_ERROR),
            (StatusColor::Muted, chrome::STATUS_IDLE),
        ] {
            assert_eq!(status_icon(color), asset);
            let bytes = AssetSource::load(&chrome::DeckAssets, asset)
                .unwrap()
                .unwrap();
            let image = renderer
                .render_single_frame(bytes.as_ref(), 1.0)
                .expect("status SVG should rasterize");
            let size = image.size(0);
            assert!(i32::from(size.width) > 0 && i32::from(size.height) > 0);
        }
    }

    #[test]
    fn card_title_falls_back_to_untitled_for_missing_or_blank_titles() {
        let mut run = available(AgentBadge::Ready);
        assert_eq!(card_title(&run), "Untitled");
        run.session_title = Some("   ".into());
        assert_eq!(card_title(&run), "Untitled");
        run.session_title = Some("  Fix auth bug  ".into());
        assert_eq!(card_title(&run), "Fix auth bug");
    }

    #[test]
    fn marquee_ping_pongs_across_pause_and_travel_phases() {
        let overflow = 60.0;
        let duration = marquee_duration(overflow);
        assert!((duration.as_secs_f32() - 6.4).abs() < 1e-4);
        assert_eq!(marquee_offset(0.0, overflow), 0.0);
        assert_eq!(marquee_offset(0.1, overflow), 0.0);
        let mid_forward = marquee_offset(0.343_75, overflow);
        assert!((mid_forward - 30.0).abs() < 0.5);
        assert_eq!(marquee_offset(0.5, overflow), overflow);
        assert_eq!(marquee_offset(0.6, overflow), overflow);
        let mid_back = marquee_offset(0.843_75, overflow);
        assert!((mid_back - 30.0).abs() < 0.5);
        assert!(marquee_offset(1.0, overflow).abs() < 1e-4);
        assert_eq!(marquee_offset(0.5, 0.0), 0.0);
    }

    #[test]
    fn degraded_recovered_runs_show_recovered_status_unless_unverified() {
        let mut ready = available(AgentBadge::Ready);
        ready.collection = AgentCollection::Degraded as i32;
        ready.confidence = EvidenceConfidence::Inferred as i32;
        assert_eq!(status(&ready, false).0, "Ready");
        assert_eq!(evidence_label(&ready), "Collection degraded");

        let mut working = available(AgentBadge::Working);
        working.collection = AgentCollection::Degraded as i32;
        working.prompt_observation = PromptObservation::ModelRequested as i32;
        assert_eq!(status(&working, false).0, "Working");

        let mut responded = available(AgentBadge::ResponseObserved);
        responded.collection = AgentCollection::Degraded as i32;
        responded.prompt_observation = PromptObservation::Responded as i32;
        assert_eq!(status(&responded, false).0, "New response");

        let mut unverified = available(AgentBadge::Unknown);
        unverified.collection = AgentCollection::Degraded as i32;
        unverified.unverified_requests = 1;
        assert_eq!(status(&unverified, false).0, "Check terminal");
    }

    #[test]
    fn deck_status_transitions_cleanly_across_reconnect_degraded_and_healthy_updates() {
        let mut offline = available(AgentBadge::Working);
        offline.availability = RunAvailability::Offline as i32;
        assert_eq!(status(&offline, false).0, "Offline");

        let mut reconnected_degraded_working = available(AgentBadge::Working);
        reconnected_degraded_working.collection = AgentCollection::Degraded as i32;
        reconnected_degraded_working.confidence = EvidenceConfidence::Inferred as i32;
        assert_eq!(status(&reconnected_degraded_working, false).0, "Working");

        let mut reconnected_degraded_ready = available(AgentBadge::Ready);
        reconnected_degraded_ready.collection = AgentCollection::Degraded as i32;
        reconnected_degraded_ready.confidence = EvidenceConfidence::Inferred as i32;
        assert_eq!(status(&reconnected_degraded_ready, false).0, "Ready");

        let mut healthy_response = available(AgentBadge::ResponseObserved);
        healthy_response.collection = AgentCollection::Healthy as i32;
        healthy_response.confidence = EvidenceConfidence::Confirmed as i32;
        assert_eq!(status(&healthy_response, false).0, "New response");
    }
}
