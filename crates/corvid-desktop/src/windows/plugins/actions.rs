use std::collections::BTreeSet;

use anyhow::Context as _;
use corvid_extension_host::{
    AGENT_DECK_PLUGIN_ID, AI_AGENTS_PLUGIN_ID, PluginInventoryRecord, PluginScope,
    PluginStoreState, PreparedPluginPackage, builtin_agent_deck_manifest,
    builtin_ai_agents_manifest, current_plugin_target, default_plugin_dirs,
    download_and_verify_release, enabled_dependents_of, ensure_first_party_github_repo,
    fetch_registry, install_verified_archive, list_installed_plugins, parse_github_repo,
    primary_user_plugins_dir, search_github_plugins, uninstall_plugin,
};
use gpui::{Context, PromptLevel, Window};

use super::{PluginPage, PluginTargetHost, PluginsView};

impl PluginsView {
    pub(super) fn select_plugin_target(
        &mut self,
        target: PluginTargetHost,
        cx: &mut Context<Self>,
    ) {
        if self.state.busy || self.state.target == target {
            return;
        }
        self.state.target = target;
        self.state.remote_info = None;
        self.state.installed.clear();
        self.state.installed_error = None;
        self.state.status_message = None;
        self.refresh_installed_plugins(true, cx);
        cx.notify();
    }

