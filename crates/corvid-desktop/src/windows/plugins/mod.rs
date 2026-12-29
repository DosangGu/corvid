use std::collections::{HashMap, HashSet};

#[cfg(windows)]
use corvid_client::WslDistribution;
use corvid_client::{DaemonInstallation, HostPlatform, RemoteHost, SshAlias};
use corvid_extension_host::{
    AvailablePluginUpdate, CatalogPluginEntry, PluginInstallSource, PluginInventoryRecord,
    PluginKind, RegistryIndex,
};
use gpui::{
    App, AppContext, Context, FocusHandle, IntoElement, KeyDownEvent, Render, Subscription, Task,
    Window,
};

use crate::config::appearance;
use crate::ui::text_input::{InputFilter, TextInput, TextInputEvent, TextInputOptions};
use crate::windows::{DesktopWindows, WorkspaceOrigin};

mod actions;
mod views;

const MAX_SEARCH_INPUT_BYTES: usize = 256;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PluginPage {
    Installed,
    Browse,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PluginTargetHost {
    Local,
    Ssh(SshAlias),
    #[cfg(windows)]
    Wsl(WslDistribution),
}

impl PluginTargetHost {
    pub(super) fn label(&self) -> String {
        match self {
            Self::Local => "Local".into(),
            Self::Ssh(alias) => format!("SSH: {}", alias.as_str()),
            #[cfg(windows)]
            Self::Wsl(distro) => format!("WSL: {}", distro.as_str()),
        }
    }

    pub(super) fn id_suffix(&self) -> String {
        match self {
            Self::Local => "local".into(),
            Self::Ssh(alias) => format!("ssh-{}", alias.as_str()),
            #[cfg(windows)]
            Self::Wsl(distro) => format!("wsl-{}", distro.as_str()),
        }
    }

    pub(super) fn to_remote_host(&self) -> Option<RemoteHost> {
        match self {
            Self::Local => None,
            Self::Ssh(alias) => Some(RemoteHost::Ssh(alias.clone())),
            #[cfg(windows)]
            Self::Wsl(distro) => Some(RemoteHost::Wsl(distro.clone())),
        }
    }
}

pub(crate) struct PluginsState {
    pub(super) page: PluginPage,
    pub(super) target: PluginTargetHost,
    pub(super) remote_info: Option<(HostPlatform, DaemonInstallation, String)>,
    pub(super) installed: Vec<PluginInventoryRecord>,
    pub(super) installed_sources: HashMap<String, PluginInstallSource>,
    pub(super) updates: HashMap<String, AvailablePluginUpdate>,
    pub(super) updates_checking: bool,
    pub(super) installed_loading: bool,
    pub(super) installed_error: Option<String>,
    pub(super) expanded_plugins: HashSet<String>,
    pub(super) catalogs: Vec<(String, RegistryIndex)>,
    pub(super) catalog_loading: bool,
    pub(super) catalog_error: Option<String>,
    pub(super) github_results: Vec<CatalogPluginEntry>,
    pub(super) github_searching: bool,
    pub(super) github_search_error: Option<String>,
    pub(super) status_message: Option<String>,
    pub(super) busy: bool,
    pub(super) installed_task: Option<Task<()>>,
    pub(super) updates_task: Option<Task<()>>,
    pub(super) catalog_task: Option<Task<()>>,
    pub(super) github_search_task: Option<Task<()>>,
    pub(super) action_task: Option<Task<()>>,
}

impl Default for PluginsState {
    fn default() -> Self {
        Self {
            page: PluginPage::Installed,
            target: PluginTargetHost::Local,
            remote_info: None,
            installed: Vec::new(),
            installed_sources: HashMap::new(),
            updates: HashMap::new(),
            updates_checking: false,
            installed_loading: false,
            installed_error: None,
            expanded_plugins: HashSet::new(),
            catalogs: Vec::new(),
            catalog_loading: false,
            catalog_error: None,
            github_results: Vec::new(),
            github_searching: false,
            github_search_error: None,
            status_message: None,
            busy: false,
            installed_task: None,
            updates_task: None,
            catalog_task: None,
            github_search_task: None,
            action_task: None,
        }
    }
}

pub(crate) struct PluginsView {
    pub(super) state: PluginsState,
    pub(super) focus: FocusHandle,
    pub(super) search_input: gpui::Entity<TextInput>,
    _search_sub: Subscription,
    _origin_sub: Option<Subscription>,
    pub(super) windows: DesktopWindows,
    pub(super) origin: Option<WorkspaceOrigin>,
    ssh_hosts: Vec<SshAlias>,
    #[cfg(windows)]
    wsl_distros: Vec<WslDistribution>,
}

impl PluginsView {
    pub(crate) fn new(
        windows: DesktopWindows,
        origin: Option<WorkspaceOrigin>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        let search_input = cx.new(|cx| {
            TextInput::new(
                TextInputOptions {
                    placeholder: "Search plugins or paste GitHub owner/repo URL…".into(),
                    max_bytes: MAX_SEARCH_INPUT_BYTES,
                    filter: InputFilter::NoControl,
                    trim_on_paste: true,
                    clearable: true,
                    tab_stop: true,
                    ..Default::default()
                },
                window,
                cx,
            )
        });
        let _search_sub =
            cx.subscribe_in(
                &search_input,
                window,
                |view, _, event, window, cx| match event {
                    TextInputEvent::Changed { .. } => {
                        cx.notify();
                    }
                    TextInputEvent::Cleared => {
                        view.state.catalog_error = None;
                        view.state.github_search_error = None;
                        cx.notify();
                    }
                    TextInputEvent::Submit => {
                        view.submit_browse_input(window, cx);
                    }
                    TextInputEvent::Focus => {}
                },
            );
        window.focus(&focus, cx);
        let _origin_sub = origin
            .as_ref()
            .and_then(|o| o.view.upgrade())
            .map(|ws| cx.observe(&ws, |_, _, cx| cx.notify()));
        let mut view = Self {
            state: PluginsState::default(),
            focus,
            search_input,
            _search_sub,
            _origin_sub,
            windows,
            origin,
            ssh_hosts: Vec::new(),
            #[cfg(windows)]
            wsl_distros: Vec::new(),
        };
        view.refresh_hosts(cx);
        #[cfg(windows)]
        view.refresh_wsl(cx);
        view.refresh_installed_plugins(true, cx);
        view.refresh_plugin_catalog(cx);
        view
    }

    pub(crate) fn set_origin(&mut self, origin: Option<WorkspaceOrigin>, cx: &mut Context<Self>) {
        self._origin_sub = origin
            .as_ref()
            .and_then(|o| o.view.upgrade())
            .map(|ws| cx.observe(&ws, |_, _, cx| cx.notify()));
        self.origin = origin;
        self.refresh_hosts(cx);
        #[cfg(windows)]
        self.refresh_wsl(cx);
        cx.notify();
    }

    pub(super) fn live_origin(&self) -> Option<WorkspaceOrigin> {
        self.origin
            .as_ref()
            .filter(|o| o.view.upgrade().is_some())
            .cloned()
            .or_else(|| self.windows.fallback_workspace_origin())
    }

    fn refresh_hosts(&self, cx: &mut Context<Self>) {
        let task = cx
            .background_executor()
            .spawn(async { crate::connection::ssh_hosts::load() });
        cx.spawn(async move |view, cx| {
            let result = task.await;
            let _ = view.update(cx, |view, cx| {
                if let Ok(hosts) = result {
                    view.ssh_hosts = hosts;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    #[cfg(windows)]
    fn refresh_wsl(&self, cx: &mut Context<Self>) {
        let task = cx.background_executor().spawn(async {
            corvid_client::WslDistribution::list()
                .await
                .unwrap_or_default()
        });
        cx.spawn(async move |view, cx| {
            let distros = task.await;
            let _ = view.update(cx, |view, cx| {
                view.wsl_distros = distros;
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn available_plugin_targets(&self, cx: &App) -> Vec<PluginTargetHost> {
        let mut targets = vec![PluginTargetHost::Local];
        for alias in &self.ssh_hosts {
            let candidate = PluginTargetHost::Ssh(alias.clone());
            if !targets.contains(&candidate) {
                targets.push(candidate);
            }
        }
        #[cfg(windows)]
        for distro in &self.wsl_distros {
            let candidate = PluginTargetHost::Wsl(distro.clone());
            if !targets.contains(&candidate) {
                targets.push(candidate);
            }
        }
        if let Some(origin) = self.live_origin()
            && let Some(view) = origin.view.upgrade()
        {
            for dest in view.read(cx).ssh_destinations() {
                if let crate::terminal::session::Destination::Ssh(alias)
                | crate::terminal::session::Destination::DirectSsh(alias) = dest
                {
                    let candidate = PluginTargetHost::Ssh(alias);
                    if !targets.contains(&candidate) {
                        targets.push(candidate);
                    }
                }
            }
            #[cfg(windows)]
            for dest in view.read(cx).wsl_destinations() {
                if let crate::terminal::session::Destination::Wsl(distro)
                | crate::terminal::session::Destination::DirectWsl(distro) = dest
                {
                    let candidate = PluginTargetHost::Wsl(distro);
                    if !targets.contains(&candidate) {
                        targets.push(candidate);
                    }
                }
            }
        }
        targets
    }

    pub(super) fn invoke_plugin_action(
        &mut self,
        plugin_id: &str,
        action_id: &str,
        origin: corvid_extension_host::ActionOrigin,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target_window_id = self
            .live_origin()
            .map(|o| o.window.window_id())
            .unwrap_or_else(|| window.window_handle().window_id());
        let extensions = self.windows.plugin_snapshot().registry;
        if let Err(error) = extensions.authorize_action(plugin_id, origin) {
            drop(window.prompt(
                gpui::PromptLevel::Warning,
                "Could not run plugin action",
                Some(&format!("{error:#}")),
                &["OK"],
                cx,
            ));
            return;
        }
        if let Some(plugin) = extensions
            .plugins()
            .iter()
            .find(|plugin| plugin.manifest.id == plugin_id)
        {
            let auth = if plugin.manifest.kind.contains(&PluginKind::UiSurface) {
                extensions.authorize_surface(plugin_id)
            } else {
                Ok(())
            };
            if let Err(error) = auth.and_then(|()| {
                self.windows
                    .invoke_external_plugin_action(target_window_id, plugin, action_id, cx)
            }) {
                drop(window.prompt(
                    gpui::PromptLevel::Warning,
                    "Could not run plugin action",
                    Some(&format!("{error:#}")),
                    &["OK"],
                    cx,
                ));
            }
        }
    }

    pub(super) fn plugins_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if crate::config::shortcuts::is_windows_close_shortcut(&event.keystroke) {
            cx.stop_propagation();
            if !event.is_held {
                self.windows
                    .close_auxiliary_window(window, self.live_origin(), cx);
            }
            return;
        }
        if appearance::terminal_shortcut(event, window, cx) {
            return;
        }
        if self.search_input.read(cx).is_composing() {
            return;
        }
        let key = &event.keystroke;
        if key.key == "escape" {
            self.windows
                .close_auxiliary_window(window, self.live_origin(), cx);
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
        }
    }
}

impl Render for PluginsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        window.set_rem_size(cx.global::<appearance::Appearance>().rem_size());
        self.plugins_ui(window, cx)
    }
}
