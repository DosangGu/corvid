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
        if tiles.is_empty() {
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
                        .map_or_else(|| "unknown".into(), |key| short_id(&key.terminal_id)),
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
}
