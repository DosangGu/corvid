use super::*;
use anyhow::Context as _;
use corvid_client::{DaemonInstallation, HostPlatform, RemoteHost};
use corvid_extension_host::{
    AGENT_DECK_PLUGIN_ID, CatalogPluginEntry, PluginInventoryRecord, PluginScope, PluginStoreState,
    PluginTrust, PreparedPluginPackage, RegistryIndex, builtin_agent_deck_manifest,
    current_plugin_target, default_plugin_dirs, download_and_verify_release, fetch_registry,
    install_verified_archive, list_installed_plugins, primary_user_plugins_dir, uninstall_plugin,
    validate_github_repo,
};
use gpui::{Bounds, TitlebarOptions, WeakEntity, WindowBounds, WindowOptions, px, size};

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
    catalog: Option<RegistryIndex>,
    catalog_loading: bool,
    catalog_error: Option<String>,
    search_query: String,
    repo_input: String,
    status_message: Option<String>,
    busy: bool,
    installed_task: Option<Task<()>>,
    catalog_task: Option<Task<()>>,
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
            catalog: None,
            catalog_loading: false,
            catalog_error: None,
            search_query: String::new(),
            repo_input: String::new(),
            status_message: None,
            busy: false,
            installed_task: None,
            catalog_task: None,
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
            .update(cx, |owner, cx| owner.plugins_ui(cx))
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
                    size(px(780.), px(600.)),
                    cx,
                ))),
                window_min_size: Some(size(px(600.), px(440.))),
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
        if self.plugins_state.target == target {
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

    fn toggle_plugin_enabled(&mut self, plugin_id: String, enable: bool, cx: &mut Context<Self>) {
        if self.plugins_state.busy {
            return;
        }
        let target = self.plugins_state.target.clone();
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

        let Some((platform, daemon, _)) = self.plugins_state.remote_info.clone() else {
            self.plugins_state.installed_error = Some("Remote host is not ready.".into());
            cx.notify();
            return;
        };
        self.plugins_state.busy = true;
        let verb = if enable { "enable" } else { "disable" };
        self.plugins_state.action_task = Some(cx.spawn(async move |view, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    compio::runtime::Runtime::new()?.block_on(async move {
                        remote
                            .run_plugin_command(
                                platform,
                                daemon,
                                &[verb, &plugin_id, "--json"],
                                None,
                            )
                            .await?;
                        Ok::<_, anyhow::Error>(())
                    })
                })
                .await;
            let _ = view.update(cx, |view, cx| {
                view.plugins_state.busy = false;
                match result {
                    Ok(()) => {
                        view.plugins_state.status_message = Some(format!(
                            "Updated plugin on {}.",
                            view.plugins_state.target.label()
                        ));
                        view.refresh_installed_plugins(false, cx);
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
        let detail = format!(
            "Remove '{}' ({}) from {}?",
            plugin_name,
            plugin_id,
            target.label()
        );
        let answer = window.prompt(
            PromptLevel::Warning,
            "Remove plugin?",
            Some(&detail),
            &["Remove", "Cancel"],
            cx,
        );
        self.plugins_state.action_task = Some(cx.spawn(async move |view, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let Some(remote) = target.to_remote_host() else {
                let _ = view.update(cx, |view, cx| {
                    match primary_user_plugins_dir()
                        .and_then(|dir| uninstall_plugin(&dir, &plugin_id))
                    {
                        Ok(_) => {
                            let _ = view.windows.reload_plugins(cx);
                            view.plugins_state.status_message =
                                Some(format!("Removed {plugin_id}."));
                            view.refresh_installed_plugins(false, cx);
                        }
                        Err(error) => {
                            view.plugins_state.installed_error = Some(format!("{error:#}"));
                        }
                    }
                    cx.notify();
                });
                return;
            };

            let remote_info = view
                .update(cx, |view, cx| {
                    view.plugins_state.busy = true;
                    cx.notify();
                    view.plugins_state.remote_info.clone()
                })
                .ok()
                .flatten();
            let Some((platform, daemon, _)) = remote_info else {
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
                        remote
                            .run_plugin_command(
                                platform,
                                daemon,
                                &["remove", &remove_id, "--json"],
                                None,
                            )
                            .await?;
                        Ok::<_, anyhow::Error>(())
                    })
                })
                .await;
            let _ = view.update(cx, |view, cx| {
                view.plugins_state.busy = false;
                match result {
                    Ok(()) => {
                        view.plugins_state.status_message = Some(format!(
                            "Removed {plugin_id} from {}.",
                            view.plugins_state.target.label()
                        ));
                        view.refresh_installed_plugins(false, cx);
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
        let repo = repo.trim().to_owned();
        if let Err(error) = validate_github_repo(&repo) {
            self.plugins_state.catalog_error = Some(format!("{error:#}"));
            cx.notify();
            return;
        }

        let target = self.plugins_state.target.clone();
        let target_triple = match &target {
            PluginTargetHost::Local => match current_plugin_target() {
                Ok(t) => t.to_owned(),
                Err(error) => {
                    self.plugins_state.catalog_error = Some(format!("{error:#}"));
                    cx.notify();
                    return;
                }
            },
            _ => match &self.plugins_state.remote_info {
                Some((_, _, triple)) => triple.clone(),
                None => {
                    self.plugins_state.catalog_error = Some(
                        "Connect or refresh the selected remote host before installing.".into(),
                    );
                    cx.notify();
                    return;
                }
            },
        };

        self.plugins_state.busy = true;
        self.plugins_state.catalog_error = None;
        self.plugins_state.status_message = Some(format!("Downloading & verifying {repo}…"));
        let window_handle = window.window_handle();

        self.plugins_state.action_task = Some(cx.spawn(async move |view, cx| {
            let prepared = cx
                .background_executor()
                .spawn(async move { download_and_verify_release(&repo, None, &target_triple) })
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
                let remote_info = view
                    .update(cx, |view, _| view.plugins_state.remote_info.clone())
                    .ok()
                    .flatten();
                let Some((platform, daemon, _)) = remote_info else {
                    let _ = view.update(cx, |view, cx| {
                        view.plugins_state.busy = false;
                        view.plugins_state.catalog_error = Some("Remote host is not ready.".into());
                        cx.notify();
                    });
                    return;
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
                            view.refresh_installed_plugins(false, cx);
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
                            view.refresh_installed_plugins(false, cx);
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

        let editing_search = self.plugins_search_focus.is_focused(window);
        let editing_repo = self.plugins_repo_focus.is_focused(window);
        if !editing_search && !editing_repo {
            return;
        }

        cx.stop_propagation();
        let target_buf = if editing_repo {
            &mut self.plugins_state.repo_input
        } else {
            &mut self.plugins_state.search_query
        };

        if key.key == "enter" && editing_repo {
            let repo = self.plugins_state.repo_input.clone();
            self.install_plugin_from_repo(repo, window, cx);
            return;
        } else if key.key == "backspace" {
            target_buf.pop();
        } else if ((cfg!(target_os = "macos") && key.modifiers.platform) || key.modifiers.control)
            && shortcuts::key(key) == "v"
        {
            if let Some(value) = cx.read_from_clipboard().and_then(|item| item.text()) {
                let cleaned = sanitize_paste_text(&value);
                if target_buf.len() + cleaned.len() <= 128 {
                    target_buf.push_str(&cleaned);
                }
            }
        } else if !key.modifiers.control && !key.modifiers.alt && !key.modifiers.platform {
            let value = key.key_char.as_deref().unwrap_or(&key.key);
            if value.len() == 1
                && target_buf.len() < 128
                && value.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
            {
                target_buf.push_str(value);
            }
        }
        cx.notify();
    }

    fn plugins_ui(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = cx.global::<Appearance>().palette();
        let targets = self.available_plugin_targets();
        let pages = [
            (PluginPage::Installed, "Installed"),
            (PluginPage::Browse, "Browse"),
        ];
        let content = match self.plugins_state.page {
            PluginPage::Installed => self.plugins_installed_panel(cx),
            PluginPage::Browse => self.plugins_browse_panel(cx),
        };

        div()
            .id("plugins-window")
            .font(crate::desktop_font::with_symbols(".SystemUIFont"))
            .track_focus(&self.plugins_focus)
            .tab_group()
            .capture_key_down(cx.listener(Self::plugins_key_down))
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(theme.background))
            .text_color(rgb(theme.text))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .flex_wrap()
                    .items_center()
                    .gap(ui_px(8.))
                    .px(ui_px(16.))
                    .py(ui_px(10.))
                    .bg(rgb(theme.panel))
                    .border_b_1()
                    .border_color(rgb(BORDER))
                    .child(
                        div()
                            .text_size(ui_px(13.))
                            .text_color(rgb(MUTED))
                            .child("Target host:"),
                    )
                    .children(targets.into_iter().map(|target| {
                        let selected = self.plugins_state.target == target;
                        let label = target.label();
                        let id = format!("plugin-host-{}", target.id_suffix());
                        button(id, label, selected).on_click(cx.listener(move |view, _, _, cx| {
                            view.select_plugin_target(target.clone(), cx);
                        }))
                    }))
                    .child(
                        button("refresh-plugin-hosts", "Refresh", false).on_click(cx.listener(
                            |view, _, _, cx| {
                                view.refresh_hosts(cx);
                                #[cfg(windows)]
                                view.refresh_wsl(cx);
                                view.refresh_installed_plugins(true, cx);
                            },
                        )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_none()
                            .w(ui_px(164.))
                            .p(ui_px(12.))
                            .gap(ui_px(6.))
                            .bg(rgb(theme.panel))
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
                    .child(
                        div()
                            .id("plugins-body")
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .overflow_y_scroll()
                            .p(ui_px(20.))
                            .gap(ui_px(14.))
                            .when_some(self.plugins_state.status_message.clone(), |body, msg| {
                                body.child(
                                    div()
                                        .p(ui_px(10.))
                                        .rounded(px(6.))
                                        .bg(rgb(theme.panel))
                                        .text_size(ui_px(13.))
                                        .child(msg),
                                )
                            })
                            .child(content),
                    ),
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

        let mut panel = div().flex().flex_col().gap(ui_px(12.)).child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(div().text_size(ui_px(18.)).child(format!(
                    "Installed on {}",
                    self.plugins_state.target.label()
                )))
                .when_some(target_triple, |hdr, triple| {
                    hdr.child(
                        div()
                            .text_size(ui_px(12.))
                            .text_color(rgb(MUTED))
                            .child(triple),
                    )
                }),
        );

        if self.plugins_state.installed_loading {
            return panel.child(
                div()
                    .text_size(ui_px(13.))
                    .text_color(rgb(MUTED))
                    .child("Loading installed plugins…"),
            );
        }

        if let Some(error) = &self.plugins_state.installed_error {
            panel = panel.child(
                div()
                    .p(ui_px(10.))
                    .rounded(px(6.))
                    .bg(rgb(theme.panel))
                    .text_size(ui_px(13.))
                    .text_color(rgb(MUTED))
                    .child(error.clone()),
            );
        }

        if self.plugins_state.installed.is_empty() {
            return panel.child(
                div()
                    .text_size(ui_px(13.))
                    .text_color(rgb(MUTED))
                    .child("No plugins installed on this host. Switch to Browse to install one."),
            );
        }

        let open_actions: std::collections::HashMap<String, (String, String)> = self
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

        panel.children(self.plugins_state.installed.iter().map(|record| {
            let trust = match record.trust {
                PluginTrust::Bundled => "Bundled",
                PluginTrust::User => "User",
            };
            let scope_label = format_scope(&record.scope);
            let perms: String = record
                .permissions
                .iter()
                .map(|p| p.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let status = if record.enabled {
                "Enabled"
            } else {
                "Disabled"
            };
            let plugin_id = record.id.clone();
            let plugin_name = record.name.clone();
            let enabled = record.enabled;
            let open_entry = open_actions.get(&record.id).cloned();

            div()
                .flex()
                .flex_col()
                .gap(ui_px(8.))
                .p(ui_px(12.))
                .rounded(px(6.))
                .bg(rgb(theme.panel))
                .border_1()
                .border_color(rgb(BORDER))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(ui_px(8.))
                        .child(
                            div()
                                .text_size(ui_px(14.))
                                .child(format!("{} v{}", record.name, record.version)),
                        )
                        .child(
                            div()
                                .text_size(ui_px(11.))
                                .text_color(rgb(MUTED))
                                .child(format!("{trust} · {scope_label} · {status}")),
                        ),
                )
                .child(
                    div()
                        .text_size(ui_px(12.))
                        .text_color(rgb(MUTED))
                        .child(format!("{} · by {}", record.id, record.publisher)),
                )
                .when_some(record.description.clone(), |card, desc| {
                    card.child(
                        div()
                            .text_size(ui_px(13.))
                            .text_color(rgb(MUTED))
                            .child(desc),
                    )
                })
                .when(!perms.is_empty(), |card| {
                    card.child(
                        div()
                            .text_size(ui_px(12.))
                            .text_color(rgb(MUTED))
                            .child(format!("Permissions: {perms}")),
                    )
                })
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(ui_px(8.))
                        .when(local_connected && enabled, |row| {
                            if let Some((open_label, action_id)) = open_entry {
                                let open_id = plugin_id.clone();
                                row.child(
                                    button(format!("open-plugin-{open_id}"), open_label, true)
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
                                row
                            }
                        })
                        .when(record.trust == PluginTrust::User, |row| {
                            let toggle_id = plugin_id.clone();
                            let remove_id = plugin_id.clone();
                            let remove_name = plugin_name.clone();
                            row.child(
                                button(
                                    format!("toggle-plugin-{toggle_id}"),
                                    if enabled { "Disable" } else { "Enable" },
                                    false,
                                )
                                .on_click(cx.listener(
                                    move |view, _, _, cx| {
                                        view.toggle_plugin_enabled(toggle_id.clone(), !enabled, cx);
                                    },
                                )),
                            )
                            .child(
                                button(format!("remove-plugin-{remove_id}"), "Remove", false)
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
        }))
    }

    fn plugins_browse_panel(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.global::<Appearance>().palette();
        let query = self.plugins_state.search_query.to_ascii_lowercase();
        let installed_versions: std::collections::HashMap<&str, &str> = self
            .plugins_state
            .installed
            .iter()
            .map(|r| (r.id.as_str(), r.version.as_str()))
            .collect();

        let mut panel = div()
            .flex()
            .flex_col()
            .gap(ui_px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_size(ui_px(18.)).child("Browse Plugins"))
                    .child(
                        button("refresh-plugin-catalog", "Refresh catalog", false).on_click(
                            cx.listener(|view, _, _, cx| view.refresh_plugin_catalog(cx)),
                        ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap(ui_px(8.))
                    .items_center()
                    .child(
                        div()
                            .id("plugin-repo-input")
                            .track_focus(&self.plugins_repo_focus)
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .p(ui_px(8.))
                            .rounded_md()
                            .bg(rgb(theme.panel))
                            .border_1()
                            .border_color(rgb(BORDER))
                            .text_size(ui_px(13.))
                            .child(if self.plugins_state.repo_input.is_empty() {
                                "GitHub owner/repo (e.g. DosangGu/corvid-sample-plugin)".into()
                            } else {
                                self.plugins_state.repo_input.clone()
                            })
                            .on_click(cx.listener(|view, _, window, cx| {
                                window.focus(&view.plugins_repo_focus, cx);
                            })),
                    )
                    .child(
                        button(
                            "install-direct-repo",
                            if self.plugins_state.busy {
                                "Working…"
                            } else {
                                "Install"
                            },
                            true,
                        )
                        .on_click(cx.listener(|view, _, window, cx| {
                            let repo = view.plugins_state.repo_input.clone();
                            view.install_plugin_from_repo(repo, window, cx);
                        })),
                    ),
            )
            .child(
                div()
                    .id("plugin-search-input")
                    .track_focus(&self.plugins_search_focus)
                    .p(ui_px(8.))
                    .rounded_md()
                    .bg(rgb(theme.panel))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .text_size(ui_px(13.))
                    .child(if self.plugins_state.search_query.is_empty() {
                        "Filter catalog plugins…".into()
                    } else {
                        self.plugins_state.search_query.clone()
                    })
                    .on_click(cx.listener(|view, _, window, cx| {
                        window.focus(&view.plugins_search_focus, cx);
                    })),
            );

        if let Some(error) = &self.plugins_state.catalog_error {
            panel = panel.child(
                div()
                    .p(ui_px(10.))
                    .rounded(px(6.))
                    .bg(rgb(theme.panel))
                    .text_size(ui_px(13.))
                    .text_color(rgb(MUTED))
                    .child(error.clone()),
            );
        }

        if self.plugins_state.catalog_loading {
            return panel.child(
                div()
                    .text_size(ui_px(13.))
                    .text_color(rgb(MUTED))
                    .child("Fetching plugin catalog…"),
            );
        }

        let Some(index) = &self.plugins_state.catalog else {
            return panel.child(
                div()
                    .text_size(ui_px(13.))
                    .text_color(rgb(MUTED))
                    .child("Catalog unavailable. You can still install any plugin directly via GitHub owner/repo above."),
            );
        };

        let filtered: Vec<&CatalogPluginEntry> = index
            .plugins
            .iter()
            .filter(|entry| {
                query.is_empty()
                    || entry.name.to_ascii_lowercase().contains(&query)
                    || entry.id.to_ascii_lowercase().contains(&query)
                    || entry.description.to_ascii_lowercase().contains(&query)
                    || entry.repo.to_ascii_lowercase().contains(&query)
            })
            .collect();

        if filtered.is_empty() {
            return panel.child(
                div()
                    .text_size(ui_px(13.))
                    .text_color(rgb(MUTED))
                    .child("No matching plugins in the catalog."),
            );
        }

        panel.children(filtered.into_iter().map(|entry| {
            let repo = entry.repo.clone();
            let scope_label = format_scope(&entry.scope);
            let perms: String = entry
                .permissions
                .iter()
                .map(|p| p.as_str())
                .collect::<Vec<_>>()
                .join(", ");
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
                .p(ui_px(12.))
                .rounded(px(6.))
                .bg(rgb(theme.panel))
                .border_1()
                .border_color(rgb(BORDER))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(ui_px(8.))
                        .child(div().text_size(ui_px(14.)).child(entry.name.clone()))
                        .child(
                            div()
                                .text_size(ui_px(11.))
                                .text_color(rgb(MUTED))
                                .child(format!("{} · {scope_label}", entry.repo)),
                        ),
                )
                .child(
                    div()
                        .text_size(ui_px(13.))
                        .text_color(rgb(MUTED))
                        .child(entry.description.clone()),
                )
                .when(!perms.is_empty(), |card| {
                    card.child(
                        div()
                            .text_size(ui_px(12.))
                            .text_color(rgb(MUTED))
                            .child(format!("Requested permissions: {perms}")),
                    )
                })
                .child(div().flex().child(
                    button(format!("install-catalog-{}", entry.id), action_label, true).on_click(
                        cx.listener(move |view, _, window, cx| {
                            view.install_plugin_from_repo(repo.clone(), window, cx);
                        }),
                    ),
                ))
        }))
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
                enabled: true,
                executable_present: true,
                description: manifest.contributions.settings.map(|s| s.description),
            },
        );
    }
    Ok(records)
}

fn format_scope(scope: &std::collections::BTreeSet<PluginScope>) -> String {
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
    use std::collections::BTreeSet;

    use corvid_extension_host::{PluginManifest, PluginPermission, PluginScope};

    use super::*;

    #[test]
    fn sanitize_paste_text_strips_whitespace_and_control_chars() {
        assert_eq!(
            sanitize_paste_text("  DosangGu/corvid-sample\n\r\t "),
            "DosangGu/corvid-sample"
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
