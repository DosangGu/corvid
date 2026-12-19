use super::super::*;
use std::collections::HashSet;

impl WorkspaceView {
    pub(crate) fn ssh_destinations(&self) -> Vec<Destination> {
        let mut hosts = self.destinations(|destination| {
            matches!(destination, Destination::Ssh(_) | Destination::DirectSsh(_))
        });
        hosts.extend(self.hosts.iter().flatten().cloned().map(Destination::Ssh));
        sorted_destinations(hosts)
    }

    #[cfg(windows)]
    pub(crate) fn wsl_destinations(&self) -> Vec<Destination> {
        let mut hosts = self.destinations(|destination| {
            matches!(destination, Destination::Wsl(_) | Destination::DirectWsl(_))
        });
        hosts.extend(
            self.distributions
                .iter()
                .flatten()
                .cloned()
                .map(Destination::Wsl),
        );
        sorted_destinations(hosts)
    }

    fn destinations(&self, matches: impl Fn(&Destination) -> bool) -> HashSet<Destination> {
        self.windows
            .tracked_destinations()
            .into_iter()
            .chain(self.destination.iter().cloned())
            .chain(self.direct_sessions.keys().cloned())
            .filter(matches)
            .map(|destination| destination.with_daemon_mode(true))
            .collect()
    }

    pub(crate) fn connections_ui(
        &self,
        alias_input: gpui::Entity<crate::ui::text_input::TextInput>,
        cx: &mut Context<Self>,
    ) -> Div {
        let ui = self.session_ui();
        self.connections_panel(ui.as_ref(), alias_input, cx)
    }

    pub(in crate::workspace) fn connections_panel(
        &self,
        ui: Option<&Ui>,
        alias_input: gpui::Entity<crate::ui::text_input::TextInput>,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = cx
            .global::<crate::config::appearance::Appearance>()
            .palette();
        let changing = self.connecting(ui);
        div()
            .flex()
            .flex_col()
            .flex_1()
            .w_full()
            .min_h_0()
            .gap(ui_px(12.))
            .p(ui_px(14.))
            .bg(rgb(theme.panel))
            .child(
                div()
                    .text_color(rgb(theme.text))
                    .text_size(ui_px(19.))
                    .child("Connections"),
            )
            .child(
                div()
                    .text_size(ui_px(12.))
                    .text_color(rgb(theme.muted))
                    .child("Daemon connections. Use Direct in the workspace picker for terminal-only mode."),
            )
            .child(
                div()
                    .id("connection-tree")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .gap(ui_px(12.))
                    .overflow_y_scroll()
                    .child(self.connection_branch(&Destination::Local, ui, changing, cx))
                    .when(cfg!(windows), |tree| {
                        #[cfg(windows)]
                        let tree = tree.child(self.wsl_list(ui, changing, cx));
                        tree
                    })
                    .child(self.host_list(ui, changing, cx)),
            )
            .when_some(self.error.clone(), |panel, error| {
                panel.child(
                    div()
                        .text_size(ui_px(13.))
                        .text_color(rgb(theme.muted))
                        .child(error),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_none()
                    .gap(ui_px(8.))
                    .items_center()
                    .child(div().flex_1().min_w_0().child(alias_input.clone()))
                    .child(
                        button(
                            "connect",
                            if changing { "Connecting…" } else { "Connect" },
                            true,
                            theme,
                        )
                        .on_click(cx.listener(move |view, _, _, cx| {
                            let alias = alias_input.read(cx).text().to_owned();
                            let terminal = view.terminal_window;
                            cx.defer(move |cx| {
                                let _ = terminal.update(cx, |ws, window, cx| {
                                    ws.connect_host(alias, window, cx);
                                });
                            });
                        })),
                    ),
            )
    }

    fn host_list(&self, ui: Option<&Ui>, changing: bool, cx: &mut Context<Self>) -> Div {
        let theme = cx
            .global::<crate::config::appearance::Appearance>()
            .palette();
        let hosts = self.ssh_destinations();
        let note = if self.host_scan.is_some() {
            Some("Reading SSH configuration…")
        } else {
            match &self.hosts {
                Err(_) => Some("Could not read the SSH configuration. Enter an alias below."),
                Ok(_) if hosts.is_empty() => Some("No SSH hosts found. Enter an alias below."),
                Ok(_) => None,
            }
        };
        div()
            .flex()
            .flex_col()
            .flex_none()
            .gap(ui_px(5.))
            .w_full()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(ui_px(14.))
                            .text_color(rgb(theme.text))
                            .child("SSH Hosts"),
                    )
                    .child(
                        button("refresh-ssh-hosts", "Refresh", false, theme)
                            .on_click(cx.listener(|view, _, _, cx| view.refresh_hosts(cx))),
                    ),
            )
            .when_some(note, |list, message| {
                list.child(
                    div()
                        .p(ui_px(10.))
                        .rounded_md()
                        .bg(rgb(theme.panel))
                        .text_size(ui_px(13.))
                        .text_color(rgb(theme.muted))
                        .child(message),
                )
            })
            .children(
                hosts
                    .iter()
                    .map(|host| self.connection_branch(host, ui, changing, cx)),
            )
    }

