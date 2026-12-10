use std::collections::{BTreeSet, HashMap, HashSet};

use super::*;
use anyhow::Context as _;
use corvid_client::{DaemonInstallation, HostPlatform, RemoteHost};
use corvid_extension_host::{
    AGENT_DECK_PLUGIN_ID, AI_AGENTS_PLUGIN_ID, CatalogPluginEntry, FIRST_PARTY_GITHUB_OWNER,
    PluginInventoryRecord, PluginScope, PluginStoreState, PluginTrust, PreparedPluginPackage,
    RegistryIndex, builtin_agent_deck_manifest, builtin_ai_agents_manifest, current_plugin_target,
    default_plugin_dirs, download_and_verify_release, enabled_dependents_of,
    ensure_first_party_github_repo, fetch_registry, install_verified_archive,
    is_first_party_github_owner, list_installed_plugins, parse_github_repo,
    primary_user_plugins_dir, search_github_plugins, uninstall_plugin,
};
use gpui::{Bounds, TitlebarOptions, WeakEntity, WindowBounds, WindowOptions, px, size};

const MAX_SEARCH_INPUT_BYTES: usize = 256;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PluginPage {
    Installed,
    Browse,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum PluginTargetHost {
    Local,
    Ssh(SshAlias),
    #[cfg(windows)]
    Wsl(WslDistribution),
}

impl PluginTargetHost {
    fn label(&self) -> String {
        match self {
            Self::Local => "Local".to_owned(),
            Self::Ssh(alias) => format!("SSH: {}", alias.as_str()),
            #[cfg(windows)]
            Self::Wsl(distro) => format!("WSL: {}", distro.as_str()),
        }
    }

    fn id_suffix(&self) -> String {
        match self {
            Self::Local => "local".to_owned(),
            Self::Ssh(alias) => format!("ssh-{}", alias.as_str()),
            #[cfg(windows)]
            Self::Wsl(distro) => format!("wsl-{}", distro.as_str()),
        }
    }

    fn to_remote_host(&self) -> Option<RemoteHost> {
        match self {
            Self::Local => None,
            Self::Ssh(alias) => Some(RemoteHost::Ssh(alias.clone())),
            #[cfg(windows)]
            Self::Wsl(distro) => Some(RemoteHost::Wsl(distro.clone())),
        }
    }
}

pub(super) struct PluginsState {
    page: PluginPage,
    target: PluginTargetHost,
    remote_info: Option<(HostPlatform, DaemonInstallation, String)>,
    installed: Vec<PluginInventoryRecord>,
    installed_loading: bool,
    installed_error: Option<String>,
    expanded_plugins: HashSet<String>,
    catalog: Option<RegistryIndex>,
    catalog_loading: bool,
    catalog_error: Option<String>,
    github_results: Vec<CatalogPluginEntry>,
    github_searching: bool,
    github_search_error: Option<String>,
    search_query: String,
    status_message: Option<String>,
    busy: bool,
    installed_task: Option<Task<()>>,
    catalog_task: Option<Task<()>>,
    github_search_task: Option<Task<()>>,
    action_task: Option<Task<()>>,
}

impl Default for PluginsState {
    fn default() -> Self {
        Self {
            page: PluginPage::Installed,
            target: PluginTargetHost::Local,
            remote_info: None,
            installed: Vec::new(),
            installed_loading: false,
            installed_error: None,
            expanded_plugins: HashSet::new(),
            catalog: None,
            catalog_loading: false,
            catalog_error: None,
            github_results: Vec::new(),
            github_searching: false,
            github_search_error: None,
            search_query: String::new(),
            status_message: None,
            busy: false,
            installed_task: None,
            catalog_task: None,
            github_search_task: None,
            action_task: None,
        }
    }
}

pub(super) struct PluginsView {
    owner: WeakEntity<WorkspaceView>,
}

impl PluginsView {
    fn new(owner: Entity<WorkspaceView>, window: &Window, cx: &mut Context<Self>) -> Self {
        cx.observe(&owner, |_, _, cx| cx.notify()).detach();
        cx.observe_release_in(&owner, window, |_, _, window, _| window.remove_window())
            .detach();
        Self {
            owner: owner.downgrade(),
        }
    }
}

impl Render for PluginsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        window.set_rem_size(cx.global::<Appearance>().rem_size());
        self.owner
            .update(cx, |owner, cx| owner.plugins_ui(window, cx))
            .unwrap_or_else(|_| div().id("plugins-unavailable"))
    }
}

