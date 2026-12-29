use std::collections::{BTreeSet, HashMap};

use anyhow::Context as _;
use corvid_extension_host::{
    AvailablePluginUpdate, CatalogPluginEntry, PluginInstallSource, PluginInventoryRecord,
    PluginOrigin, PluginScope, PluginStoreState, PreparedPluginPackage, RegistryIndex,
    check_plugin_update, current_plugin_target, default_plugin_dirs,
    download_and_verify_catalog_release, download_and_verify_release, effective_registry_url,
    enabled_dependents_of, fetch_registry, install_verified_archive_with_metadata,
    list_installed_plugins, parse_github_repo, primary_user_plugins_dir,
    resolve_catalog_dependencies, search_github_plugins, uninstall_plugin,
};
use gpui::{Context, PromptLevel, Window};

use super::{PluginPage, PluginTargetHost, PluginsView};
use crate::error_format::format_desktop_error;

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
                Ok((records, sources)) => {
                    self.state.installed = records;
                    self.state.installed_sources = sources;
                    self.state.installed_error = None;
                }
                Err(error) => {
                    self.state.installed.clear();
                    self.state.installed_sources.clear();
                    self.state.installed_error = Some(format_desktop_error(&error));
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
                        view.state.installed_error = Some(format_desktop_error(&error));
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
                .spawn(async move {
                    let mut urls = vec![effective_registry_url(None)];
                    if let Ok(user_dir) = primary_user_plugins_dir()
                        && let Ok(state) = PluginStoreState::load(&user_dir)
                    {
                        for custom in state.registries() {
                            if !urls.contains(custom) {
                                urls.push(custom.clone());
                            }
                        }
                    }
                    let mut loaded = Vec::new();
                    let mut first_error = None;
                    for url in urls {
                        match fetch_registry(Some(&url)) {
                            Ok(index) => loaded.push((url, index)),
                            Err(err) if first_error.is_none() => first_error = Some(err),
                            Err(_) => {}
                        }
                    }
                    if loaded.is_empty()
                        && let Some(err) = first_error
                    {
                        return Err(err);
                    }
                    Ok::<Vec<(String, RegistryIndex)>, anyhow::Error>(loaded)
                })
                .await;
            let _ = view.update(cx, |view, cx| {
                view.state.catalog_loading = false;
                match result {
                    Ok(catalogs) => {
                        view.state.catalogs = catalogs;
                        view.state.catalog_error = None;
                    }
                    Err(error) => {
                        view.state.catalog_error = Some(format_desktop_error(&error));
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub(super) fn check_for_updates(&mut self, cx: &mut Context<Self>) {
        if self.state.updates_checking || self.state.target.to_remote_host().is_some() {
            return;
        }
        let installed = self.state.installed.clone();
        let sources = self.state.installed_sources.clone();
        let Ok(target_triple) = current_plugin_target() else {
            return;
        };
        self.state.updates_checking = true;
        self.state.updates_task = Some(cx.spawn(async move |view, cx| {
            let found = cx
                .background_executor()
                .spawn(async move {
                    let mut updates = HashMap::new();
                    for rec in installed {
                        let Some(source) = sources.get(&rec.id) else {
                            continue;
                        };
                        if let Ok(Some(update)) = check_plugin_update(
                            &rec.id,
                            &rec.version,
                            source,
                            env!("CARGO_PKG_VERSION"),
                            target_triple,
                        ) {
                            updates.insert(rec.id, update);
                        }
                    }
                    updates
                })
                .await;
            let _ = view.update(cx, |view, cx| {
                view.state.updates_checking = false;
                let count = found.len();
                view.state.updates = found;
                view.state.status_message = Some(if count == 0 {
                    "All installed plugins are up to date.".to_owned()
                } else {
                    format!("{count} plugin update(s) available.")
                });
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub(super) fn apply_plugin_update(
        &mut self,
        update: AvailablePluginUpdate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.busy {
            return;
        }
        let plugin_id = update.plugin_id.clone();
        let next_version = update.next_version.clone();
        let new_perms = primary_user_plugins_dir()
            .ok()
            .and_then(|dir| PluginStoreState::load(&dir).ok())
            .map(|state| {
                state.newly_added_permissions(&plugin_id, &update.prepared.manifest.permissions)
            })
            .unwrap_or_default();

        self.state.busy = true;
        cx.notify();
        let window_handle = window.window_handle();
        self.state.action_task = Some(cx.spawn(async move |view, cx| {
            if !new_perms.is_empty() {
                let perms_list: Vec<&str> = new_perms.iter().map(|p| p.as_str()).collect();
                let detail = format!(
                    "{} ({} -> {}) requests new permissions:\n{}",
                    sanitize_display(&update.prepared.manifest.name),
                    sanitize_display(&update.current_version),
                    sanitize_display(&next_version),
                    perms_list.join(", "),
                );
                let prompt = window_handle
                    .update(cx, |_, window, cx| {
                        window.prompt(
                            PromptLevel::Warning,
                            "Approve new plugin permissions?",
                            Some(&detail),
                            &["Update", "Cancel"],
                            cx,
                        )
                    })
                    .ok();
                if prompt.is_none() || prompt.unwrap().await != Ok(0) {
                    let _ = view.update(cx, |view, cx| {
                        view.state.busy = false;
                        view.state.status_message = Some("Update cancelled.".into());
                        cx.notify();
                    });
                    return;
                }
            }

            let pkg = update.prepared;
            let result = cx
                .background_executor()
                .spawn(async move {
                    let exe = std::env::current_exe().ok();
                    let (bundled, _) = default_plugin_dirs(exe.as_deref());
                    let user_dir = primary_user_plugins_dir()?;
                    install_verified_archive_with_metadata(
                        &pkg.archive_bytes,
                        &pkg.sha256,
                        &bundled,
                        &user_dir,
                        Some(&pkg.manifest.id),
                        Some(pkg.source),
                    )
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
                    Ok(record) => {
                        view.state.updates.remove(&record.id);
                        view.state.status_message = Some(format!(
                            "Updated {} to v{}.",
                            sanitize_display(&record.name),
                            sanitize_display(&record.version),
                        ));
                        view.refresh_installed_plugins(false, cx);
                    }
                    Err(error) => {
                        view.state.installed_error = Some(format_desktop_error(&error));
                    }
                }
                cx.notify();
            });
        }));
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
                        view.state.github_search_error = Some(format_desktop_error(&error));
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
                            view.state.installed_error = Some(format_desktop_error(&error));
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
                        view.state.installed_error = Some(format_desktop_error(&error));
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
                        let exe = std::env::current_exe().ok();
                        let (bundled, _) = default_plugin_dirs(exe.as_deref());
                        primary_user_plugins_dir()
                            .and_then(|dir| uninstall_plugin(&bundled, &dir, &remove_id))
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
                            view.state.installed_error = Some(format_desktop_error(&error));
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
                        view.state.installed_error = Some(format_desktop_error(&error));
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
                self.state.catalog_error = Some(format_desktop_error(&error));
                cx.notify();
                return;
            }
        };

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
                    self.state.catalog_error = Some(format_desktop_error(&error));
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
                        view.state.catalog_error = Some(format_desktop_error(&error));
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
                            view.state.catalog_error = Some(format_desktop_error(&error));
                        }
                    }
                    cx.notify();
                });
            } else {
                let local_res = cx
                    .background_executor()
                    .spawn(async move {
                        let exe = std::env::current_exe().ok();
                        let (bundled, _) = default_plugin_dirs(exe.as_deref());
                        let user_dir = primary_user_plugins_dir()?;
                        install_verified_archive_with_metadata(
                            &package.archive_bytes,
                            &package.sha256,
                            &bundled,
                            &user_dir,
                            Some(&package.manifest.id),
                            Some(package.source),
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
                            view.state.catalog_error = Some(format_desktop_error(&error));
                        }
                    }
                    cx.notify();
                });
            }
        }));
        cx.notify();
    }

    pub(super) fn install_catalog_plugin(
        &mut self,
        registry_url: String,
        plugin_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.busy {
            return;
        }
        let Some((_, index)) = self
            .state
            .catalogs
            .iter()
            .find(|(url, _)| url == &registry_url)
            .cloned()
        else {
            self.state.catalog_error = Some("Catalog is not loaded; click Refresh.".into());
            cx.notify();
            return;
        };

        let installed_provides: BTreeSet<String> = self
            .state
            .installed
            .iter()
            .filter(|r| r.enabled)
            .flat_map(|r| r.provides.iter().cloned())
            .collect();
        let entries: Vec<CatalogPluginEntry> =
            resolve_catalog_dependencies(&index, &plugin_id, &installed_provides)
                .into_iter()
                .cloned()
                .collect();
        if entries.is_empty() {
            self.state.catalog_error = Some(format!("Plugin '{plugin_id}' not found in catalog."));
            cx.notify();
            return;
        }
        self.install_catalog_batch(registry_url, entries, window.window_handle(), cx);
    }

    pub(super) fn install_recommended_plugins(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.busy {
            return;
        }
        let reg_url = effective_registry_url(None);
        let index = self
            .state
            .catalogs
            .iter()
            .find(|(url, _)| url == &reg_url)
            .map(|(_, idx)| idx.clone());

        let Some(index) = index else {
            self.state.busy = true;
            self.state.status_message = Some("Fetching official plugin catalog…".into());
            let window_handle = window.window_handle();
            self.state.action_task = Some(cx.spawn(async move |view, cx| {
                let fetched = cx
                    .background_executor()
                    .spawn(async move { fetch_registry(Some(&reg_url)) })
                    .await;
                let _ = view.update(cx, |view, cx| {
                    view.state.busy = false;
                    match fetched {
                        Ok(idx) => {
                            let url = effective_registry_url(None);
                            view.state.catalogs.retain(|(u, _)| u != &url);
                            view.state.catalogs.insert(0, (url.clone(), idx.clone()));
                            let installed_provides: BTreeSet<String> = view
                                .state
                                .installed
                                .iter()
                                .filter(|r| r.enabled)
                                .flat_map(|r| r.provides.iter().cloned())
                                .collect();
                            let mut entries = Vec::new();
                            let mut seen = BTreeSet::new();
                            for rec in idx.plugins.iter().filter(|e| e.recommended) {
                                for dep in
                                    resolve_catalog_dependencies(&idx, &rec.id, &installed_provides)
                                {
                                    if seen.insert(dep.id.clone()) {
                                        entries.push(dep.clone());
                                    }
                                }
                            }
                            if entries.is_empty() {
                                view.state.status_message = None;
                                view.state.catalog_error = Some(
                                    "Official catalog has no recommended plugins available yet."
                                        .into(),
                                );
                            } else {
                                view.install_catalog_batch(url, entries, window_handle, cx);
                            }
                        }
                        Err(error) => {
                            view.state.status_message = None;
                            view.state.catalog_error = Some(format_desktop_error(&error));
                            view.state.installed_error = Some(format_desktop_error(&error));
                        }
                    }
                    cx.notify();
                });
            }));
            cx.notify();
            return;
        };

        let installed_provides: BTreeSet<String> = self
            .state
            .installed
            .iter()
            .filter(|r| r.enabled)
            .flat_map(|r| r.provides.iter().cloned())
            .collect();
        let mut entries = Vec::new();
        let mut seen = BTreeSet::new();
        for rec in index.plugins.iter().filter(|e| e.recommended) {
            for dep in resolve_catalog_dependencies(&index, &rec.id, &installed_provides) {
                if seen.insert(dep.id.clone()) {
                    entries.push(dep.clone());
                }
            }
        }
        if entries.is_empty() {
            self.state.catalog_error =
                Some("Official catalog has no recommended plugins available yet.".into());
            cx.notify();
            return;
        }
        self.install_catalog_batch(reg_url, entries, window.window_handle(), cx);
    }

    fn install_catalog_batch(
        &mut self,
        registry_url: String,
        entries: Vec<CatalogPluginEntry>,
        window_handle: gpui::AnyWindowHandle,
        cx: &mut Context<Self>,
    ) {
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
                    self.state.catalog_error = Some(format_desktop_error(&error));
                    cx.notify();
                    return;
                }
            },
            _ => captured_remote
                .as_ref()
                .map(|(_, _, triple)| triple.clone())
                .unwrap_or_default(),
        };

        self.state.busy = true;
        self.state.catalog_error = None;
        self.state.installed_error = None;
        self.state.status_message = Some(format!("Downloading {} plugin(s)…", entries.len()));

        self.state.action_task = Some(cx.spawn(async move |view, cx| {
            let prepared = cx
                .background_executor()
                .spawn(async move {
                    let mut pkgs = Vec::with_capacity(entries.len());
                    for entry in entries {
                        pkgs.push(download_and_verify_catalog_release(
                            &registry_url,
                            &entry,
                            env!("CARGO_PKG_VERSION"),
                            &target_triple,
                        )?);
                    }
                    Ok::<Vec<PreparedPluginPackage>, anyhow::Error>(pkgs)
                })
                .await;

            let packages = match prepared {
                Ok(packages) => packages,
                Err(error) => {
                    let _ = view.update(cx, |view, cx| {
                        view.state.busy = false;
                        view.state.status_message = None;
                        view.state.catalog_error = Some(format_desktop_error(&error));
                        view.state.installed_error = Some(format_desktop_error(&error));
                        cx.notify();
                    });
                    return;
                }
            };

            let mut installed_count = 0usize;
            for package in packages {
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
                if prompt.is_none() || prompt.unwrap().await != Ok(0) {
                    let _ = view.update(cx, |view, cx| {
                        view.state.busy = false;
                        view.state.status_message = Some("Installation cancelled.".into());
                        cx.notify();
                    });
                    return;
                }

                if let Some(remote) = target.to_remote_host() {
                    let Some((platform, daemon, _)) = captured_remote else {
                        break;
                    };
                    let plugin_id = package.manifest.id.clone();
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
                    if let Err(error) = remote_res {
                        let _ = view.update(cx, |view, cx| {
                            view.state.busy = false;
                            view.state.status_message = None;
                            view.state.catalog_error = Some(format_desktop_error(&error));
                            cx.notify();
                        });
                        return;
                    }
                } else {
                    let local_res = cx
                        .background_executor()
                        .spawn(async move {
                            let exe = std::env::current_exe().ok();
                            let (bundled, _) = default_plugin_dirs(exe.as_deref());
                            let user_dir = primary_user_plugins_dir()?;
                            install_verified_archive_with_metadata(
                                &package.archive_bytes,
                                &package.sha256,
                                &bundled,
                                &user_dir,
                                Some(&package.manifest.id),
                                Some(package.source),
                            )
                        })
                        .await;
                    if let Err(error) = local_res {
                        let _ = view.update(cx, |view, cx| {
                            view.state.busy = false;
                            view.state.status_message = None;
                            view.state.catalog_error = Some(format_desktop_error(&error));
                            cx.notify();
                        });
                        return;
                    }
                }
                installed_count += 1;
            }

            if target.to_remote_host().is_none()
                && installed_count > 0
                && let Ok(reload) =
                    view.update(cx, |view, cx| view.windows.reload_plugins_async(cx))
            {
                let _ = reload.await;
            }

            let _ = view.update(cx, |view, cx| {
                view.state.busy = false;
                view.state.status_message = Some(format!("Installed {installed_count} plugin(s)."));
                view.state.page = PluginPage::Installed;
                if view.state.target == target {
                    view.refresh_installed_plugins(false, cx);
                }
                cx.notify();
            });
        }));
        cx.notify();
    }
}

fn load_local_inventory() -> anyhow::Result<(
    Vec<PluginInventoryRecord>,
    HashMap<String, PluginInstallSource>,
)> {
    let exe = std::env::current_exe().ok();
    let (bundled, _) = default_plugin_dirs(exe.as_deref());
    let user_dir = primary_user_plugins_dir()?;
    let records = list_installed_plugins(&bundled, &user_dir)?;
    let sources = PluginStoreState::load(&user_dir)
        .map(|s| s.sources.into_iter().collect())
        .unwrap_or_default();
    Ok((records, sources))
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
    let disclaimer = if package.origin == PluginOrigin::External {
        "\n\nNote: Third-party plugins are not audited or warranted by Corvid. Install only from sources you trust."
    } else {
        ""
    };
    format!(
        "Target host: {}\nOrigin: {}\nRepository: {} ({})\nPlugin ID: {}\nScope: {}\nSHA-256: {}\n\nRequested permissions:\n{}{}",
        sanitize_display(&target.label()),
        package.origin.label(),
        sanitize_display(&package.repo),
        sanitize_display(&package.tag_name),
        sanitize_display(&package.manifest.id),
        format_scope(&package.manifest.scope),
        sanitize_display(&package.sha256),
        perms,
        disclaimer,
    )
}