    #[cfg(windows)]
    fn wsl_list(&self, ui: Option<&Ui>, changing: bool, cx: &mut Context<Self>) -> Div {
        let theme = cx
            .global::<crate::config::appearance::Appearance>()
            .palette();
        let distributions = self.wsl_destinations();
        let note = if self.wsl_scan.is_some() {
            Some("Reading WSL distributions…".to_owned())
        } else {
            match &self.distributions {
                Err(error) => Some(crate::error_format::format_desktop_error(error)),
                Ok(_) if distributions.is_empty() => {
                    Some("No WSL distributions installed.".to_owned())
                }
                Ok(_) => None,
            }
        };
        div()
            .flex()
            .flex_col()
            .flex_none()
            .gap(ui_px(5.))
            .w_full()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(ui_px(14.))
                            .text_color(rgb(theme.text))
                            .child("WSL"),
                    )
                    .child(
                        button("refresh-wsl", "Refresh", false, theme)
                            .on_click(cx.listener(|view, _, _, cx| view.refresh_wsl(cx))),
                    ),
            )
            .when_some(note, |list, message| {
                list.child(
                    div()
                        .p(ui_px(10.))
                        .text_size(ui_px(13.))
                        .text_color(rgb(theme.muted))
                        .child(message),
                )
            })
            .children(
                distributions
                    .iter()
                    .map(|host| self.connection_branch(host, ui, changing, cx)),
            )
    }

    fn connection_branch(
        &self,
        destination: &Destination,
        ui: Option<&Ui>,
        changing: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let theme = cx
            .global::<crate::config::appearance::Appearance>()
            .palette();
        let (id, label) = match destination {
            Destination::Local => ("local-terminal".to_owned(), "Local Terminal".to_owned()),
            Destination::DirectLocal => (
                "direct-local-terminal".to_owned(),
                "Local Terminal (Direct)".to_owned(),
            ),
            Destination::Ssh(alias) => {
                (format!("ssh-{}", alias.as_str()), alias.as_str().to_owned())
            }
            Destination::DirectSsh(alias) => (
                format!("direct-ssh-{}", alias.as_str()),
                format!("{} (Direct)", alias.as_str()),
            ),
            #[cfg(windows)]
            Destination::Wsl(distribution) => (
                format!("wsl-{}", distribution.as_str()),
                distribution.as_str().to_owned(),
            ),
            #[cfg(windows)]
            Destination::DirectWsl(distribution) => (
                format!("direct-wsl-{}", distribution.as_str()),
                format!("{} (Direct)", distribution.as_str()),
            ),
        };
        let current = ui.filter(|_| self.destination.as_ref() == Some(destination));
        let connected = current.is_some_and(|ui| ui.connected);
        let known = self.windows.tracked_host(destination);
        let status = if connected {
            "Connected"
        } else if current.is_some_and(|ui| ui.changing) {
            "Connecting…"
        } else if known.as_ref().is_some_and(|known| known.live) {
            "Live · detached"
        } else if known.is_some() {
            "Cached · reconnect ›"
        } else {
            "Connect daemon ›"
        };
        let connection = destination.clone();
        div()
            .id(SharedString::from(id))
            .flex()
            .flex_col()
            .flex_none()
            .gap(ui_px(4.))
            .child(
                div()
                    .id("open-connection")
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(ui_px(8.))
                    .px(ui_px(10.))
                    .py(ui_px(8.))
                    .rounded_md()
                    .bg(rgb(if connected {
                        theme.active_surface
                    } else {
                        theme.background
                    }))
                    .text_color(rgb(theme.text))
                    .text_size(ui_px(13.))
                    .child(div().flex_1().min_w_0().truncate().child(label))
                    .when_some(
                        known
                            .as_ref()
                            .filter(|known| known.live)
                            .and_then(|known| known.inventory.as_ref()),
                        |row, inventory| {
                            let terminals = inventory.terminals.len();
                            row.when(terminals > 0, |row| {
                                row.child(
                                    div()
                                        .flex_none()
                                        .text_xs()
                                        .text_color(rgb(theme.muted))
                                        .child(format!(
                                            "{terminals} {}",
                                            if terminals == 1 {
                                                "terminal"
                                            } else {
                                                "terminals"
                                            }
                                        )),
                                )
                            })
                        },
                    )
                    .when_some(
                        current
                            .filter(|ui| ui.connected && !ui.changing && !ui.direct_mode)
                            .and_then(|ui| ui.daemon_upgrade_available.as_ref()),
                        |row, (running, target)| {
                            row.child(
                                button(
                                    "upgrade-daemon",
                                    format!("Upgrade v{running} → v{target}"),
                                    false,
                                    theme,
                                )
                                .on_click(cx.listener(
                                    |view, _, _, cx| {
                                        cx.stop_propagation();
                                        let terminal = view.terminal_window;
                                        cx.defer(move |cx| {
                                            let _ = terminal.update(cx, |ws, window, cx| {
                                                ws.dismiss_overlay(window, cx);
                                                if let Some(session) = &ws.session {
                                                    session.upgrade_daemon();
                                                }
                                            });
                                        });
                                    },
                                )),
                            )
                        },
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(ui_px(12.))
                            .text_color(rgb(if connected { theme.text } else { theme.muted }))
                            .child(status),
                    )
                    .when(!changing, |row| {
                        row.cursor_pointer()
                            .hover(move |style| style.bg(rgb(theme.active_surface)))
                            .on_click(cx.listener(move |view, _, _, cx| {
                                let terminal = view.terminal_window;
                                let connection = connection.clone();
                                cx.defer(move |cx| {
                                    let _ = terminal.update(cx, |ws, window, cx| {
                                        ws.connect_daemon(connection, window, cx);
                                    });
                                });
                            }))
                    }),
            )
    }
}

fn sorted_destinations(destinations: HashSet<Destination>) -> Vec<Destination> {
    let mut destinations: Vec<_> = destinations.into_iter().collect();
    destinations.sort_unstable_by(|left, right| left.label().cmp(right.label()));
    destinations
}