impl WorkspaceView {
    pub(super) fn open_plugins(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_overlay(window, cx);
        self.refresh_hosts(cx);
        #[cfg(windows)]
        self.refresh_wsl(cx);
        self.refresh_installed_plugins(true, cx);
        if self.plugins_state.catalog.is_none() && !self.plugins_state.catalog_loading {
            self.refresh_plugin_catalog(cx);
        }

        let owner = cx.entity();
        let focus = self.plugins_focus.clone();
        cx.defer(move |cx| {
            if owner.read(cx).plugins_window.is_some_and(|handle| {
                handle
                    .update(cx, |_, window, _| window.activate_window())
                    .is_ok()
            }) {
                return;
            }
            let options = WindowOptions {
                app_id: Some(crate::app_icon::APP_ID.into()),
                titlebar: Some(TitlebarOptions {
                    title: Some("Corvid Plugins".into()),
                    ..Default::default()
                }),
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    size(px(800.), px(600.)),
                    cx,
                ))),
                window_min_size: Some(size(px(620.), px(440.))),
                ..Default::default()
            };
            let plugins_owner = owner.clone();
            let result = cx.open_window(options, move |window, cx| {
                #[cfg(target_os = "linux")]
                if let Err(error) = crate::app_icon::set_window_icons() {
                    eprintln!("Could not set Corvid Plugins icon: {error}");
                }
                window.focus(&focus, cx);
                cx.new(|cx| PluginsView::new(plugins_owner, window, cx))
            });
            owner.update(cx, |view, cx| {
                match result {
                    Ok(handle) => view.plugins_window = Some(handle),
                    Err(error) => {
                        view.error = Some(format!("Could not open plugins window: {error}"))
                    }
                }
                cx.notify();
            });
        });
        cx.notify();
    }

    fn available_plugin_targets(&self) -> Vec<PluginTargetHost> {
        let mut targets = vec![PluginTargetHost::Local];
        for dest in self.ssh_destinations() {
            if let Destination::Ssh(alias) | Destination::DirectSsh(alias) = dest {
                let candidate = PluginTargetHost::Ssh(alias);
                if !targets.contains(&candidate) {
                    targets.push(candidate);
                }
            }
        }
        #[cfg(windows)]
        for dest in self.wsl_destinations() {
            if let Destination::Wsl(distro) | Destination::DirectWsl(distro) = dest {
                let candidate = PluginTargetHost::Wsl(distro);
                if !targets.contains(&candidate) {
                    targets.push(candidate);
                }
            }
        }
        targets
    }

    fn select_plugin_target(&mut self, target: PluginTargetHost, cx: &mut Context<Self>) {
        if self.plugins_state.busy || self.plugins_state.target == target {
            return;
        }
        self.plugins_state.target = target;
        self.plugins_state.remote_info = None;
        self.plugins_state.installed.clear();
        self.plugins_state.installed_error = None;
        self.plugins_state.status_message = None;
        self.refresh_installed_plugins(true, cx);
        cx.notify();
    }

    fn refresh_installed_plugins(&mut self, clear_status: bool, cx: &mut Context<Self>) {
        let target = self.plugins_state.target.clone();
        if clear_status {
            self.plugins_state.status_message = None;
        }

        let Some(remote) = target.to_remote_host() else {
            self.plugins_state.installed_task = None;
            self.plugins_state.installed_loading = false;
            self.plugins_state.remote_info = None;
            match load_local_inventory() {
                Ok(records) => {
                    self.plugins_state.installed = records;
                    self.plugins_state.installed_error = None;
                }
                Err(error) => {
                    self.plugins_state.installed.clear();
                    self.plugins_state.installed_error = Some(format!("{error:#}"));
                }
            }
            cx.notify();
            return;
        };

        self.plugins_state.installed_loading = true;
        self.plugins_state.installed_error = None;
        let expected_target = target.clone();
        self.plugins_state.installed_task = Some(cx.spawn(async move |view, cx| {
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
                if view.plugins_state.target != expected_target {
                    return;
                }
                view.plugins_state.installed_loading = false;
                match result {
                    Ok((platform, daemon, triple, records)) => {
                        view.plugins_state.remote_info = Some((platform, daemon, triple));
                        view.plugins_state.installed = records;
                        view.plugins_state.installed_error = None;
                    }
                    Err(error) => {
                        view.plugins_state.remote_info = None;
                        view.plugins_state.installed.clear();
                        view.plugins_state.installed_error = Some(format!("{error:#}"));
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn refresh_plugin_catalog(&mut self, cx: &mut Context<Self>) {
        self.plugins_state.catalog_loading = true;
        self.plugins_state.catalog_error = None;
        self.plugins_state.catalog_task = Some(cx.spawn(async move |view, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { fetch_registry(None) })
                .await;
            let _ = view.update(cx, |view, cx| {
                view.plugins_state.catalog_loading = false;
                match result {
                    Ok(index) => {
                        view.plugins_state.catalog = Some(index);
                        view.plugins_state.catalog_error = None;
                    }
                    Err(error) => {
                        view.plugins_state.catalog_error = Some(format!("{error:#}"));
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn search_github_catalog(&mut self, query: String, cx: &mut Context<Self>) {
        self.plugins_state.github_searching = true;
        self.plugins_state.github_search_error = None;
        self.plugins_state.github_search_task = Some(cx.spawn(async move |view, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { search_github_plugins(&query) })
                .await;
            let _ = view.update(cx, |view, cx| {
                view.plugins_state.github_searching = false;
                match result {
                    Ok(entries) => {
                        view.plugins_state.github_results = entries;
                        view.plugins_state.github_search_error = None;
                    }
                    Err(error) => {
                        view.plugins_state.github_search_error = Some(format!("{error:#}"));
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn submit_browse_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.plugins_state.search_query.trim().to_owned();
        if parse_github_repo(&query).is_ok() {
            self.install_plugin_from_repo(query, window, cx);
        } else {
            self.search_github_catalog(query, cx);
        }
    }

    fn toggle_plugin_enabled(
        &mut self,
        plugin_id: String,
        enable: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.plugins_state.busy {
            return;
        }
        if !enable {
            let dependents = enabled_dependents_of(&self.plugins_state.installed, &plugin_id);
            if !dependents.is_empty() {
                let target = self.plugins_state.target.clone();
                let remote_info = self.plugins_state.remote_info.clone();
                let deps_text: Vec<String> = dependents
                    .into_iter()
                    .map(|(dep_id, svcs)| format!("{dep_id} (requires {})", svcs.join(", ")))
                    .collect();
                let detail = format!(
                    "Disabling '{}' on {} will stop dependent plugins that require its services:\n{}",
                    plugin_id,
                    target.label(),
                    deps_text.join("\n")
                );
                self.plugins_state.busy = true;
                cx.notify();
                let answer = window.prompt(
                    PromptLevel::Warning,
                    "Disable plugin with dependents?",
                    Some(&detail),
                    &["Disable anyway", "Cancel"],
                    cx,
                );
                self.plugins_state.action_task = Some(cx.spawn(async move |view, cx| {
                    if answer.await != Ok(0) {
                        let _ = view.update(cx, |view, cx| {
                            view.plugins_state.busy = false;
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
        let target = self.plugins_state.target.clone();
        let remote_info = self.plugins_state.remote_info.clone();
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
            let result = (|| -> anyhow::Result<()> {
                let user_dir = primary_user_plugins_dir()?;
                let mut state = PluginStoreState::load(&user_dir)?;
                state.set_enabled(&plugin_id, enable);
                state.save(&user_dir)?;
                Ok(())
            })();
            match result {
                Ok(()) => {
                    let _ = self.windows.reload_plugins(cx);
                    self.plugins_state.status_message = Some(format!(
                        "{} {}",
                        plugin_id,
                        if enable { "enabled" } else { "disabled" }
                    ));
                    self.refresh_installed_plugins(false, cx);
                }
                Err(error) => {
                    self.plugins_state.installed_error = Some(format!("{error:#}"));
                }
            }
            cx.notify();
            return;
        };

        let Some((platform, daemon, _)) = remote_info else {
            self.plugins_state.installed_error = Some("Remote host is not ready.".into());
            cx.notify();
            return;
        };
        self.plugins_state.busy = true;
        let verb = if enable { "enable" } else { "disable" };
        let captured_target = target.clone();
        self.plugins_state.action_task = Some(cx.spawn(async move |view, cx| {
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
                view.plugins_state.busy = false;
                match result {
                    Ok(()) => {
                        view.plugins_state.status_message =
                            Some(format!("Updated plugin on {}.", captured_target.label()));
                        if view.plugins_state.target == captured_target {
                            view.refresh_installed_plugins(false, cx);
                        }
                    }
                    Err(error) => {
                        view.plugins_state.installed_error = Some(format!("{error:#}"));
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn confirm_remove_plugin(
        &mut self,
        plugin_id: String,
        plugin_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.plugins_state.busy {
            return;
        }
        let target = self.plugins_state.target.clone();
        let captured_remote_info = self.plugins_state.remote_info.clone();
        let dependents = enabled_dependents_of(&self.plugins_state.installed, &plugin_id);
        let has_dependents = !dependents.is_empty();
        let detail = if has_dependents {
            let deps_text: Vec<String> = dependents
                .into_iter()
                .map(|(dep_id, svcs)| format!("{dep_id} (requires {})", svcs.join(", ")))
                .collect();
            format!(
                "Remove '{}' ({}) from {}?\n\nEnabled dependents rely on its services:\n{}",
                plugin_name,
                plugin_id,
                target.label(),
                deps_text.join("\n")
            )
        } else {
            format!(
                "Remove '{}' ({}) from {}?",
                plugin_name,
                plugin_id,
                target.label()
            )
        };
        self.plugins_state.busy = true;
        cx.notify();
        let answer = window.prompt(
            PromptLevel::Warning,
            "Remove plugin?",
            Some(&detail),
            &["Remove", "Cancel"],
            cx,
        );
        self.plugins_state.action_task = Some(cx.spawn(async move |view, cx| {
            if answer.await != Ok(0) {
                let _ = view.update(cx, |view, cx| {
                    view.plugins_state.busy = false;
                    cx.notify();
                });
                return;
            }
            let Some(remote) = target.to_remote_host() else {
                let _ = view.update(cx, |view, cx| {
                    view.plugins_state.busy = false;
                    match primary_user_plugins_dir()
                        .and_then(|dir| uninstall_plugin(&dir, &plugin_id))
                    {
                        Ok(_) => {
                            let _ = view.windows.reload_plugins(cx);
                            view.plugins_state.status_message =
                                Some(format!("Removed {plugin_id}."));
                            if view.plugins_state.target == target {
                                view.refresh_installed_plugins(false, cx);
                            }
                        }
                        Err(error) => {
                            view.plugins_state.installed_error = Some(format!("{error:#}"));
                        }
                    }
                    cx.notify();
                });
                return;
            };

            let Some((platform, daemon, _)) = captured_remote_info else {
                let _ = view.update(cx, |view, cx| {
                    view.plugins_state.busy = false;
                    view.plugins_state.installed_error = Some("Remote host is not ready.".into());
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
                view.plugins_state.busy = false;
                match result {
                    Ok(()) => {
                        view.plugins_state.status_message =
                            Some(format!("Removed {plugin_id} from {}.", target.label()));
                        if view.plugins_state.target == target {
                            view.refresh_installed_plugins(false, cx);
                        }
                    }
                    Err(error) => {
                        view.plugins_state.installed_error = Some(format!("{error:#}"));
                    }
                }
                cx.notify();
            });
        }));
    }

    fn install_plugin_from_repo(
        &mut self,
        repo: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.plugins_state.busy {
            return;
        }
        let parsed = match parse_github_repo(&repo) {
            Ok(parsed) => parsed,
            Err(error) => {
                self.plugins_state.catalog_error = Some(format!("{error:#}"));
                cx.notify();
                return;
            }
        };
        if let Err(error) = ensure_first_party_github_repo(&parsed) {
            self.plugins_state.catalog_error = Some(format!("{error:#}"));
            cx.notify();
            return;
        }

        let target = self.plugins_state.target.clone();
        let captured_remote = match &target {
            PluginTargetHost::Local => None,
            _ => match &self.plugins_state.remote_info {
                Some(info) => Some(info.clone()),
                None => {
                    self.plugins_state.catalog_error = Some(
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
                    self.plugins_state.catalog_error = Some(format!("{error:#}"));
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
        self.plugins_state.busy = true;
        self.plugins_state.catalog_error = None;
        self.plugins_state.status_message = Some(format!("Downloading & verifying {slug}…"));
        let window_handle = window.window_handle();

        self.plugins_state.action_task = Some(cx.spawn(async move |view, cx| {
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
                        view.plugins_state.busy = false;
                        view.plugins_state.status_message = None;
                        view.plugins_state.catalog_error = Some(format!("{error:#}"));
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
                            package.manifest.name, package.manifest.version
                        ),
                        Some(&detail),
                        &["Install", "Cancel"],
                        cx,
                    )
                })
                .ok();

            let Some(prompt) = prompt else {
                let _ = view.update(cx, |view, cx| {
                    view.plugins_state.busy = false;
                    view.plugins_state.status_message = None;
                    cx.notify();
                });
                return;
            };

            if prompt.await != Ok(0) {
                let _ = view.update(cx, |view, cx| {
                    view.plugins_state.busy = false;
                    view.plugins_state.status_message = Some("Installation cancelled.".into());
                    cx.notify();
                });
                return;
            }

            if let Some(remote) = target.to_remote_host() {
                let Some((platform, daemon, _)) = captured_remote else {
                    let _ = view.update(cx, |view, cx| {
                        view.plugins_state.busy = false;
                        view.plugins_state.catalog_error = Some("Remote host is not ready.".into());
                        cx.notify();
                    });
                    return;
                };

                let plugin_id = package.manifest.id.clone();
                if !corvid_protocol::valid_plugin_id(&plugin_id) {
                    let _ = view.update(cx, |view, cx| {
                        view.plugins_state.busy = false;
                        view.plugins_state.catalog_error =
                            Some(format!("Invalid plugin ID: {plugin_id}"));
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
                    view.plugins_state.busy = false;
                    match remote_res {
                        Ok(_) => {
                            view.plugins_state.status_message = Some(format!(
                                "Installed {} v{} on {}.",
                                package.manifest.name,
                                package.manifest.version,
                                target.label()
                            ));
                            view.plugins_state.page = PluginPage::Installed;
                            if view.plugins_state.target == target {
                                view.refresh_installed_plugins(false, cx);
                            }
                        }
                        Err(error) => {
                            view.plugins_state.status_message = None;
                            view.plugins_state.catalog_error = Some(format!("{error:#}"));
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

                let _ = view.update(cx, |view, cx| {
                    view.plugins_state.busy = false;
                    match local_res {
                        Ok(record) => {
                            let _ = view.windows.reload_plugins(cx);
                            view.plugins_state.status_message = Some(format!(
                                "Installed {} v{} locally.",
                                record.name, record.version
                            ));
                            view.plugins_state.page = PluginPage::Installed;
                            if view.plugins_state.target == target {
                                view.refresh_installed_plugins(false, cx);
                            }
                        }
                        Err(error) => {
                            view.plugins_state.status_message = None;
                            view.plugins_state.catalog_error = Some(format!("{error:#}"));
                        }
                    }
                    cx.notify();
                });
            }
        }));
        cx.notify();
    }

    fn plugins_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if appearance::terminal_shortcut(event, window, cx) {
            return;
        }
        let key = &event.keystroke;
        if key.key == "escape" {
            window.remove_window();
            let terminal = self.terminal_window;
            cx.defer(move |cx| {
                let _ = terminal.update(cx, |view, window, cx| {
                    window.activate_window();
                    view.focus_terminal(window, cx);
                });
            });
            cx.stop_propagation();
            return;
        }
        if key.key == "tab" {
            if key.modifiers.shift {
                window.focus_prev(cx);
            } else {
                window.focus_next(cx);
            }
            cx.stop_propagation();
            return;
        }

        if !self.plugins_search_focus.is_focused(window) {
            return;
        }

        cx.stop_propagation();
        let buf = &mut self.plugins_state.search_query;
        if key.key == "enter" {
            self.submit_browse_input(window, cx);
            return;
        } else if key.key == "backspace" {
            buf.pop();
        } else if ((cfg!(target_os = "macos") && key.modifiers.platform) || key.modifiers.control)
            && shortcuts::key(key) == "v"
        {
            if let Some(value) = cx.read_from_clipboard().and_then(|item| item.text()) {
                let cleaned = sanitize_paste_text(&value);
                if buf.len() + cleaned.len() <= MAX_SEARCH_INPUT_BYTES {
                    buf.push_str(&cleaned);
                }
            }
        } else if !key.modifiers.control && !key.modifiers.alt && !key.modifiers.platform {
            let value = key.key_char.as_deref().unwrap_or(&key.key);
            if value.len() == 1
                && buf.len() < MAX_SEARCH_INPUT_BYTES
                && value.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
            {
                buf.push_str(value);
            }
        }
        cx.notify();
    }

    fn plugins_ui(&self, window: &Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = cx.global::<Appearance>().palette();
        let targets = self.available_plugin_targets();
        let installed_count = self.plugins_state.installed.len();
        let pages = [
            (
                PluginPage::Installed,
                format!("Installed ({installed_count})"),
            ),
            (PluginPage::Browse, "Browse".to_owned()),
        ];
        let content = match self.plugins_state.page {
            PluginPage::Installed => self.plugins_installed_panel(cx),
            PluginPage::Browse => self.plugins_browse_panel(window, cx),
        };

        div()
            .id("plugins-window")
            .font(crate::desktop_font::with_symbols(".SystemUIFont"))
            .track_focus(&self.plugins_focus)
            .tab_group()
            .capture_key_down(cx.listener(Self::plugins_key_down))
            .flex()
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
                                button(
                                    format!("plugin-tab-{label}"),
                                    label,
                                    self.plugins_state.page == page,
                                )
                                .on_click(cx.listener(
                                    move |view, _, window, cx| {
                                        view.plugins_state.page = page;
                                        window.focus(&view.plugins_focus, cx);
                                        cx.notify();
                                    },
                                ))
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
                            .child(button("refresh-plugin-hosts", "↻", false).on_click(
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
                                let selected = self.plugins_state.target == target;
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
                    .when_some(self.plugins_state.status_message.clone(), |body, msg| {
                        body.child(notice_banner(msg, theme.panel, theme.accent, theme.text))
                    })
                    .child(content),
            )
    }

    fn plugins_installed_panel(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.global::<Appearance>().palette();
        let ui = self.session.as_ref().map(Session::ui);
        let local_connected = self.plugins_state.target == PluginTargetHost::Local
            && ui
                .as_ref()
                .is_some_and(|ui| ui.connected && !ui.direct_mode);
        let target_triple = match &self.plugins_state.target {
            PluginTargetHost::Local => current_plugin_target().ok().map(str::to_owned),
            _ => self
                .plugins_state
                .remote_info
                .as_ref()
                .map(|(_, _, triple)| triple.clone()),
        };

        let subtitle = match target_triple {
            Some(triple) => format!("{} · {}", self.plugins_state.target.label(), triple),
            None => self.plugins_state.target.label(),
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
                        .text_size(ui_px(12.))
                        .text_color(rgb(theme.muted))
                        .child(subtitle),
                ),
        );

        if self.plugins_state.installed_loading {
            return panel.child(
                div()
                    .text_size(ui_px(13.))
                    .text_color(rgb(theme.muted))
                    .child("Loading installed plugins…"),
            );
        }

        if let Some(error) = &self.plugins_state.installed_error {
            panel = panel.child(notice_banner(
                error.clone(),
                theme.panel,
                theme.attention,
                theme.text,
            ));
        }

        if self.plugins_state.installed.is_empty() {
            return panel.child(
                div()
                    .text_size(ui_px(13.))
                    .text_color(rgb(theme.muted))
                    .child("No plugins installed on this host. Switch to Browse to install one."),
            );
        }

        let open_actions: HashMap<String, (String, String)> = self
            .extensions
            .settings_entries()
            .iter()
            .map(|e| {
                (
                    e.plugin_id.clone(),
                    (e.open_label.clone(), e.action_id.clone()),
                )
            })
            .collect();
        let sandbox_statuses = if self.plugins_state.target == PluginTargetHost::Local {
            self.windows.sandbox_statuses()
        } else {
            HashMap::new()
        };

        panel.children(self.plugins_state.installed.iter().map(|record| {
            let plugin_id = record.id.clone();
            let plugin_name = record.name.clone();
            let enabled = record.enabled;
            let open_entry = open_actions.get(&record.id).cloned();
            let has_open = local_connected && enabled && open_entry.is_some();
            let has_user_actions = record.trust == PluginTrust::User;
            let expanded = self.plugins_state.expanded_plugins.contains(&record.id);

            let badge_text = if record.trust == PluginTrust::Bundled {
                Some("Built-in")
            } else if !enabled {
                Some("Disabled")
            } else {
                None
            };
            let sandbox_badge = sandbox_statuses.get(&record.id).map(|status| {
                let text_color = match status.mode {
                    corvid_extension_host::SandboxEnforceMode::Enforced => theme.accent,
                    corvid_extension_host::SandboxEnforceMode::Degraded
                    | corvid_extension_host::SandboxEnforceMode::Unsupported => theme.attention,
                };
                (status.badge_label(), text_color)
            });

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
                                .child(div().text_size(ui_px(14.)).child(record.name.clone()))
                                .child(
                                    div()
                                        .text_size(ui_px(12.))
                                        .text_color(rgb(theme.muted))
                                        .child(format!("v{}", record.version)),
                                )
                                .when_some(badge_text, |row, label| {
                                    row.child(pill_badge(
                                        label,
                                        theme.active_surface,
                                        theme.muted,
                                    ))
                                })
                                .when_some(sandbox_badge, |row, (label, text_color)| {
                                    row.child(pill_badge(
                                        label,
                                        theme.active_surface,
                                        text_color,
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
                                                    open_label,
                                                    true,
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
                                        actions
                                            .child(
                                                button(
                                                    format!("toggle-plugin-{toggle_id}"),
                                                    if enabled { "Disable" } else { "Enable" },
                                                    false,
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
                        .child(desc.clone()),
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
                        if !view.plugins_state.expanded_plugins.remove(&details_id) {
                            view.plugins_state.expanded_plugins.insert(details_id.clone());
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
                        record.id, record.publisher, scope_label
                    ))
                    .child(format!("Permissions: {perms}"));
                if !record.provides.is_empty() {
                    let provides: Vec<&str> = record.provides.iter().map(String::as_str).collect();
                    detail_col = detail_col.child(format!("Provides: {}", provides.join(", ")));
                }
                if !record.requires.is_empty() {
                    let requires: Vec<&str> = record.requires.iter().map(String::as_str).collect();
                    detail_col = detail_col.child(format!("Requires: {}", requires.join(", ")));
                }
                card = card.child(detail_col);
            }

            card
        }))
    }

    fn plugins_browse_panel(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let theme = cx.global::<Appearance>().palette();
        let raw_query = self.plugins_state.search_query.trim();
        let parsed_repo = parse_github_repo(raw_query).ok();
        let has_parsed_repo = parsed_repo.is_some();
        let is_first_party_repo = parsed_repo
            .as_ref()
            .is_some_and(|p| is_first_party_github_owner(&p.owner));
        let query_lower = raw_query.to_ascii_lowercase();
        let installed_versions: HashMap<&str, &str> = self
            .plugins_state
            .installed
            .iter()
            .map(|r| (r.id.as_str(), r.version.as_str()))
            .collect();

        let search_focused = self.plugins_search_focus.is_focused(window);
        let primary_label = if self.plugins_state.busy {
            "Installing…"
        } else if self.plugins_state.github_searching {
            "Searching…"
        } else if is_first_party_repo {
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
                        button("refresh-plugin-catalog", "Refresh", false).on_click(
                            cx.listener(|view, _, _, cx| view.refresh_plugin_catalog(cx)),
                        ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(ui_px(8.))
                    .child(
                        div()
                            .id("plugin-search-input")
                            .track_focus(&self.plugins_search_focus)
                            .flex()
                            .items_center()
                            .justify_between()
                            .flex_1()
                            .min_w_0()
                            .px(ui_px(10.))
                            .py(ui_px(8.))
                            .rounded_md()
                            .bg(rgb(theme.panel))
                            .border_1()
                            .border_color(rgb(if search_focused {
                                theme.accent
                            } else {
                                theme.border
                            }))
                            .text_size(ui_px(13.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(rgb(
                                        if self.plugins_state.search_query.is_empty() {
                                            theme.muted
                                        } else {
                                            theme.text
                                        },
                                    ))
                                    .child(if self.plugins_state.search_query.is_empty() {
                                        "Search first-party plugins or paste DosangGu/<repo> URL…"
                                            .to_owned()
                                    } else {
                                        self.plugins_state.search_query.clone()
                                    }),
                            )
                            .when(!self.plugins_state.search_query.is_empty(), |input| {
                                input.child(
                                    div()
                                        .id("clear-plugin-search")
                                        .px(ui_px(6.))
                                        .text_color(rgb(theme.muted))
                                        .cursor_pointer()
                                        .hover(|s| s.text_color(rgb(theme.text)))
                                        .child("×")
                                        .on_click(cx.listener(|view, _, window, cx| {
                                            view.plugins_state.search_query.clear();
                                            view.plugins_state.catalog_error = None;
                                            view.plugins_state.github_search_error = None;
                                            window.focus(&view.plugins_search_focus, cx);
                                            cx.notify();
                                        })),
                                )
                            })
                            .on_click(cx.listener(|view, _, window, cx| {
                                window.focus(&view.plugins_search_focus, cx);
                            })),
                    )
                    .child(
                        button("browse-submit", primary_label, true).on_click(cx.listener(
                            |view, _, window, cx| {
                                view.submit_browse_input(window, cx);
                            },
                        )),
                    ),
            );

        if let Some(error) = self
            .plugins_state
            .catalog_error
            .as_ref()
            .or(self.plugins_state.github_search_error.as_ref())
        {
            panel = panel.child(notice_banner(
                error.clone(),
                theme.panel,
                theme.attention,
                theme.text,
            ));
        }

        if let Some(parsed) = parsed_repo {
            if is_first_party_github_owner(&parsed.owner) {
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
                                .child(div().text_size(ui_px(14.)).child(slug))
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
                            button("install-parsed-repo", "Install", true).on_click(cx.listener(
                                move |view, _, window, cx| {
                                    view.install_plugin_from_repo(
                                        install_target.clone(),
                                        window,
                                        cx,
                                    );
                                },
                            )),
                        ),
                );
            } else {
                panel = panel.child(notice_banner(
                    format!(
                        "Third-party repository '{}' is disabled. Only first-party ({FIRST_PARTY_GITHUB_OWNER}/*) plugin repositories are currently allowed.",
                        parsed.slug()
                    ),
                    theme.panel,
                    theme.attention,
                    theme.text,
                ));
            }
        }

        if self.plugins_state.catalog_loading || self.plugins_state.github_searching {
            return panel.child(
                div()
                    .text_size(ui_px(13.))
                    .text_color(rgb(theme.muted))
                    .child("Searching plugins…"),
            );
        }

        let mut combined: Vec<&CatalogPluginEntry> = Vec::new();
        let mut seen_repos: HashSet<String> = HashSet::new();
        if let Some(index) = &self.plugins_state.catalog {
            for entry in &index.plugins {
                if seen_repos.insert(entry.repo.to_ascii_lowercase()) {
                    combined.push(entry);
                }
            }
        }
        for entry in &self.plugins_state.github_results {
            if seen_repos.insert(entry.repo.to_ascii_lowercase()) {
                combined.push(entry);
            }
        }

        let filtered: Vec<&CatalogPluginEntry> = combined
            .into_iter()
            .filter(|entry| {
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
                "No official plugins published yet. Paste a DosangGu/<repo> GitHub URL above, or click \"Search\" to check first-party plugins tagged corvid-plugin."
            } else {
                "No first-party catalog matches. Click \"Search\" to search DosangGu repositories tagged corvid-plugin, or paste a DosangGu/<repo> GitHub URL."
            };
            return panel.child(
                div()
                    .text_size(ui_px(13.))
                    .text_color(rgb(theme.muted))
                    .child(empty_hint),
            );
        }

        panel.children(filtered.into_iter().map(|entry| {
            let repo = entry.repo.clone();
            let scope_label = format_scope(&entry.scope);
            let installed_ver = installed_versions.get(entry.id.as_str()).copied();
            let action_label = match (installed_ver, entry.latest_version.as_deref()) {
                (Some(cur), Some(latest)) if cur != latest => format!("Update ({latest})"),
                (Some(cur), _) => format!("Reinstall ({cur})"),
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
                                .child(div().text_size(ui_px(14.)).child(entry.name.clone()))
                                .child(
                                    div()
                                        .text_size(ui_px(12.))
                                        .text_color(rgb(theme.muted))
                                        .child(format!("{} · {scope_label}", entry.repo)),
                                ),
                        )
                        .child(
                            button(format!("install-catalog-{}", entry.id), action_label, true)
                                .on_click(cx.listener(move |view, _, window, cx| {
                                    view.install_plugin_from_repo(repo.clone(), window, cx);
                                })),
                        ),
                )
                .child(
                    div()
                        .text_size(ui_px(13.))
                        .text_color(rgb(theme.muted))
                        .child(entry.description.clone()),
                )
        }))
    }
}

fn notice_banner(message: String, bg: u32, border: u32, text: u32) -> Div {
    div()
        .p(ui_px(10.))
        .rounded(px(6.))
        .bg(rgb(bg))
        .border_1()
        .border_color(rgb(border))
        .text_size(ui_px(13.))
        .text_color(rgb(text))
        .child(message)
}

fn pill_badge(label: impl Into<SharedString>, bg: u32, text: u32) -> Div {
    div()
        .px(ui_px(6.))
        .py(ui_px(2.))
        .rounded(px(4.))
        .bg(rgb(bg))
        .text_size(ui_px(11.))
        .text_color(rgb(text))
        .child(label.into())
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

fn format_scope(scope: &BTreeSet<PluginScope>) -> String {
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

fn format_install_confirmation(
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
        target.label(),
        package.repo,
        package.tag_name,
        package.manifest.id,
        format_scope(&package.manifest.scope),
        package.sha256,
        perms,
    )
}

fn sanitize_paste_text(raw: &str) -> String {
    raw.trim().chars().filter(|ch| !ch.is_control()).collect()
}

#[cfg(test)]
mod tests {
    use corvid_extension_host::{PluginManifest, PluginPermission, PluginScope};

    use super::*;

    #[test]
    fn sanitize_paste_text_strips_whitespace_and_control_chars() {
        assert_eq!(
            sanitize_paste_text("  https://github.com/DosangGu/corvid-sample\n\r\t "),
            "https://github.com/DosangGu/corvid-sample"
        );
        assert_eq!(sanitize_paste_text("a\x00b\nc"), "abc");
    }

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
                "permissions": ["read.agents", "ui.toolbar"]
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
        };
        assert_eq!(pkg.manifest.permissions.len(), 2);
        let text = format_install_confirmation(&pkg, &PluginTargetHost::Local);
        assert!(text.contains("Target host: Local"));
        assert!(text.contains("DosangGu/sample (v1.0.0)"));
        assert!(text.contains("read.agents, ui.toolbar"));
        assert!(text.contains(&"a".repeat(64)));
        let _ = PluginPermission::ReadAgents;
    }
}
