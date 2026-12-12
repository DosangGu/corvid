use super::*;

impl DeckView {
    pub(super) fn board(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let width = f32::from(window.viewport_size().width) - 32.;
        let columns = ((width + 12.) / 164.).floor().clamp(1., 6.) as usize;
        let edge = ((width - 12. * (columns - 1) as f32) / columns as f32).clamp(100., 212.);
        row()
            .w_full()
            .flex_wrap()
            .justify_center()
            .gap(px(12.))
            .children(
                self.mini_tiles()
                    .iter()
                    .enumerate()
                    .map(|(index, tile)| self.tile_card(*tile, index, edge, window, cx)),
            )
    }

    pub(super) fn overflow(&self, window: &Window, cx: &mut Context<Self>) -> Div {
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
            row().w_full().flex_wrap().justify_center().children(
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

    pub(super) fn hosts(&mut self, cx: &mut Context<Self>) -> Div {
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
            for (snapshot, run) in host
                .runs()
                .take(crate::runtime::catalog::HOST_PREVIEW_LIMIT)
            {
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
                .saturating_sub(crate::runtime::catalog::HOST_PREVIEW_LIMIT);
            if omitted > 0 {
                entry = entry.child(colors.muted(format!("{omitted} additional runs in the Deck")));
            }
            content = content.child(entry);
        }
        content
    }

    pub(super) fn notifications(&self, cx: &mut Context<Self>) -> Div {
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

    pub(super) fn history(&self) -> Div {
        let colors = self.colors;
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
        let empty = ended_entries.is_empty();
        column()
            .children(ended_entries.into_iter().map(|label| colors.muted(label)))
            .when(empty, |view| {
                view.child(colors.muted("No runs removed from the Deck yet."))
            })
    }
}
