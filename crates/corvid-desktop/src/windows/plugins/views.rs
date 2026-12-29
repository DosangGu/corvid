use std::collections::{HashMap, HashSet};

use corvid_extension_host::{
    CatalogPluginEntry, PluginOrigin, PluginTrust, classify_github_owner, current_plugin_target,
    is_first_party_registry_url, parse_github_repo,
};
use gpui::prelude::FluentBuilder;
use gpui::{
    Context, Div, InteractiveElement, ParentElement, Stateful, StatefulInteractiveElement, Styled,
    Window, div, px, rgb,
};

use super::actions::{format_scope, sanitize_display};
use super::{PluginPage, PluginTargetHost, PluginsView};
use crate::config::appearance::{Appearance, ui_px};
use crate::ui::widgets::{button, notice_banner, pill_badge};

impl PluginsView {
    pub(super) fn plugins_ui(&self, window: &Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = cx.global::<Appearance>().palette();
        let targets = self.available_plugin_targets(cx);
        let installed_count = self.state.installed.len();
        let pages = [
            (
                PluginPage::Installed,
                format!("Installed ({installed_count})"),
            ),
            (PluginPage::Browse, "Browse".to_owned()),
        ];
        let content = match self.state.page {
            PluginPage::Installed => self.plugins_installed_panel(cx),
            PluginPage::Browse => self.plugins_browse_panel(window, cx),
        };

        let root = div()
            .id("plugins-window")
            .font(crate::config::desktop_font::with_symbols(".SystemUIFont"))
            .track_focus(&self.focus)
            .tab_group()
            .capture_key_down(cx.listener(Self::plugins_key_down));
        #[cfg(target_os = "macos")]
        let root = crate::platform::macos::attach_window_actions(root, self.windows.clone());
        root.flex()
            .size_full()
            .bg(rgb(theme.background))
            .text_color(rgb(theme.text))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_none()
                    .w(ui_px(196.))
                    .p(ui_px(12.))
                    .gap(ui_px(10.))
                    .bg(rgb(theme.panel))
                    .border_r_1()
                    .border_color(rgb(theme.border))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(ui_px(4.))
                            .children(pages.into_iter().map(|(page, label)| {
                                let tab_id = match page {
                                    PluginPage::Installed => "plugin-tab-installed",
                                    PluginPage::Browse => "plugin-tab-browse",
                                };
                                button(tab_id, label, self.state.page == page, theme).on_click(
                                    cx.listener(move |view, _, window, cx| {
                                        view.state.page = page;
                                        window.focus(&view.focus, cx);
                                        cx.notify();
                                    }),
                                )
                            })),
                    )
                    .child(div().h(px(1.)).bg(rgb(theme.border)))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .px(ui_px(4.))
                            .child(
                                div()
                                    .text_size(ui_px(11.))
                                    .text_color(rgb(theme.muted))
                                    .child("TARGET HOST"),
                            )
                            .child(button("refresh-plugin-hosts", "↻", false, theme).on_click(
                                cx.listener(|view, _, _, cx| {
                                    view.refresh_hosts(cx);
                                    #[cfg(windows)]
                                    view.refresh_wsl(cx);
                                    view.refresh_installed_plugins(true, cx);
                                }),
                            )),
                    )
                    .child(
                        div()
                            .id("plugin-host-list")
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .gap(ui_px(4.))
                            .children(targets.into_iter().map(|target| {
                                let selected = self.state.target == target;
                                let label = target.label();
                                let id = format!("plugin-host-{}", target.id_suffix());
                                div()
                                    .id(id)
                                    .focusable()
                                    .tab_index(0)
                                    .px(ui_px(10.))
                                    .py(ui_px(6.))
                                    .rounded_md()
                                    .truncate()
                                    .bg(rgb(if selected {
                                        theme.active_surface
                                    } else {
                                        theme.panel
                                    }))
                                    .text_color(rgb(if selected {
                                        theme.text
                                    } else {
                                        theme.muted
                                    }))
                                    .text_size(ui_px(13.))
                                    .cursor_pointer()
                                    .hover(|style| {
                                        style
                                            .bg(rgb(theme.active_surface))
                                            .text_color(rgb(theme.text))
                                    })
                                    .child(label)
                                    .on_click(cx.listener(move |view, _, _, cx| {
                                        view.select_plugin_target(target.clone(), cx);
                                    }))
                            })),
                    ),
            )
            .child(
                div()
                    .id("plugins-body")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p(ui_px(24.))
                    .gap(ui_px(16.))
                    .when_some(self.state.status_message.clone(), |body, msg| {
                        body.child(notice_banner(msg, theme.panel, theme.accent, theme.text))
                    })
                    .child(content),
            )
    }

    fn plugins_installed_panel(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.global::<Appearance>().palette();
        let ui = self
            .live_origin()
            .and_then(|o| o.view.upgrade())
            .and_then(|v| v.read(cx).session_ui());
        let local_connected = self.state.target == PluginTargetHost::Local
            && ui
                .as_ref()
                .is_some_and(|ui| ui.connected && !ui.direct_mode);
        let target_triple = match &self.state.target {
            PluginTargetHost::Local => current_plugin_target().ok().map(str::to_owned),
            _ => self
                .state
                .remote_info
                .as_ref()
                .map(|(_, _, triple)| triple.clone()),
        };

        let subtitle = match target_triple {
            Some(triple) => format!("{} · {}", self.state.target.label(), triple),
            None => self.state.target.label(),
        };

        let mut panel = div().flex().flex_col().gap(ui_px(12.)).child(
            div()
                .flex()
                .items_baseline()
                .justify_between()
                .gap(ui_px(12.))
                .child(div().text_size(ui_px(20.)).child("Installed"))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(ui_px(8.))
                        .child(
                            div()
                                .text_size(ui_px(12.))
                                .text_color(rgb(theme.muted))
                                .child(subtitle),
                        )
                        .when(self.state.target.to_remote_host().is_none(), |row| {
                            let label = if self.state.updates_checking {
                                "Checking…"
                            } else {
                                "Check for Updates"
                            };
                            row.child(
                                button("check-plugin-updates", label, false, theme).on_click(
                                    cx.listener(|view, _, _, cx| view.check_for_updates(cx)),
                                ),
                            )
                        }),
                ),
        );

        if self.state.installed_loading {
            return panel.child(
                div()
                    .text_size(ui_px(13.))
                    .text_color(rgb(theme.muted))
                    .child("Loading installed plugins…"),
            );
        }

        if let Some(error) = &self.state.installed_error {
            panel = panel.child(notice_banner(
                error.clone(),
                theme.panel,
                theme.attention,
                theme.text,
            ));
        }

        if self.state.installed.is_empty() {
            let install_label = if self.state.busy {
                "Installing…"
            } else {
                "Install Recommended Plugins"
            };
            return panel.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(ui_px(10.))
                    .p(ui_px(16.))
                    .rounded(px(8.))
                    .bg(rgb(theme.panel))
                    .border_1()
                    .border_color(rgb(theme.border))
                    .child(
                        div()
                            .text_size(ui_px(14.))
                            .child("Official Corvid plugins are now installed separately"),
                    )
                    .child(
                        div()
                            .text_size(ui_px(13.))
                            .text_color(rgb(theme.muted))
                            .child(
                                "AI Agents, Agent Deck, Code Guide, and Code Reader are no longer bundled with Corvid. Install the recommended official plugins with one click, or browse the catalog to pick individual plugins or third-party repositories.",
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(ui_px(8.))
                            .child(
                                button(
                                    "onboarding-install-recommended",
                                    install_label,
                                    true,
                                    theme,
                                )
                                .on_click(cx.listener(|view, _, window, cx| {
                                    view.install_recommended_plugins(window, cx);
                                })),
                            )
                            .child(
                                button("onboarding-open-browse", "Browse Catalog", false, theme)
                                    .on_click(cx.listener(|view, _, window, cx| {
                                        view.state.page = PluginPage::Browse;
                                        window.focus(&view.focus, cx);
                                        cx.notify();
                                    })),
                            ),
                    ),
            );
        }

        let open_actions: HashMap<String, (String, String)> = self
            .windows
            .plugin_snapshot()
            .registry
            .settings_entries()
            .iter()
            .map(|e| {
                (
                    e.plugin_id.clone(),
                    (e.open_label.clone(), e.action_id.clone()),
                )
            })
            .collect();

        panel.children(self.state.installed.iter().map(|record| {
            let plugin_id = record.id.clone();
            let plugin_name = sanitize_display(&record.name);
            let plugin_version = sanitize_display(&record.version);
            let plugin_publisher = sanitize_display(&record.publisher);
            let enabled = record.enabled;
            let open_entry = open_actions.get(&record.id).cloned();
            let has_open = local_connected && enabled && open_entry.is_some();
            let has_user_actions = record.trust == PluginTrust::User;
            let expanded = self.state.expanded_plugins.contains(&record.id);

            let badge_text = if record.trust == PluginTrust::Bundled {
                Some("Built-in")
            } else if !enabled {
                Some("Disabled")
            } else {
                None
            };

            let scope_label = format_scope(&record.scope);
            let perms = if record.permissions.is_empty() {
                "none".to_owned()
            } else {
                record
                    .permissions
                    .iter()
                    .map(|p| p.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            };

            let mut card = div()
                .flex()
                .flex_col()
                .gap(ui_px(8.))
                .p(ui_px(14.))
                .rounded(px(8.))
                .bg(rgb(theme.panel))
                .border_1()
                .border_color(rgb(theme.border))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(ui_px(12.))
                        .child(
                            div()
                                .flex()
                                .items_baseline()
                                .gap(ui_px(8.))
                                .min_w_0()
                                .child(div().text_size(ui_px(14.)).child(plugin_name.clone()))
                                .child(
                                    div()
                                        .text_size(ui_px(12.))
                                        .text_color(rgb(theme.muted))
                                        .child(format!("v{plugin_version}")),
                                )
                                .when_some(badge_text, |row, label| {
                                    row.child(pill_badge(
                                        label,
                                        theme.active_surface,
                                        theme.muted,
                                    ))
                                }),
                        )
                        .when(has_open || has_user_actions, |row| {
                            row.child(
                                div()
                                    .flex()
                                    .flex_none()
                                    .items_center()
                                    .gap(ui_px(6.))
                                    .when(has_open, |actions| {
                                        if let Some((open_label, action_id)) = open_entry {
                                            let open_id = plugin_id.clone();
                                            actions.child(
                                                button(
                                                    format!("open-plugin-{open_id}"),
                                                    sanitize_display(&open_label),
                                                    true,
                                                    theme,
                                                )
                                                .on_click(cx.listener(move |view, _, window, cx| {
                                                    view.invoke_plugin_action(
                                                        &open_id,
                                                        &action_id,
                                                        corvid_extension_host::ActionOrigin::Settings,
                                                        window,
                                                        cx,
                                                    );
                                                })),
                                            )
                                        } else {
                                            actions
                                        }
                                    })
                                .when(has_user_actions, |actions| {
                                    let toggle_id = plugin_id.clone();
                                    let remove_id = plugin_id.clone();
                                    let remove_name = plugin_name.clone();
                                    let update_opt = self.state.updates.get(&plugin_id).cloned();
                                    actions
                                        .when_some(update_opt, |actions, update| {
                                            let update_id = plugin_id.clone();
                                            let next_ver = sanitize_display(&update.next_version);
                                            actions.child(
                                                button(
                                                    format!("update-plugin-{update_id}"),
                                                    format!("Update v{next_ver}"),
                                                    true,
                                                    theme,
                                                )
                                                .on_click(cx.listener(move |view, _, window, cx| {
                                                    view.apply_plugin_update(
                                                        update.clone(),
                                                        window,
                                                        cx,
                                                    );
                                                })),
                                            )
                                        })
                                        .child(
                                            button(
                                                format!("toggle-plugin-{toggle_id}"),
                                                if enabled { "Disable" } else { "Enable" },
                                                false,
                                                theme,
                                            )
                                            .on_click(cx.listener(move |view, _, window, cx| {
                                                view.toggle_plugin_enabled(
                                                    toggle_id.clone(),
                                                    !enabled,
                                                    window,
                                                    cx,
                                                );
                                            })),
                                        )
                                        .child(
                                            button(
                                                format!("remove-plugin-{remove_id}"),
                                                "Remove",
                                                false,
                                                theme,
                                            )
                                            .on_click(cx.listener(move |view, _, window, cx| {
                                                view.confirm_remove_plugin(
                                                    remove_id.clone(),
                                                    remove_name.clone(),
                                                    window,
                                                    cx,
                                                );
                                            })),
                                        )
                                }),
                            )
                        }),
                );

            if let Some(desc) = &record.description {
                card = card.child(
                    div()
                        .text_size(ui_px(13.))
                        .text_color(rgb(theme.muted))
                        .child(sanitize_display(desc)),
                );
            }

            let details_id = plugin_id.clone();
            card = card.child(
                div()
                    .id(format!("details-toggle-{plugin_id}"))
                    .text_size(ui_px(12.))
                    .text_color(rgb(theme.muted))
                    .cursor_pointer()
                    .hover(|style| style.text_color(rgb(theme.text)))
                    .child(if expanded {
                        "Hide details ▾"
                    } else {
                        "Details ▸"
                    })
                    .on_click(cx.listener(move |view, _, _, cx| {
                        if !view.state.expanded_plugins.remove(&details_id) {
                            view.state.expanded_plugins.insert(details_id.clone());
                        }
                        cx.notify();
                    })),
            );

            if expanded {
                let mut detail_col = div()
                    .flex()
                    .flex_col()
                    .gap(ui_px(4.))
                    .pt(ui_px(4.))
                    .border_t_1()
                    .border_color(rgb(theme.border))
                    .text_size(ui_px(12.))
                    .text_color(rgb(theme.muted))
                    .child(format!(
                        "ID: {} · Publisher: {} · Scope: {}",
                        record.id, plugin_publisher, scope_label
                    ))
                    .child(format!("Permissions: {perms}"));
                if !record.provides.is_empty() {
                    let provides: Vec<String> =
                        record.provides.iter().map(|s| sanitize_display(s)).collect();
                    detail_col = detail_col.child(format!("Provides: {}", provides.join(", ")));
                }
                if !record.requires.is_empty() {
                    let requires: Vec<String> =
                        record.requires.iter().map(|s| sanitize_display(s)).collect();
                    detail_col = detail_col.child(format!("Requires: {}", requires.join(", ")));
                }
                card = card.child(detail_col);
            }

            card
        }))
    }

    fn plugins_browse_panel(&self, _window: &Window, cx: &mut Context<Self>) -> Div {
        let theme = cx.global::<Appearance>().palette();
        let raw_query = self.search_input.read(cx).text().trim().to_owned();
        let raw_query = raw_query.as_str();
        let parsed_repo = parse_github_repo(raw_query).ok();
        let has_parsed_repo = parsed_repo.is_some();
        let query_lower = raw_query.to_ascii_lowercase();
        let installed_versions: HashMap<&str, &str> = self
            .state
            .installed
            .iter()
            .map(|r| (r.id.as_str(), r.version.as_str()))
            .collect();

        let primary_label = if self.state.busy {
            "Installing…"
        } else if self.state.github_searching {
            "Searching…"
        } else if has_parsed_repo {
            "Install"
        } else {
            "Search"
        };

        let mut panel = div()
            .flex()
            .flex_col()
            .gap(ui_px(14.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_size(ui_px(20.)).child("Browse"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(ui_px(8.))
                            .child(
                                button(
                                    "install-recommended-plugins",
                                    "Install Recommended",
                                    false,
                                    theme,
                                )
                                .on_click(cx.listener(
                                    |view, _, window, cx| {
                                        view.install_recommended_plugins(window, cx);
                                    },
                                )),
                            )
                            .child(
                                button("refresh-plugin-catalog", "Refresh", false, theme).on_click(
                                    cx.listener(|view, _, _, cx| view.refresh_plugin_catalog(cx)),
                                ),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(ui_px(8.))
                    .child(div().flex_1().min_w_0().child(self.search_input.clone()))
                    .child(
                        button("browse-submit", primary_label, true, theme).on_click(cx.listener(
                            |view, _, window, cx| {
                                view.submit_browse_input(window, cx);
                            },
                        )),
                    ),
            );

        if let Some(error) = self
            .state
            .catalog_error
            .as_ref()
            .or(self.state.github_search_error.as_ref())
        {
            panel = panel.child(notice_banner(
                error.clone(),
                theme.panel,
                theme.attention,
                theme.text,
            ));
        }

        if let Some(parsed) = parsed_repo {
            let origin = classify_github_owner(&parsed.owner);
            let slug = parsed.slug();
            let install_target = raw_query.to_owned();
            let tag_note = parsed
                .tag
                .as_ref()
                .map_or_else(|| "latest release".to_owned(), |t| format!("tag {t}"));
            panel = panel.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(ui_px(12.))
                    .p(ui_px(14.))
                    .rounded(px(8.))
                    .bg(rgb(theme.panel))
                    .border_1()
                    .border_color(rgb(theme.accent))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(ui_px(4.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(ui_px(8.))
                                    .child(div().text_size(ui_px(14.)).child(slug))
                                    .child(pill_badge(
                                        origin.label(),
                                        theme.active_surface,
                                        theme.muted,
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(ui_px(12.))
                                    .text_color(rgb(theme.muted))
                                    .child(format!(
                                        "Direct GitHub Release install ({tag_note}) · SHA-256 verified"
                                    )),
                            ),
                    )
                    .child(
                        button("install-parsed-repo", "Install", true, theme).on_click(
                            cx.listener(move |view, _, window, cx| {
                                view.install_plugin_from_repo(
                                    install_target.clone(),
                                    window,
                                    cx,
                                );
                            }),
                        ),
                    ),
            );
        }

        if self.state.catalog_loading || self.state.github_searching {
            return panel.child(
                div()
                    .text_size(ui_px(13.))
                    .text_color(rgb(theme.muted))
                    .child("Searching plugins…"),
            );
        }

        let mut combined: Vec<(Option<String>, PluginOrigin, &CatalogPluginEntry)> = Vec::new();
        let mut seen_ids: HashSet<String> = HashSet::new();
        for (reg_url, index) in &self.state.catalogs {
            let origin = if is_first_party_registry_url(reg_url) {
                PluginOrigin::FirstParty
            } else {
                PluginOrigin::External
            };
            for entry in &index.plugins {
                if seen_ids.insert(entry.id.to_ascii_lowercase()) {
                    combined.push((Some(reg_url.clone()), origin, entry));
                }
            }
        }
        for entry in &self.state.github_results {
            if seen_ids.insert(entry.id.to_ascii_lowercase()) {
                let origin = classify_github_owner(&entry.publisher);
                combined.push((None, origin, entry));
            }
        }

        let filtered: Vec<(Option<String>, PluginOrigin, &CatalogPluginEntry)> = combined
            .into_iter()
            .filter(|(_, _, entry)| {
                query_lower.is_empty()
                    || entry.name.to_ascii_lowercase().contains(&query_lower)
                    || entry.id.to_ascii_lowercase().contains(&query_lower)
                    || entry
                        .description
                        .to_ascii_lowercase()
                        .contains(&query_lower)
                    || entry.repo.to_ascii_lowercase().contains(&query_lower)
            })
            .collect();

        if filtered.is_empty() && !has_parsed_repo {
            let empty_hint = if query_lower.is_empty() {
                "No catalog plugins loaded. Paste an owner/repo GitHub URL above, or click \"Search\" to find repositories tagged corvid-plugin."
            } else {
                "No catalog matches. Click \"Search\" to search GitHub repositories tagged corvid-plugin, or paste an owner/repo GitHub URL."
            };
            return panel.child(
                div()
                    .text_size(ui_px(13.))
                    .text_color(rgb(theme.muted))
                    .child(empty_hint),
            );
        }

        panel.children(filtered.into_iter().map(|(reg_url, origin, entry)| {
            let repo = entry.repo.clone();
            let entry_id = entry.id.clone();
            let entry_name = sanitize_display(&entry.name);
            let entry_sub = if entry.repo.is_empty() {
                sanitize_display(&entry.id)
            } else {
                sanitize_display(&entry.repo)
            };
            let entry_desc = sanitize_display(&entry.description);
            let scope_label = format_scope(&entry.scope);
            let installed_ver = installed_versions.get(entry.id.as_str()).copied();
            let latest_ver = entry
                .releases
                .first()
                .map(|r| r.version.as_str())
                .or(entry.latest_version.as_deref());
            let action_label = match (installed_ver, latest_ver) {
                (Some(cur), Some(latest)) if cur != latest => {
                    format!("Update ({})", sanitize_display(latest))
                }
                (Some(cur), _) => format!("Reinstall ({})", sanitize_display(cur)),
                (None, _) => "Install".to_owned(),
            };

            div()
                .flex()
                .flex_col()
                .gap(ui_px(8.))
                .p(ui_px(14.))
                .rounded(px(8.))
                .bg(rgb(theme.panel))
                .border_1()
                .border_color(rgb(theme.border))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(ui_px(12.))
                        .child(
                            div()
                                .flex()
                                .items_baseline()
                                .gap(ui_px(8.))
                                .min_w_0()
                                .child(div().text_size(ui_px(14.)).child(entry_name))
                                .child(pill_badge(
                                    origin.label(),
                                    theme.active_surface,
                                    theme.muted,
                                ))
                                .child(
                                    div()
                                        .text_size(ui_px(12.))
                                        .text_color(rgb(theme.muted))
                                        .child(format!("{entry_sub} · {scope_label}")),
                                ),
                        )
                        .child(
                            button(
                                format!("install-catalog-{}", entry.id),
                                action_label,
                                true,
                                theme,
                            )
                            .on_click(cx.listener(
                                move |view, _, window, cx| {
                                    if let Some(url) = reg_url.clone() {
                                        view.install_catalog_plugin(
                                            url,
                                            entry_id.clone(),
                                            window,
                                            cx,
                                        );
                                    } else {
                                        view.install_plugin_from_repo(repo.clone(), window, cx);
                                    }
                                },
                            )),
                        ),
                )
                .child(
                    div()
                        .text_size(ui_px(13.))
                        .text_color(rgb(theme.muted))
                        .child(entry_desc),
                )
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use corvid_extension_host::{
        PluginInstallSource, PluginManifest, PluginOrigin, PluginPermission, PluginScope,
        PreparedPluginPackage,
    };

    use super::super::PluginTargetHost;
    use super::super::actions::{format_install_confirmation, format_scope};

    #[test]
    fn format_scope_renders_expected_labels() {
        assert_eq!(format_scope(&BTreeSet::new()), "Local / Remote");
        assert_eq!(format_scope(&BTreeSet::from([PluginScope::Local])), "Local");
        assert_eq!(
            format_scope(&BTreeSet::from([PluginScope::Local, PluginScope::Remote])),
            "Local / Remote"
        );
    }

    #[test]
    fn format_install_confirmation_includes_host_sha_and_permissions() {
        let manifest: PluginManifest = serde_json::from_str(
            r#"{
                "schema_version": 1,
                "id": "community.sample",
                "name": "Sample",
                "version": "1.0.0",
                "publisher": "community",
                "trust": "user",
                "kind": ["background-service"],
                "scope": ["remote"],
                "min_corvid_version": "0.14.0",
                "entrypoint": { "unix": "sample" },
                "permissions": ["read.terminals", "ui.commands"]
            }"#,
        )
        .unwrap();
        let pkg = PreparedPluginPackage {
            repo: "DosangGu/sample".into(),
            tag_name: "v1.0.0".into(),
            asset_name: "sample.tar.gz".into(),
            sha256: "a".repeat(64),
            archive_bytes: Vec::new(),
            manifest,
            origin: PluginOrigin::FirstParty,
            source: PluginInstallSource::GitHubRepo {
                repo: "DosangGu/sample".into(),
                installed_version: "1.0.0".into(),
                installed_tag: Some("v1.0.0".into()),
            },
        };
        assert_eq!(pkg.manifest.permissions.len(), 2);
        let text = format_install_confirmation(&pkg, &PluginTargetHost::Local);
        assert!(text.contains("Target host: Local"));
        assert!(text.contains("DosangGu/sample (v1.0.0)"));
        assert!(text.contains("read.terminals, ui.commands"));
        assert!(text.contains(&"a".repeat(64)));
        let _ = PluginPermission::ReadTerminals;
    }

    #[test]
    fn format_install_confirmation_strips_bidi_and_control_chars() {
        let manifest: PluginManifest = serde_json::from_str(
            r#"{
                "schema_version": 1,
                "id": "community.sample",
                "name": "Sample\u202e\nPlugin",
                "version": "1.0.0",
                "publisher": "community",
                "trust": "user",
                "kind": ["background-service"],
                "scope": ["remote"],
                "min_corvid_version": "0.14.0",
                "entrypoint": { "unix": "sample" },
                "permissions": ["read.terminals"]
            }"#,
        )
        .unwrap();
        let pkg = PreparedPluginPackage {
            repo: "DosangGu/sam\u{202e}ple".into(),
            tag_name: "v1.0.0\x1b[31m".into(),
            asset_name: "sample.tar.gz".into(),
            sha256: "b".repeat(64),
            archive_bytes: Vec::new(),
            manifest,
            origin: PluginOrigin::External,
            source: PluginInstallSource::Local,
        };
        let text = format_install_confirmation(&pkg, &PluginTargetHost::Local);
        assert!(!text.contains('\u{202e}'));
        assert!(!text.contains('\x1b'));
        assert!(text.contains("DosangGu/sample"));
    }
}
