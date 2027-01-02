use super::*;
use crate::workspace::chrome::toast::{ToastKind, ToastSource};
use corvid_protocol::ProtocolFault;
use corvid_protocol::wire::create_view::Target;
use corvid_protocol::wire::layout_node_state::Body as NodeBody;
use corvid_protocol::wire::{
    OpenPluginPane, PaneOpenTarget, PluginPaneCreate, PluginPaneOpened, SplitAxis, SplitPane,
    UpdatePluginPane,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum OpenPluginPanePlan {
    Reuse(ViewSelection),
    Create(Target),
}

fn find_pane_in_workspace(
    inventory: &Inventory,
    workspace_id: &str,
    pane_id: &str,
) -> Option<ViewSelection> {
    let workspace = inventory
        .workspaces
        .iter()
        .find(|ws| ws.workspace_id == workspace_id)?;
    for tab in &workspace.tabs {
        if tab
            .nodes
            .iter()
            .any(|node| matches!(&node.body, Some(NodeBody::PaneId(id)) if id == pane_id))
        {
            return Some(ViewSelection {
                workspace_id: workspace.workspace_id.clone(),
                tab_id: tab.tab_id.clone(),
                pane_id: pane_id.to_owned(),
            });
        }
    }
    None
}

fn find_plugin_pane_in_tab(
    tab: &corvid_protocol::wire::TabState,
    plugin_id: &str,
    view_kind: &str,
) -> Option<String> {
    for node in &tab.nodes {
        if let Some(NodeBody::PaneId(pane_id)) = &node.body
            && let Some(meta) = &node.plugin_pane
            && meta.plugin_id == plugin_id
            && meta.view_kind == view_kind
        {
            return Some(pane_id.clone());
        }
    }
    None
}

fn auto_split_axis_for_viewport(width: f32, height: f32) -> SplitAxis {
    if width >= 900.0 && width >= height * 1.15 {
        SplitAxis::Horizontal
    } else {
        SplitAxis::Vertical
    }
}

pub(super) fn resolve_open_plugin_pane_plan(
    inventory: &Inventory,
    selected: &ViewSelection,
    plugin_id: &str,
    view_kind: &str,
    target: PaneOpenTarget,
    source_pane_id: Option<&str>,
    auto_split_axis: SplitAxis,
) -> OpenPluginPanePlan {
    match target {
        PaneOpenTarget::NewTab => OpenPluginPanePlan::Create(Target::TabLabel(String::new())),
        PaneOpenTarget::SplitHorizontal | PaneOpenTarget::Unspecified => {
            OpenPluginPanePlan::Create(Target::SplitAxis(SplitAxis::Horizontal as i32))
        }
        PaneOpenTarget::SplitVertical => {
            OpenPluginPanePlan::Create(Target::SplitAxis(SplitAxis::Vertical as i32))
        }
        PaneOpenTarget::ReuseOrSplit => {
            if let Some(workspace) = inventory
                .workspaces
                .iter()
                .find(|ws| ws.workspace_id == selected.workspace_id)
            {
                if let Some(source_id) = source_pane_id
                    && let Some(source_sel) =
                        find_pane_in_workspace(inventory, &selected.workspace_id, source_id)
                {
                    if let Some(tab) = workspace
                        .tabs
                        .iter()
                        .find(|t| t.tab_id == source_sel.tab_id)
                        && let Some(existing_id) =
                            find_plugin_pane_in_tab(tab, plugin_id, view_kind)
                    {
                        return OpenPluginPanePlan::Reuse(ViewSelection {
                            workspace_id: workspace.workspace_id.clone(),
                            tab_id: tab.tab_id.clone(),
                            pane_id: existing_id,
                        });
                    }
                    return OpenPluginPanePlan::Create(Target::SplitPane(SplitPane {
                        pane_id: source_sel.pane_id,
                        axis: auto_split_axis as i32,
                    }));
                }

                if let Some(selected_tab) =
                    workspace.tabs.iter().find(|t| t.tab_id == selected.tab_id)
                    && let Some(existing_id) =
                        find_plugin_pane_in_tab(selected_tab, plugin_id, view_kind)
                {
                    return OpenPluginPanePlan::Reuse(ViewSelection {
                        workspace_id: workspace.workspace_id.clone(),
                        tab_id: selected_tab.tab_id.clone(),
                        pane_id: existing_id,
                    });
                }

                for tab in &workspace.tabs {
                    if let Some(existing_id) = find_plugin_pane_in_tab(tab, plugin_id, view_kind) {
                        return OpenPluginPanePlan::Reuse(ViewSelection {
                            workspace_id: workspace.workspace_id.clone(),
                            tab_id: tab.tab_id.clone(),
                            pane_id: existing_id,
                        });
                    }
                }
            }
            OpenPluginPanePlan::Create(Target::SplitAxis(auto_split_axis as i32))
        }
    }
}

impl WorkspaceView {
    pub(crate) fn invoke_plugin_action(
        &mut self,
        plugin_id: &str,
        action_id: &str,
        origin: corvid_extension_host::ActionOrigin,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_overlay(window, cx);
        let plugins = self.windows.plugin_snapshot();
        if let Err(err) = plugins.registry.authorize_action(plugin_id, origin) {
            self.set_error(
                crate::error_format::sanitize_desktop_message(&err.to_string()),
                cx,
            );
            return;
        }
        if let Some(plugin) = plugins
            .registry
            .plugins()
            .iter()
            .find(|p| p.manifest.id == plugin_id)
            .cloned()
        {
            if plugin
                .manifest
                .kind
                .contains(&corvid_extension_host::PluginKind::UiSurface)
                && let Err(err) = plugins.registry.authorize_surface(plugin_id)
            {
                self.set_error(
                    crate::error_format::sanitize_desktop_message(&err.to_string()),
                    cx,
                );
                return;
            }
            if let Err(err) = self.windows.invoke_external_plugin_action(
                window.window_handle().window_id(),
                &plugin,
                action_id,
                cx,
            ) {
                self.set_error(crate::error_format::format_desktop_error(&err), cx);
            }
        } else {
            self.set_error(
                format!("Plugin action '{plugin_id}:{action_id}' is not available."),
                cx,
            );
        }
    }

    pub(crate) fn open_plugin_pane_from_plugin(
        &mut self,
        plugin_id: String,
        req: OpenPluginPane,
        reply: std::sync::mpsc::SyncSender<Result<PluginPaneOpened, ProtocolFault>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.session.clone() else {
            let _ = reply.send(Err(ProtocolFault::new(
                "Offline",
                "workspace has no active session",
            )));
            return;
        };
        let ui = session.ui();
        if !ui.connected || ui.changing {
            let _ = reply.send(Err(ProtocolFault::new(
                "Busy",
                "workspace session is busy or disconnected",
            )));
            return;
        }
        if !ui.plugin_panes_supported {
            let _ = reply.send(Err(ProtocolFault::new(
                "UnsupportedCapability",
                "connected host does not support plugin panes",
            )));
            return;
        }
        let (Some(selected), Some(inventory)) = (ui.selected.as_ref(), ui.inventory.as_ref())
        else {
            let _ = reply.send(Err(ProtocolFault::new(
                "NotFound",
                "workspace layout is not ready",
            )));
            return;
        };
        let host_id = ui
            .host_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::nil().to_string());
        let snapshot = self.windows.plugin_snapshot();
        let default_title = snapshot
            .registry
            .plugins()
            .iter()
            .find(|p| p.manifest.id == plugin_id)
            .and_then(|p| {
                p.manifest
                    .contributions
                    .panes
                    .iter()
                    .find(|c| c.view_kind == req.view_kind)
            })
            .map(|c| c.title.clone());
        let resolved_title = req.title.clone().or(default_title);
        let target_mode = PaneOpenTarget::try_from(req.target).unwrap_or(PaneOpenTarget::NewTab);
        let viewport = window.viewport_size();
        let auto_split_axis =
            auto_split_axis_for_viewport(f32::from(viewport.width), f32::from(viewport.height));
        let source_pane_id = req.source_pane_id.as_deref().filter(|id| !id.is_empty());

        match resolve_open_plugin_pane_plan(
            inventory,
            selected,
            &plugin_id,
            &req.view_kind,
            target_mode,
            source_pane_id,
            auto_split_axis,
        ) {
            OpenPluginPanePlan::Reuse(existing) => {
                if req.title.is_some() || req.state_json.is_some() {
                    session.update_plugin_pane(UpdatePluginPane {
                        expected_view_revision: None,
                        location: Some(existing.clone()),
                        title: req.title,
                        state_json: req.state_json,
                        clear_title: false,
                        clear_state_json: false,
                        status_summary: None,
                        clear_status_summary: false,
                    });
                }
                if req.focus {
                    self.clear_overlays(cx);
                    window.activate_window();
                    if ui.selected.as_ref() != Some(&existing) {
                        self.select(existing.clone(), false, window, cx);
                    } else {
                        self.focus_terminal(window, cx);
                    }
                }
                let _ = reply.send(Ok(PluginPaneOpened {
                    pane_id: existing.pane_id,
                    tab_id: existing.tab_id,
                    workspace_id: existing.workspace_id,
                    host_id,
                }));
            }
            OpenPluginPanePlan::Create(target) => {
                let restore_selection = (!req.focus).then(|| selected.clone());
                let window_handle = self.terminal_window;
                if req.focus {
                    self.clear_overlays(cx);
                    window.activate_window();
                }
                let rx = session.create_plugin_pane(
                    target,
                    PluginPaneCreate {
                        plugin_id,
                        view_kind: req.view_kind,
                        title: resolved_title,
                        state_json: req.state_json,
                    },
                );
                cx.spawn(async move |_, cx| {
                    let result = rx.await;
                    let restore_target = if matches!(result, Ok(Ok(_))) {
                        restore_selection
                    } else {
                        None
                    };
                    let outcome = match result {
                        Ok(Ok(selection)) => Ok(PluginPaneOpened {
                            pane_id: selection.pane_id,
                            tab_id: selection.tab_id,
                            workspace_id: selection.workspace_id,
                            host_id,
                        }),
                        Ok(Err(fault)) => Err(fault),
                        Err(_) => Err(ProtocolFault::new(
                            "Offline",
                            "session ended before creating plugin pane",
                        )),
                    };
                    let _ = reply.send(outcome);
                    if let Some(restore) = restore_target {
                        let _ = window_handle.update(cx, |view, window, cx| {
                            view.select(restore, false, window, cx);
                        });
                    }
                })
                .detach();
            }
        }
    }

    pub(crate) fn focus_plugin_pane_selection(
        &mut self,
        target: ViewSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_overlays(cx);
        window.activate_window();
        let selected_matches =
            self.session.as_ref().and_then(|s| s.ui().selected).as_ref() == Some(&target);
        if !selected_matches {
            self.select(target, false, window, cx);
        } else {
            self.focus_terminal(window, cx);
        }
    }

    pub(in crate::workspace) fn run_mcp_setup(
        &mut self,
        agent: &'static str,
        title: &'static str,
        connect: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_overlay(window, cx);
        let subcmd = if connect { "install" } else { "uninstall" };
        let target = self.current_daemon_endpoint();
        let view = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let outcome: Result<String, String> = cx
                .background_executor()
                .spawn(async move {
                    match target {
                        Some((
                            endpoint @ (corvid_client::ControlEndpoint::Ssh(_)
                            | corvid_client::ControlEndpoint::Wsl(_)),
                            label,
                        )) => {
                            let remote = match endpoint {
                                corvid_client::ControlEndpoint::Ssh(alias) => {
                                    corvid_client::RemoteHost::Ssh(alias)
                                }
                                corvid_client::ControlEndpoint::Wsl(distro) => {
                                    corvid_client::RemoteHost::Wsl(distro)
                                }
                                corvid_client::ControlEndpoint::Local(_) => unreachable!(),
                            };
                            compio::runtime::Runtime::new()
                                .map_err(|e| format!("{e:#}"))?
                                .block_on(async move {
                                    let (platform, daemon, _) = remote
                                        .probe_plugin_host()
                                        .await
                                        .map_err(|e| format!("{e:#}"))?;
                                    let out = remote
                                        .run_mcp_command(platform, daemon, &[subcmd, agent])
                                        .await
                                        .map_err(|e| format!("{e:#}"))?;
                                    let msg = String::from_utf8_lossy(&out).trim().to_owned();
                                    Ok(if msg.is_empty() {
                                        format!("{title} ({label})")
                                    } else {
                                        msg
                                    })
                                })
                        }
                        _ => {
                            let current = std::env::current_exe().ok();
                            let exe = resolve_local_corvid_executable(current.as_deref());
                            let output = std::process::Command::new(&exe)
                                .args(["mcp", subcmd, agent])
                                .output()
                                .map_err(|e| format!("failed to launch {}: {e}", exe.display()))?;
                            if !output.status.success() {
                                let err_msg = String::from_utf8_lossy(&output.stderr);
                                let out_msg = String::from_utf8_lossy(&output.stdout);
                                let detail = if !err_msg.trim().is_empty() {
                                    err_msg.trim()
                                } else {
                                    out_msg.trim()
                                };
                                return Err(if detail.is_empty() {
                                    format!("{title} failed")
                                } else {
                                    detail.to_owned()
                                });
                            }
                            let msg = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                            Ok(if msg.is_empty() {
                                title.to_owned()
                            } else {
                                msg
                            })
                        }
                    }
                })
                .await;
            let _ = view.update(cx, |this, cx| match outcome {
                Ok(msg) => {
                    this.show_toast(msg, ToastKind::Info, ToastSource::LocalError, cx);
                }
                Err(err) => {
                    this.set_error(err, cx);
                }
            });
        })
        .detach();
    }

    pub(in crate::workspace) fn run_install_stream_deck_plugin(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_overlay(window, cx);
        let downloads_dir = self.windows.state_dir().join("downloads");
        let plugins = self.windows.plugin_snapshot();
        let ai_agents_installed = plugins
            .registry
            .plugins()
            .iter()
            .any(|plugin| plugin.manifest.id == "corvid.ai-agents");
        self.show_toast(
            "Downloading Stream Deck plugin…".to_owned(),
            ToastKind::Info,
            ToastSource::LocalError,
            cx,
        );
        let view = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let outcome: Result<String, String> = cx
                .background_executor()
                .spawn(async move {
                    let bundle = corvid_extension_host::download_and_verify_stream_deck_release(
                        corvid_extension_host::DEFAULT_STREAM_DECK_REPO,
                    )
                    .map_err(|err| format!("{err:#}"))?;
                    let path = write_stream_deck_bundle(&downloads_dir, &bundle.asset_name, &bundle.bytes)
                        .map_err(|err| format!("{err:#}"))?;
                    open_file_with_os(&path).map_err(|err| {
                        format!(
                            "Downloaded to {}, but failed to launch Stream Deck installer: {err}. Open the file manually after installing Elgato Stream Deck or OpenDeck.",
                            path.display()
                        )
                    })?;
                    let message = if ai_agents_installed {
                        format!("Opened Stream Deck plugin v{} installer.", bundle.version)
                    } else {
                        format!(
                            "Opened Stream Deck plugin v{} installer. Enable the AI Agents plugin in Corvid Plugins to connect.",
                            bundle.version
                        )
                    };
                    Ok(message)
                })
                .await;
            let _ = view.update(cx, |this, cx| match outcome {
                Ok(msg) => {
                    this.show_toast(msg, ToastKind::Info, ToastSource::LocalError, cx);
                }
                Err(err) => {
                    this.set_error(
                        crate::error_format::sanitize_desktop_message(&err),
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    pub(crate) fn open_file_in_viewer(
        &mut self,
        req: crate::terminal::view::FileLinkOpenRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(session) = self.session.clone() else {
            return false;
        };
        let ui = session.ui();
        if !ui.connected || ui.changing || !ui.plugin_panes_supported {
            return false;
        }
        let Some(selected) = ui.selected.as_ref() else {
            return false;
        };
        let Ok(workspace_id) = uuid::Uuid::parse_str(&selected.workspace_id) else {
            return false;
        };
        let host_id = ui
            .host_id
            .as_deref()
            .and_then(|raw| uuid::Uuid::parse_str(raw).ok());
        let snapshot = self.windows.plugin_snapshot();
        let Some((plugin, pane_contrib)) = snapshot.registry.file_viewer_pane() else {
            return false;
        };
        let plugin_id = plugin.manifest.id.clone();
        let view_kind = pane_contrib.view_kind.clone();
        let state = corvid_extension_host::FileViewerState {
            host_id,
            workspace_id,
            path: req.path.clone(),
            start_line: req.start_line,
            end_line: req.end_line,
            source_uri: req.source_uri,
        };
        let Ok(state_json) = serde_json::to_string(&state) else {
            return false;
        };
        if !corvid_protocol::valid_plugin_pane_state_json(&state_json) {
            return false;
        }
        let title = file_viewer_tab_title(&req.path);
        let (reply_tx, _reply_rx) = std::sync::mpsc::sync_channel(1);
        self.open_plugin_pane_from_plugin(
            plugin_id,
            OpenPluginPane {
                view_kind,
                title,
                state_json: Some(state_json),
                target: PaneOpenTarget::ReuseOrSplit as i32,
                host_id: host_id.map(|id| id.to_string()),
                workspace_id: Some(workspace_id.to_string()),
                focus: true,
                source_pane_id: Some(selected.pane_id.clone()),
                target_plugin_id: None,
            },
            reply_tx,
            window,
            cx,
        );
        true
    }
}

fn file_viewer_tab_title(path: &str) -> Option<String> {
    let base = path
        .rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or(path);
    let cleaned = corvid_core::layout::clean_title(base);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut out = String::new();
    for ch in trimmed.chars() {
        if out.len() + ch.len_utf8() > corvid_protocol::MAX_PLUGIN_PANE_TITLE_BYTES {
            break;
        }
        out.push(ch);
    }
    corvid_protocol::valid_plugin_pane_title(&out).then_some(out)
}

fn resolve_local_corvid_executable(current_exe: Option<&std::path::Path>) -> std::path::PathBuf {
    if let Some(dir) = current_exe.and_then(|p| p.parent()) {
        let name = if cfg!(windows) {
            "corvid.exe"
        } else {
            "corvid"
        };
        let sibling = dir.join(name);
        if sibling.is_file() {
            return sibling;
        }
    }
    std::path::PathBuf::from("corvid")
}

fn write_stream_deck_bundle(
    dir: &std::path::Path,
    asset_name: &str,
    bytes: &[u8],
) -> anyhow::Result<std::path::PathBuf> {
    let valid_name = !asset_name.is_empty()
        && !asset_name.contains('/')
        && !asset_name.contains('\\')
        && !asset_name.contains("..")
        && asset_name.ends_with(corvid_extension_host::STREAM_DECK_ASSET_SUFFIX);
    anyhow::ensure!(
        valid_name,
        "invalid Stream Deck bundle filename: {asset_name}"
    );
    std::fs::create_dir_all(dir)?;
    let destination = dir.join(asset_name);
    let tmp_path = dir.join(format!(".{asset_name}.tmp"));
    std::fs::write(&tmp_path, bytes)?;
    std::fs::rename(&tmp_path, &destination)?;
    Ok(destination)
}

fn open_file_with_os(path: &std::path::Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt as _;
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        let verb: Vec<u16> = std::ffi::OsStr::new("open")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let file: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let result = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if (result as isize) > 32 {
            Ok(())
        } else {
            Err(format!("ShellExecuteW returned code {}", result as isize))
        }
    }
    #[cfg(target_os = "macos")]
    {
        let status = std::process::Command::new("open")
            .arg(path)
            .status()
            .map_err(|err| err.to_string())?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("open exited with {status}"))
        }
    }
    #[cfg(target_os = "linux")]
    {
        let status = std::process::Command::new("xdg-open")
            .arg(path)
            .status()
            .map_err(|err| err.to_string())?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("xdg-open exited with {status}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvid_protocol::wire::{LayoutNodeState, PluginPaneState};

    #[test]
    fn resolve_open_plugin_pane_plan_handles_all_targets_and_reuse() {
        let inventory = Inventory {
            workspaces: vec![WorkspaceState {
                workspace_id: "w1".into(),
                label: "Work".into(),
                tabs: vec![
                    TabState {
                        tab_id: "t1".into(),
                        label: "Term".into(),
                        manual_name: None,
                        nodes: vec![LayoutNodeState {
                            title: "Shell".into(),
                            body: Some(NodeBody::PaneId("p1".into())),
                            ..Default::default()
                        }],
                    },
                    TabState {
                        tab_id: "t2".into(),
                        label: "Reader".into(),
                        manual_name: None,
                        nodes: vec![LayoutNodeState {
                            title: "Code Reader".into(),
                            body: Some(NodeBody::PaneId("p2".into())),
                            plugin_pane: Some(PluginPaneState {
                                plugin_id: "corvid.code-reader".into(),
                                view_kind: "code_reader".into(),
                                state_json: None,
                                status_summary: None,
                            }),
                            ..Default::default()
                        }],
                    },
                ],
            }],
            ..Default::default()
        };
        let selected = ViewSelection {
            workspace_id: "w1".into(),
            tab_id: "t1".into(),
            pane_id: "p1".into(),
        };

        assert_eq!(
            resolve_open_plugin_pane_plan(
                &inventory,
                &selected,
                "corvid.code-reader",
                "code_reader",
                PaneOpenTarget::NewTab,
                None,
                SplitAxis::Horizontal,
            ),
            OpenPluginPanePlan::Create(Target::TabLabel(String::new()))
        );
        assert_eq!(
            resolve_open_plugin_pane_plan(
                &inventory,
                &selected,
                "corvid.code-reader",
                "code_reader",
                PaneOpenTarget::SplitHorizontal,
                None,
                SplitAxis::Horizontal,
            ),
            OpenPluginPanePlan::Create(Target::SplitAxis(SplitAxis::Horizontal as i32))
        );
        assert_eq!(
            resolve_open_plugin_pane_plan(
                &inventory,
                &selected,
                "corvid.code-reader",
                "code_reader",
                PaneOpenTarget::SplitVertical,
                None,
                SplitAxis::Horizontal,
            ),
            OpenPluginPanePlan::Create(Target::SplitAxis(SplitAxis::Vertical as i32))
        );
        assert_eq!(
            resolve_open_plugin_pane_plan(
                &inventory,
                &selected,
                "corvid.code-reader",
                "code_reader",
                PaneOpenTarget::ReuseOrSplit,
                None,
                SplitAxis::Horizontal,
            ),
            OpenPluginPanePlan::Reuse(ViewSelection {
                workspace_id: "w1".into(),
                tab_id: "t2".into(),
                pane_id: "p2".into(),
            })
        );
        assert_eq!(
            resolve_open_plugin_pane_plan(
                &inventory,
                &selected,
                "corvid.code-reader",
                "file_viewer",
                PaneOpenTarget::ReuseOrSplit,
                None,
                SplitAxis::Horizontal,
            ),
            OpenPluginPanePlan::Create(Target::SplitAxis(SplitAxis::Horizontal as i32))
        );
        assert_eq!(
            resolve_open_plugin_pane_plan(
                &inventory,
                &selected,
                "corvid.code-reader",
                "code_reader",
                PaneOpenTarget::ReuseOrSplit,
                Some("p1"),
                SplitAxis::Vertical,
            ),
            OpenPluginPanePlan::Create(Target::SplitPane(SplitPane {
                pane_id: "p1".into(),
                axis: SplitAxis::Vertical as i32,
            }))
        );
        assert_eq!(
            auto_split_axis_for_viewport(1280.0, 800.0),
            SplitAxis::Horizontal
        );
        assert_eq!(
            auto_split_axis_for_viewport(700.0, 900.0),
            SplitAxis::Vertical
        );
    }

    #[test]
    fn resolve_local_corvid_executable_prefers_sibling_binary() {
        let dir = tempfile::tempdir().unwrap();
        let desktop = dir.path().join(if cfg!(windows) {
            "corvid-desktop.exe"
        } else {
            "corvid-desktop"
        });
        let cli = dir.path().join(if cfg!(windows) {
            "corvid.exe"
        } else {
            "corvid"
        });
        std::fs::write(&desktop, []).unwrap();
        assert_eq!(
            resolve_local_corvid_executable(Some(&desktop)),
            std::path::PathBuf::from("corvid")
        );
        std::fs::write(&cli, []).unwrap();
        assert_eq!(resolve_local_corvid_executable(Some(&desktop)), cli);
    }

    #[test]
    fn write_stream_deck_bundle_rejects_traversal_and_writes_safely() {
        let dir = tempfile::tempdir().unwrap();
        assert!(write_stream_deck_bundle(dir.path(), "../evil.streamDeckPlugin", b"x").is_err());
        assert!(write_stream_deck_bundle(dir.path(), "sub/file.streamDeckPlugin", b"x").is_err());
        assert!(write_stream_deck_bundle(dir.path(), "file.exe", b"x").is_err());

        let path = write_stream_deck_bundle(
            dir.path(),
            "app.corvid.streamdeck-0.1.0.streamDeckPlugin",
            b"bundle-bytes",
        )
        .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"bundle-bytes");
    }

    #[test]
    fn palette_ranks_install_stream_deck_plugin_command() {
        use super::super::overlays::navigation::Command;
        use corvid_core::navigation::rank_commands;

        let cmd = Command::InstallStreamDeckPlugin;
        assert_eq!(cmd.category(), "App");
        assert_eq!(cmd.label(), "Install Stream Deck plugin");
        assert_eq!(cmd.palette_id(), "core:install-stream-deck-plugin");

        let ranked = rank_commands(
            vec![Command::Plugins, cmd],
            "stream deck",
            &[],
            |item| std::borrow::Cow::Owned(item.palette_id()),
            Command::category,
            Command::label,
        );
        assert_eq!(
            ranked.first().map(|r| r.item.palette_id()),
            Some("core:install-stream-deck-plugin".to_owned())
        );
    }
}