    pub(super) fn refresh_installed_plugins(&mut self, clear_status: bool, cx: &mut Context<Self>) {
        let target = self.state.target.clone();
        if clear_status {
            self.state.status_message = None;
        }

        let Some(remote) = target.to_remote_host() else {
            self.state.installed_task = None;
            self.state.installed_loading = false;
            self.state.remote_info = None;
            match load_local_inventory() {
                Ok(records) => {
                    self.state.installed = records;
                    self.state.installed_error = None;
                }
                Err(error) => {
                    self.state.installed.clear();
                    self.state.installed_error = Some(format!("{error:#}"));
                }
            }
            cx.notify();
            return;
        };

        self.state.installed_loading = true;
        self.state.installed_error = None;
        let expected_target = target.clone();
        self.state.installed_task = Some(cx.spawn(async move |view, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    compio::runtime::Runtime::new()?.block_on(async move {
                        let (platform, daemon, triple) = remote.probe_plugin_host().await?;
                        let stdout = remote
                            .run_plugin_command(platform, daemon, &["list", "--json"], None)
                            .await?;
                        let records: Vec<PluginInventoryRecord> =
                            serde_json::from_slice(&stdout)
                                .context("parsing remote plugin inventory")?;
                        anyhow::ensure!(
                            records.len() <= 256,
                            "remote plugin inventory exceeds maximum size"
                        );
                        anyhow::ensure!(
                            records
                                .iter()
                                .all(|record| corvid_protocol::valid_plugin_id(&record.id)),
                            "remote plugin inventory contains an invalid plugin ID"
                        );
                        Ok::<_, anyhow::Error>((platform, daemon, triple.to_owned(), records))
                    })
                })
                .await;
            let _ = view.update(cx, |view, cx| {
                if view.state.target != expected_target {
                    return;
                }
                view.state.installed_loading = false;
                match result {
                    Ok((platform, daemon, triple, records)) => {
                        view.state.remote_info = Some((platform, daemon, triple));
                        view.state.installed = records;
                        view.state.installed_error = None;
                    }
                    Err(error) => {
                        view.state.remote_info = None;
                        view.state.installed.clear();
                        view.state.installed_error = Some(sanitize_display(&format!("{error:#}")));
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub(super) fn refresh_plugin_catalog(&mut self, cx: &mut Context<Self>) {
        self.state.catalog_loading = true;
        self.state.catalog_error = None;
        self.state.catalog_task = Some(cx.spawn(async move |view, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { fetch_registry(None) })
                .await;
            let _ = view.update(cx, |view, cx| {
                view.state.catalog_loading = false;
                match result {
                    Ok(index) => {
                        view.state.catalog = Some(index);
                        view.state.catalog_error = None;
                    }
                    Err(error) => {
                        view.state.catalog_error = Some(sanitize_display(&format!("{error:#}")));
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn search_github_catalog(&mut self, query: String, cx: &mut Context<Self>) {
        self.state.github_searching = true;
        self.state.github_search_error = None;
        self.state.github_search_task = Some(cx.spawn(async move |view, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { search_github_plugins(&query) })
                .await;
            let _ = view.update(cx, |view, cx| {
                view.state.github_searching = false;
                match result {
                    Ok(entries) => {
                        view.state.github_results = entries;
                        view.state.github_search_error = None;
                    }
                    Err(error) => {
                        view.state.github_search_error =
                            Some(sanitize_display(&format!("{error:#}")));
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub(super) fn submit_browse_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.search_input.read(cx).text().trim().to_owned();
        if parse_github_repo(&query).is_ok() {
            self.install_plugin_from_repo(query, window, cx);
        } else {
            self.search_github_catalog(query, cx);
        }
    }

    pub(super) fn toggle_plugin_enabled(
        &mut self,
        plugin_id: String,
        enable: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.busy {
            return;
        }
        if !enable {
            let dependents = enabled_dependents_of(&self.state.installed, &plugin_id);
            if !dependents.is_empty() {
                let target = self.state.target.clone();
                let remote_info = self.state.remote_info.clone();
                let deps_text: Vec<String> = dependents
                    .into_iter()
                    .map(|(dep_id, svcs)| {
                        let clean_svcs: Vec<String> =
                            svcs.iter().map(|s| sanitize_display(s)).collect();
                        format!(
                            "{} (requires {})",
                            sanitize_display(&dep_id),
                            clean_svcs.join(", ")
                        )
                    })
                    .collect();
                let detail = format!(
                    "Disabling '{}' on {} will stop dependent plugins that require its services:\n{}",
                    sanitize_display(&plugin_id),
                    sanitize_display(&target.label()),
                    deps_text.join("\n")
                );
                self.state.busy = true;
                cx.notify();
                let answer = window.prompt(
                    PromptLevel::Warning,
                    "Disable plugin with dependents?",
                    Some(&detail),
                    &["Disable anyway", "Cancel"],
                    cx,
                );
                self.state.action_task = Some(cx.spawn(async move |view, cx| {
                    if answer.await != Ok(0) {
                        let _ = view.update(cx, |view, cx| {
                            view.state.busy = false;
                            cx.notify();
                        });
                        return;
                    }
                    let _ = view.update(cx, |view, cx| {
                        view.execute_toggle_plugin_enabled(
                            plugin_id,
                            false,
                            true,
                            target,
                            remote_info,
                            cx,
                        );
                    });
                }));
                return;
            }
        }
        let target = self.state.target.clone();
        let remote_info = self.state.remote_info.clone();
        self.execute_toggle_plugin_enabled(plugin_id, enable, false, target, remote_info, cx);
    }

    fn execute_toggle_plugin_enabled(
        &mut self,
        plugin_id: String,
        enable: bool,
        force: bool,
        target: PluginTargetHost,
        remote_info: Option<(
            corvid_client::HostPlatform,
            corvid_client::DaemonInstallation,
            String,
        )>,
        cx: &mut Context<Self>,
    ) {
        let Some(remote) = target.to_remote_host() else {
            self.state.busy = true;
            self.state.action_task = Some(cx.spawn(async move |view, cx| {
                let save_id = plugin_id.clone();
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        let user_dir = primary_user_plugins_dir()?;
                        let mut state = PluginStoreState::load(&user_dir)?;
                        state.set_enabled(&save_id, enable);
                        state.save(&user_dir)?;
                        Ok::<_, anyhow::Error>(())
                    })
                    .await;
                if result.is_ok()
                    && let Ok(reload) =
                        view.update(cx, |view, cx| view.windows.reload_plugins_async(cx))
                {
                    let _ = reload.await;
                }
                let _ = view.update(cx, |view, cx| {
                    view.state.busy = false;
                    match result {
                        Ok(()) => {
                            view.state.status_message = Some(format!(
                                "{} {}",
                                plugin_id,
                                if enable { "enabled" } else { "disabled" }
                            ));
                            if view.state.target == target {
                                view.refresh_installed_plugins(false, cx);
                            }
                        }
                        Err(error) => {
                            view.state.installed_error =
                                Some(sanitize_display(&format!("{error:#}")));
                        }
                    }
                    cx.notify();
                });
            }));
            cx.notify();
            return;
        };

        let Some((platform, daemon, _)) = remote_info else {
            self.state.busy = false;
            self.state.installed_error = Some("Remote host is not ready.".into());
            cx.notify();
            return;
        };
        self.state.busy = true;
        let verb = if enable { "enable" } else { "disable" };
        let captured_target = target.clone();
        self.state.action_task = Some(cx.spawn(async move |view, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    compio::runtime::Runtime::new()?.block_on(async move {
                        let args: Vec<&str> = if force && !enable {
                            vec![verb, "--force", "--json", "--", &plugin_id]
                        } else {
                            vec![verb, "--json", "--", &plugin_id]
                        };
                        remote
                            .run_plugin_command(platform, daemon, &args, None)
                            .await?;
                        Ok::<_, anyhow::Error>(())
                    })
                })
                .await;
            let _ = view.update(cx, |view, cx| {
                view.state.busy = false;
                match result {
                    Ok(()) => {
                        view.state.status_message =
                            Some(format!("Updated plugin on {}.", captured_target.label()));
                        if view.state.target == captured_target {
                            view.refresh_installed_plugins(false, cx);
                        }
                    }
                    Err(error) => {
                        view.state.installed_error = Some(format!("{error:#}"));
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub(super) fn confirm_remove_plugin(
        &mut self,
        plugin_id: String,
        plugin_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.busy {
            return;
        }
        let target = self.state.target.clone();
        let captured_remote_info = self.state.remote_info.clone();
        let dependents = enabled_dependents_of(&self.state.installed, &plugin_id);
        let has_dependents = !dependents.is_empty();
        let detail = if has_dependents {
            let deps_text: Vec<String> = dependents
                .into_iter()
                .map(|(dep_id, svcs)| {
                    let clean_svcs: Vec<String> =
                        svcs.iter().map(|s| sanitize_display(s)).collect();
                    format!(
                        "{} (requires {})",
                        sanitize_display(&dep_id),
                        clean_svcs.join(", ")
                    )
                })
                .collect();
            format!(
                "Remove '{}' ({}) from {}?\n\nEnabled dependents rely on its services:\n{}",
                sanitize_display(&plugin_name),
                sanitize_display(&plugin_id),
                sanitize_display(&target.label()),
                deps_text.join("\n")
            )
        } else {
            format!(
                "Remove '{}' ({}) from {}?",
                sanitize_display(&plugin_name),
                sanitize_display(&plugin_id),
                sanitize_display(&target.label())
            )
        };
        self.state.busy = true;
        cx.notify();
        let answer = window.prompt(
            PromptLevel::Warning,
            "Remove plugin?",
            Some(&detail),
            &["Remove", "Cancel"],
            cx,
        );
        self.state.action_task = Some(cx.spawn(async move |view, cx| {
            if answer.await != Ok(0) {
                let _ = view.update(cx, |view, cx| {
                    view.state.busy = false;
                    cx.notify();
                });
                return;
            }
            let Some(remote) = target.to_remote_host() else {
                let remove_id = plugin_id.clone();
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        primary_user_plugins_dir()
                            .and_then(|dir| uninstall_plugin(&dir, &remove_id))
                    })
                    .await;
                if result.is_ok()
                    && let Ok(reload) =
                        view.update(cx, |view, cx| view.windows.reload_plugins_async(cx))
                {
                    let _ = reload.await;
                }
                let _ = view.update(cx, |view, cx| {
                    view.state.busy = false;
                    match result {
                        Ok(_) => {
                            view.state.status_message = Some(format!("Removed {plugin_id}."));
                            if view.state.target == target {
                                view.refresh_installed_plugins(false, cx);
                            }
                        }
                        Err(error) => {
                            view.state.installed_error =
                                Some(sanitize_display(&format!("{error:#}")));
                        }
                    }
                    cx.notify();
                });
                return;
            };

            let Some((platform, daemon, _)) = captured_remote_info else {
                let _ = view.update(cx, |view, cx| {
                    view.state.busy = false;
                    view.state.installed_error = Some("Remote host is not ready.".into());
                    cx.notify();
                });
                return;
            };
            let remove_id = plugin_id.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    compio::runtime::Runtime::new()?.block_on(async move {
                        let args: Vec<&str> = if has_dependents {
                            vec!["remove", "--force", "--json", "--", &remove_id]
                        } else {
                            vec!["remove", "--json", "--", &remove_id]
                        };
                        remote
                            .run_plugin_command(platform, daemon, &args, None)
                            .await?;
                        Ok::<_, anyhow::Error>(())
                    })
                })
                .await;
            let _ = view.update(cx, |view, cx| {
                view.state.busy = false;
                match result {
                    Ok(()) => {
                        view.state.status_message =
                            Some(format!("Removed {plugin_id} from {}.", target.label()));
                        if view.state.target == target {
                            view.refresh_installed_plugins(false, cx);
                        }
                    }
                    Err(error) => {
                        view.state.installed_error = Some(format!("{error:#}"));
                    }
                }
                cx.notify();
            });
        }));
    }

    pub(super) fn install_plugin_from_repo(
        &mut self,
        repo: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.busy {
            return;
        }
        let parsed = match parse_github_repo(&repo) {
            Ok(parsed) => parsed,
            Err(error) => {
                self.state.catalog_error = Some(format!("{error:#}"));
                cx.notify();
                return;
            }
        };
        if let Err(error) = ensure_first_party_github_repo(&parsed) {
            self.state.catalog_error = Some(format!("{error:#}"));
            cx.notify();
            return;
        }

        let target = self.state.target.clone();
        let captured_remote = match &target {
            PluginTargetHost::Local => None,
            _ => match &self.state.remote_info {
                Some(info) => Some(info.clone()),
                None => {
                    self.state.catalog_error = Some(
                        "Connect or refresh the selected remote host before installing.".into(),
                    );
                    cx.notify();
                    return;
                }
            },
        };
        let target_triple = match &target {
            PluginTargetHost::Local => match current_plugin_target() {
                Ok(t) => t.to_owned(),
                Err(error) => {
                    self.state.catalog_error = Some(format!("{error:#}"));
                    cx.notify();
                    return;
                }
            },
            _ => captured_remote
                .as_ref()
                .map(|(_, _, triple)| triple.clone())
                .unwrap_or_default(),
        };

        let slug = parsed.slug();
        let tag = parsed.tag;
        self.state.busy = true;
        self.state.catalog_error = None;
        self.state.status_message = Some(format!("Downloading & verifying {slug}…"));
        let window_handle = window.window_handle();

        self.state.action_task = Some(cx.spawn(async move |view, cx| {
            let prepared =
                cx.background_executor()
                    .spawn(async move {
                        download_and_verify_release(&slug, tag.as_deref(), &target_triple)
                    })
                    .await;

            let package = match prepared {
                Ok(package) => package,
                Err(error) => {
                    let _ = view.update(cx, |view, cx| {
                        view.state.busy = false;
                        view.state.status_message = None;
                        view.state.catalog_error = Some(format!("{error:#}"));
                        cx.notify();
                    });
                    return;
                }
            };

            let prompt = window_handle
                .update(cx, |_, window, cx| {
                    let detail = format_install_confirmation(&package, &target);
                    window.prompt(
                        PromptLevel::Info,
                        &format!(
                            "Install {} v{}?",
                            sanitize_display(&package.manifest.name),
                            sanitize_display(&package.manifest.version),
                        ),
                        Some(&detail),
                        &["Install", "Cancel"],
                        cx,
                    )
                })
                .ok();

            let Some(prompt) = prompt else {
                let _ = view.update(cx, |view, cx| {
                    view.state.busy = false;
                    view.state.status_message = None;
                    cx.notify();
                });
                return;
            };

            if prompt.await != Ok(0) {
                let _ = view.update(cx, |view, cx| {
                    view.state.busy = false;
                    view.state.status_message = Some("Installation cancelled.".into());
                    cx.notify();
                });
                return;
            }

            if let Some(remote) = target.to_remote_host() {
                let Some((platform, daemon, _)) = captured_remote else {
                    let _ = view.update(cx, |view, cx| {
                        view.state.busy = false;
                        view.state.catalog_error = Some("Remote host is not ready.".into());
                        cx.notify();
                    });
                    return;
                };

                let plugin_id = package.manifest.id.clone();
                if !corvid_protocol::valid_plugin_id(&plugin_id) {
                    let _ = view.update(cx, |view, cx| {
                        view.state.busy = false;
                        view.state.catalog_error = Some(format!("Invalid plugin ID: {plugin_id}"));
                        cx.notify();
                    });
                    return;
                }
                let sha256 = package.sha256.clone();
                let archive_bytes = package.archive_bytes;
                let remote_res = cx
                    .background_executor()
                    .spawn(async move {
                        compio::runtime::Runtime::new()?.block_on(async move {
                            remote
                                .run_plugin_command(
                                    platform,
                                    daemon,
                                    &[
                                        "install-stdin",
                                        "--sha256",
                                        &sha256,
                                        "--id",
                                        &plugin_id,
                                        "--json",
                                    ],
                                    Some(&archive_bytes),
                                )
                                .await
                        })
                    })
                    .await;

                let _ = view.update(cx, |view, cx| {
                    view.state.busy = false;
                    match remote_res {
                        Ok(_) => {
                            view.state.status_message = Some(format!(
                                "Installed {} v{} on {}.",
                                package.manifest.name,
                                package.manifest.version,
                                target.label()
                            ));
                            view.state.page = PluginPage::Installed;
                            if view.state.target == target {
                                view.refresh_installed_plugins(false, cx);
                            }
                        }
                        Err(error) => {
                            view.state.status_message = None;
                            view.state.catalog_error = Some(format!("{error:#}"));
                        }
                    }
                    cx.notify();
                });
            } else {
                let local_res = cx
                    .background_executor()
                    .spawn(async move {
                        let user_dir = primary_user_plugins_dir()?;
                        install_verified_archive(
                            &package.archive_bytes,
                            &package.sha256,
                            &user_dir,
                            Some(&package.manifest.id),
                        )
                    })
                    .await;

                if local_res.is_ok()
                    && let Ok(reload) =
                        view.update(cx, |view, cx| view.windows.reload_plugins_async(cx))
                {
                    let _ = reload.await;
                }

                let _ = view.update(cx, |view, cx| {
                    view.state.busy = false;
                    match local_res {
                        Ok(record) => {
                            view.state.status_message = Some(format!(
                                "Installed {} v{} locally.",
                                sanitize_display(&record.name),
                                sanitize_display(&record.version),
                            ));
                            view.state.page = PluginPage::Installed;
                            if view.state.target == target {
                                view.refresh_installed_plugins(false, cx);
                            }
                        }
                        Err(error) => {
                            view.state.status_message = None;
                            view.state.catalog_error =
                                Some(sanitize_display(&format!("{error:#}")));
                        }
                    }
                    cx.notify();
                });
            }
        }));
        cx.notify();
    }
}

fn load_local_inventory() -> anyhow::Result<Vec<PluginInventoryRecord>> {
    let exe = std::env::current_exe().ok();
    let (bundled, _) = default_plugin_dirs(exe.as_deref());
    let user_dir = primary_user_plugins_dir()?;
    let mut records = list_installed_plugins(&bundled, &user_dir)?;
    if !records.iter().any(|r| r.id == AGENT_DECK_PLUGIN_ID) {
        let manifest = builtin_agent_deck_manifest();
        records.insert(
            0,
            PluginInventoryRecord {
                id: manifest.id,
                name: manifest.name,
                version: manifest.version,
                publisher: manifest.publisher,
                trust: manifest.trust,
                kind: manifest.kind,
                scope: manifest.scope,
                permissions: manifest.permissions,
                provides: manifest.provides,
                requires: manifest.requires,
                enabled: true,
                executable_present: true,
                description: manifest.contributions.settings.map(|s| s.description),
            },
        );
    }
    if !records.iter().any(|r| r.id == AI_AGENTS_PLUGIN_ID) {
        let manifest = builtin_ai_agents_manifest();
        records.insert(
            0,
            PluginInventoryRecord {
                id: manifest.id,
                name: manifest.name,
                version: manifest.version,
                publisher: manifest.publisher,
                trust: manifest.trust,
                kind: manifest.kind,
                scope: manifest.scope,
                permissions: manifest.permissions,
                provides: manifest.provides,
                requires: manifest.requires,
                enabled: true,
                executable_present: true,
                description: manifest.contributions.settings.map(|s| s.description),
            },
        );
    }
    Ok(records)
}

pub(super) fn format_scope(scope: &BTreeSet<PluginScope>) -> String {
    if scope.is_empty() {
        return "Local / Remote".to_owned();
    }
    scope
        .iter()
        .map(|s| match s {
            PluginScope::Local => "Local",
            PluginScope::Remote => "Remote",
        })
        .collect::<Vec<_>>()
        .join(" / ")
}

pub(super) fn sanitize_display(text: &str) -> String {
    corvid_core::layout::sanitize_for_terminal_display(text, None)
}

pub(super) fn format_install_confirmation(
    package: &PreparedPluginPackage,
    target: &PluginTargetHost,
) -> String {
    let perms = if package.manifest.permissions.is_empty() {
        "none".to_owned()
    } else {
        package
            .manifest
            .permissions
            .iter()
            .map(|p| p.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!(
        "Target host: {}\nRepository: {} ({})\nPlugin ID: {}\nScope: {}\nSHA-256: {}\n\nRequested permissions:\n{}",
        sanitize_display(&target.label()),
        sanitize_display(&package.repo),
        sanitize_display(&package.tag_name),
        sanitize_display(&package.manifest.id),
        format_scope(&package.manifest.scope),
        sanitize_display(&package.sha256),
        perms,
    )
}
