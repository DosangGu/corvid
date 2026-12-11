use std::path::PathBuf;

use corvid_core::layout::Location;
use corvid_protocol::wire::{
    AgentRestoreMode, PaneRestoreResult, PaneRestoreStatus, RestoreWorkspace, WorkspaceRestored,
};
use uuid::Uuid;

use super::{Launch, ProtocolFault, Registry, Reply, Workspaces};
use crate::executor::{blocking, spawn};
use crate::metadata::SavedSession;
use crate::projection;
use crate::provider_registry::ProviderRegistry;
use crate::terminal::TerminalHandle;

pub(super) struct Attempt {
    request: String,
    result: PaneRestoreResult,
}

impl Attempt {
    pub(super) fn is_failed(&self) -> bool {
        self.result.status() == PaneRestoreStatus::Failed
    }
}

impl Workspaces {
    /// Inspect, launch, or retry verified saved coding-agent conversations in a workspace.
    /// Reservation and launch decisions are atomic with ordinary pane operations, while
    /// the bounded background attempt belongs to the daemon rather than the requesting socket.
    pub(crate) async fn restore_workspace(
        &self,
        request: &RestoreWorkspace,
        request_id: &str,
    ) -> Reply<WorkspaceRestored> {
        let invalid =
            || ProtocolFault::new("InvalidMessage", "invalid workspace restoration request");
        let workspace = parse_id(&request.workspace_id).ok_or_else(invalid)?;
        let pane = request
            .pane_id
            .as_deref()
            .map(|id| parse_id(id).ok_or_else(invalid))
            .transpose()?;
        let mode = AgentRestoreMode::try_from(request.mode).map_err(|_| invalid())?;
        if mode == AgentRestoreMode::Unspecified {
            return Err(invalid());
        }
        let request_id = request_id.to_owned();
        self.transaction(move |registry, workspaces| {
            registry.sweep();
            let layout = registry.metadata.layout();
            let locations: Vec<_> = layout
                .locations()
                .filter(|location| {
                    location.workspace == workspace && pane.is_none_or(|pane| location.pane == pane)
                })
                .collect();
            if locations.is_empty() {
                return Err(super::target_gone());
            }
            let mut panes = Vec::with_capacity(locations.len());
            for location in locations {
                let mut result = registry.restore_result(location);
                let status = result.status();
                let duplicate = registry
                    .restores
                    .get(&location.pane)
                    .is_some_and(|attempt| attempt.request == request_id);
                let start = !duplicate
                    && match mode {
                        AgentRestoreMode::Resume => status == PaneRestoreStatus::Available,
                        AgentRestoreMode::Retry => matches!(
                            status,
                            PaneRestoreStatus::Available | PaneRestoreStatus::Failed
                        ),
                        _ => false,
                    };
                if start {
                    let prepared = registry
                        .check_not_closing(location)
                        .and_then(|()| {
                            prepare_launch(
                                registry.metadata.saved_session(location.pane),
                                registry.agents.providers(),
                            )
                        })
                        .and_then(|launch| {
                            workspaces
                                .reserve_slot(registry, location, true)
                                .map(|terminal| (launch, terminal))
                        });
                    match prepared {
                        Ok((launch, terminal)) => {
                            result = pane_result(location, PaneRestoreStatus::Starting);
                            registry.restores.insert(
                                location.pane,
                                Attempt {
                                    request: request_id.clone(),
                                    result: result.clone(),
                                },
                            );
                            let workspaces = workspaces.clone();
                            let task = spawn(async move {
                                workspaces.run_restore(location, terminal, launch).await;
                            });
                            registry.retired.push(task);
                        }
                        Err(error) => {
                            result = failed(location, error);
                            registry.restores.insert(
                                location.pane,
                                Attempt {
                                    request: request_id.clone(),
                                    result: result.clone(),
                                },
                            );
                        }
                    }
                }
                panes.push(result);
            }
            Ok(WorkspaceRestored { panes })
        })
        .await
    }

    async fn run_restore(&self, location: Location, terminal: TerminalHandle, launch: Launch) {
        let directory_exists = {
            let cwd = launch.cwd.clone();
            blocking(move || cwd.is_some_and(|cwd| cwd.is_absolute() && cwd.is_dir()))
                .await
                .unwrap_or(false)
        };
        let result = if !directory_exists {
            failed(location, resume_directory_unavailable())
        } else {
            match terminal.restore(launch).await {
                Ok(id) => {
                    let mut result = pane_result(location, PaneRestoreStatus::Resumed);
                    result.terminal_id = Some(id.to_string());
                    result
                }
                Err(error) => failed(location, error),
            }
        };
        let succeeded = result.status() == PaneRestoreStatus::Resumed;
        self.registry
            .request(move |registry| {
                if let Some(slot) = registry.slots.get_mut(&location.pane) {
                    slot.reserved = false;
                }
                if let Some(attempt) = registry.restores.get_mut(&location.pane) {
                    attempt.result = result;
                }
                if !succeeded {
                    registry.sweep();
                }
            })
            .await;
    }
}

impl Registry {
    pub(super) fn attach_recovery(&self, location: Location) -> Option<PaneRestoreResult> {
        let pane = self.restore_result(location);
        matches!(
            pane.status(),
            PaneRestoreStatus::Available | PaneRestoreStatus::Starting | PaneRestoreStatus::Failed
        )
        .then_some(pane)
    }

    fn restore_result(&self, location: Location) -> PaneRestoreResult {
        let attempt = self.restores.get(&location.pane);
        if let Some(attempt) =
            attempt.filter(|attempt| attempt.result.status() == PaneRestoreStatus::Starting)
        {
            return attempt.result.clone();
        }
        if self.has_live_at(location) {
            let mut result = pane_result(location, PaneRestoreStatus::Existing);
            result.terminal_id = self
                .terminals
                .iter()
                .find_map(|(id, current)| (*current == location).then(|| id.to_string()));
            if let Some(attempt) = attempt.filter(|attempt| {
                attempt.result.status() == PaneRestoreStatus::Resumed
                    && attempt.result.terminal_id == result.terminal_id
            }) {
                return attempt.result.clone();
            }
            return result;
        }
        if let Some(attempt) =
            attempt.filter(|attempt| attempt.result.status() == PaneRestoreStatus::Failed)
        {
            return attempt.result.clone();
        }
        match self.metadata.saved_session(location.pane) {
            None => pane_result(location, PaneRestoreStatus::Empty),
            Some(saved) if saved.verified => {
                let provider_id = saved.resolved_provider_id();
                match self
                    .agents
                    .providers()
                    .resume_argv(&provider_id, &saved.key.provider_session_id)
                {
                    Ok(_) => pane_result(location, PaneRestoreStatus::Available),
                    Err(error) => failed(location, error),
                }
            }
            Some(_) => failed(
                location,
                ProtocolFault::new(
                    "SessionUnverified",
                    "the last conversation transition could not be verified; open a shell to choose the session",
                ),
            ),
        }
    }
}

fn prepare_launch(saved: Option<SavedSession>, providers: &ProviderRegistry) -> Reply<Launch> {
    let saved = saved
        .filter(|saved| saved.verified && saved.key.has_valid_id())
        .ok_or_else(|| {
            ProtocolFault::new(
                "SessionUnverified",
                "no verified saved conversation is available for this pane",
            )
        })?;
    let provider_id = saved.resolved_provider_id();
    let (program, argv, display_name) =
        providers.resume_argv(&provider_id, &saved.key.provider_session_id)?;
    let cwd = saved
        .cwd
        .as_ref()
        .and_then(|cwd| crate::platform::decode_os_string(&cwd.path))
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(resume_directory_unavailable)?;
    Ok(Launch {
        argv,
        cwd: Some(cwd),
        provider: provider_id.into_known_provider(),
        provider_program: Some(program),
        provider_label: Some(display_name),
        if_empty: true,
    })
}

fn resume_directory_unavailable() -> ProtocolFault {
    ProtocolFault::new(
        "ResumeDirectoryUnavailable",
        "the saved session directory is unavailable on the daemon host; restore it or open a shell",
    )
}

fn parse_id(id: &str) -> Option<Uuid> {
    Uuid::parse_str(id).ok().filter(|id| !id.is_nil())
}

fn pane_result(location: Location, status: PaneRestoreStatus) -> PaneRestoreResult {
    PaneRestoreResult {
        location: Some(projection::selection(location)),
        status: status as i32,
        ..Default::default()
    }
}

fn failed(location: Location, error: ProtocolFault) -> PaneRestoreResult {
    PaneRestoreResult {
        error: Some(error.into_wire()),
        ..pane_result(location, PaneRestoreStatus::Failed)
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::sync::Arc;
    #[cfg(unix)]
    use std::time::Duration;

    use corvid_core::agent::{AgentSessionKey, Provider, ProviderDescriptor, ProviderId};
    use corvid_core::layout::{CwdObservation, CwdSource, Layout};
    use corvid_protocol::wire::UserVar;

    use super::*;
    #[cfg(unix)]
    use crate::executor::time::{sleep, timeout};
    #[cfg(unix)]
    use crate::metadata;
    use crate::metadata::MetadataUpdates;
    #[cfg(unix)]
    use crate::platform::StateDirectory;

    #[test]
    fn prepare_launch_builds_shell_free_resume_argv_and_rejects_invalid_state() {
        let dir = tempfile::tempdir_in(std::env::home_dir().unwrap()).unwrap();
        let cwd = CwdObservation {
            path: dir.path().as_os_str().as_encoded_bytes().to_vec(),
            source: CwdSource::LaunchDirectory,
            observed_unix_ms: 1,
        };
        let providers = ProviderRegistry::with_extra_descriptors(vec![ProviderDescriptor {
            id: ProviderId::parse("aider").unwrap(),
            display_name: "Aider".to_owned(),
            osc_app_names: vec!["aider".to_owned()],
            command_names: vec!["aider".to_owned()],
            launchable: true,
            icon_hint: None,
            accent_color: None,
            launch_args: Vec::new(),
            resume_args: vec!["--restore".to_owned(), "{session_id}".to_owned()],
        }]);

        let claude = SavedSession {
            key: AgentSessionKey {
                provider: Provider::Claude,
                provider_session_id: "ses_claude".to_owned(),
            },
            provider_id: Some(ProviderId::parse("claude").unwrap()),
            cwd: Some(cwd.clone()),
            verified: true,
        };
        let launch = prepare_launch(Some(claude), &providers).unwrap();
        assert_eq!(launch.provider, Some(Provider::Claude));
        assert_eq!(launch.provider_program.as_deref(), Some("claude"));
        assert_eq!(
            launch.argv,
            [OsStr::new("--resume"), OsStr::new("ses_claude")]
        );
        assert_eq!(launch.cwd.as_deref(), Some(dir.path()));

        let custom = SavedSession {
            key: AgentSessionKey {
                provider: Provider::Terminal,
                provider_session_id: "ses_aider".to_owned(),
            },
            provider_id: Some(ProviderId::parse("aider").unwrap()),
            cwd: Some(cwd.clone()),
            verified: true,
        };
        let launch = prepare_launch(Some(custom), &providers).unwrap();
        assert_eq!(launch.provider, None);
        assert_eq!(launch.provider_program.as_deref(), Some("aider"));
        assert_eq!(
            launch.argv,
            [OsStr::new("--restore"), OsStr::new("ses_aider")]
        );

        let unsupported = SavedSession {
            key: AgentSessionKey {
                provider: Provider::Antigravity,
                provider_session_id: "agy_1".to_owned(),
            },
            provider_id: Some(ProviderId::parse("antigravity").unwrap()),
            cwd: Some(cwd.clone()),
            verified: true,
        };
        assert_eq!(
            prepare_launch(Some(unsupported), &providers)
                .unwrap_err()
                .code,
            "ResumeUnsupported"
        );

        let unverified = SavedSession {
            key: AgentSessionKey {
                provider: Provider::Codex,
                provider_session_id: "ses_codex".to_owned(),
            },
            provider_id: Some(ProviderId::parse("codex").unwrap()),
            cwd: Some(cwd),
            verified: false,
        };
        assert_eq!(
            prepare_launch(Some(unverified), &providers)
                .unwrap_err()
                .code,
            "SessionUnverified"
        );

        let missing_cwd = SavedSession {
            key: AgentSessionKey {
                provider: Provider::Codex,
                provider_session_id: "ses_codex".to_owned(),
            },
            provider_id: Some(ProviderId::parse("codex").unwrap()),
            cwd: Some(CwdObservation {
                path: b"relative/path".to_vec(),
                source: CwdSource::LaunchDirectory,
                observed_unix_ms: 1,
            }),
            verified: true,
        };
        assert_eq!(
            prepare_launch(Some(missing_cwd), &providers)
                .unwrap_err()
                .code,
            "ResumeDirectoryUnavailable"
        );
    }

    #[cfg(unix)]
    #[compio::test]
    async fn persisted_sessions_survive_restart_isolate_failures_and_resume() -> anyhow::Result<()>
    {
        let root = tempfile::tempdir_in(
            std::env::home_dir().ok_or_else(|| anyhow::anyhow!("home directory unavailable"))?,
        )?;
        let dir_a = root.path().join("project_a");
        let dir_b = root.path().join("project_b");
        let dir_missing = root.path().join("project_missing");
        std::fs::create_dir_all(&dir_a)?;
        std::fs::create_dir_all(&dir_b)?;
        std::fs::create_dir_all(&dir_missing)?;

        let providers = ProviderRegistry::with_extra_descriptors(vec![ProviderDescriptor {
            id: ProviderId::parse("mock-sleep").unwrap(),
            display_name: "Mock Sleep".to_owned(),
            osc_app_names: vec!["mock-sleep".to_owned()],
            command_names: vec!["sleep".to_owned()],
            launchable: true,
            icon_hint: None,
            accent_color: None,
            launch_args: Vec::new(),
            resume_args: vec!["{session_id}".to_owned()],
        }]);

        let open = || StateDirectory::create_all(&root.path().join("state"));
        let state = open()?;
        let lock = state.lock_storage()?;
        let (mut view, updates, saver) = metadata::start(state, lock)?;
        let mut layout = (*updates.layout()).clone();
        let resumable_ok = layout.primary().unwrap();
        let missing_cwd = layout.add_tab(resumable_ok.workspace, "Missing".into())?;
        let unsupported = layout.add_tab(resumable_ok.workspace, "Unsupported".into())?;
        let unverified = layout.add_tab(resumable_ok.workspace, "Unverified".into())?;
        let empty = layout.add_tab(resumable_ok.workspace, "Empty".into())?;

        for (location, path) in [
            (resumable_ok, &dir_a),
            (missing_cwd, &dir_missing),
            (unsupported, &dir_b),
            (unverified, &dir_b),
        ] {
            layout.record_cwd(
                location,
                CwdObservation {
                    path: path.as_os_str().as_encoded_bytes().to_vec(),
                    source: CwdSource::LaunchDirectory,
                    observed_unix_ms: 1,
                },
            )?;
        }
        updates.update(Some(Arc::new(layout)), std::iter::empty());
        let mock_sleep = ProviderId::parse("mock-sleep").unwrap();
        let antigravity = ProviderId::parse("antigravity").unwrap();
        let claude = ProviderId::parse("claude").unwrap();
        updates.observe_provider_session(resumable_ok, Some((mock_sleep.clone(), "30".into())));
        updates.observe_provider_session(missing_cwd, Some((mock_sleep, "30".into())));
        updates.observe_provider_session(unsupported, Some((antigravity, "agy-1".into())));
        updates.observe_provider_session(unverified, Some((claude, "ses-unverified".into())));
        updates.observe_provider_session(unverified, None);

        assert!(timeout(Duration::from_secs(5), view.wait_saved()).await?);
        drop(updates);
        drop(view);
        timeout(Duration::from_secs(5), saver.finish()).await??;

        // Remove dir_missing before restarting daemon to simulate a deleted working directory.
        std::fs::remove_dir_all(&dir_missing)?;

        let state = open()?;
        let lock = state.lock_storage()?;
        let (_view, updates, _saver) = metadata::start(state, lock)?;
        let workspaces = Workspaces::with_providers(updates, providers);

        let inspect = RestoreWorkspace {
            workspace_id: resumable_ok.workspace.to_string(),
            pane_id: None,
            mode: AgentRestoreMode::Inspect as i32,
        };
        let inspected = workspaces.restore_workspace(&inspect, "inspect-1").await?;
        for (location, expected_status, expected_code) in [
            (resumable_ok, PaneRestoreStatus::Available, None),
            (missing_cwd, PaneRestoreStatus::Available, None),
            (
                unsupported,
                PaneRestoreStatus::Failed,
                Some("ResumeUnsupported"),
            ),
            (
                unverified,
                PaneRestoreStatus::Failed,
                Some("SessionUnverified"),
            ),
            (empty, PaneRestoreStatus::Empty, None),
        ] {
            let sel = projection::selection(location);
            let pane = inspected
                .panes
                .iter()
                .find(|pane| pane.location.as_ref() == Some(&sel))
                .unwrap();
            assert_eq!(pane.status(), expected_status);
            assert_eq!(pane.error.as_ref().map(|e| e.code.as_str()), expected_code);
        }

        // Verify attach_recovery offers recovery for resumable pane and not for empty pane.
        let recovery_ok = workspaces
            .registry
            .request(move |registry| registry.attach_recovery(resumable_ok))
            .await
            .unwrap();
        assert_eq!(recovery_ok.status(), PaneRestoreStatus::Available);
        let recovery_empty = workspaces
            .registry
            .request(move |registry| registry.attach_recovery(empty))
            .await;
        assert!(recovery_empty.is_none());

        // Resume workspace: resumable_ok succeeds while missing_cwd fails cleanly without fallback.
        let resume = RestoreWorkspace {
            mode: AgentRestoreMode::Resume as i32,
            ..inspect.clone()
        };
        let mut reply = workspaces.restore_workspace(&resume, "resume-1").await?;
        let restored = timeout(Duration::from_secs(10), async {
            loop {
                if reply
                    .panes
                    .iter()
                    .all(|pane| pane.status() != PaneRestoreStatus::Starting)
                {
                    break reply;
                }
                sleep(Duration::from_millis(25)).await;
                reply = workspaces
                    .restore_workspace(&inspect, "inspect-poll")
                    .await
                    .unwrap();
            }
        })
        .await?;

        let ok_sel = projection::selection(resumable_ok);
        let ok_pane = restored
            .panes
            .iter()
            .find(|pane| pane.location.as_ref() == Some(&ok_sel))
            .unwrap();
        assert_eq!(ok_pane.status(), PaneRestoreStatus::Resumed);
        let ok_terminal_id = ok_pane.terminal_id.clone().expect("resumed terminal_id");

        let missing_sel = projection::selection(missing_cwd);
        let missing_pane = restored
            .panes
            .iter()
            .find(|pane| pane.location.as_ref() == Some(&missing_sel))
            .unwrap();
        assert_eq!(missing_pane.status(), PaneRestoreStatus::Failed);
        assert_eq!(
            missing_pane.error.as_ref().map(|e| e.code.as_str()),
            Some("ResumeDirectoryUnavailable")
        );
        assert!(missing_pane.terminal_id.is_none());

        // Recreate dir_missing and retry just missing_cwd.
        std::fs::create_dir_all(&dir_missing)?;
        let retry = RestoreWorkspace {
            workspace_id: missing_cwd.workspace.to_string(),
            pane_id: Some(missing_cwd.pane.to_string()),
            mode: AgentRestoreMode::Retry as i32,
        };
        let mut retried = workspaces.restore_workspace(&retry, "retry-1").await?;
        let retried = timeout(Duration::from_secs(10), async {
            let inspect_one = RestoreWorkspace {
                mode: AgentRestoreMode::Inspect as i32,
                ..retry.clone()
            };
            loop {
                if retried
                    .panes
                    .iter()
                    .all(|pane| pane.status() != PaneRestoreStatus::Starting)
                {
                    break retried;
                }
                sleep(Duration::from_millis(25)).await;
                retried = workspaces
                    .restore_workspace(&inspect_one, "inspect-retry")
                    .await
                    .unwrap();
            }
        })
        .await?;
        assert_eq!(retried.panes[0].status(), PaneRestoreStatus::Resumed);
        assert!(retried.panes[0].terminal_id.is_some());

        // Re-running Resume on resumable_ok must not launch a duplicate terminal.
        let again = workspaces
            .restore_workspace(
                &RestoreWorkspace {
                    workspace_id: resumable_ok.workspace.to_string(),
                    pane_id: Some(resumable_ok.pane.to_string()),
                    mode: AgentRestoreMode::Resume as i32,
                },
                "resume-2",
            )
            .await?;
        assert_eq!(again.panes[0].status(), PaneRestoreStatus::Resumed);
        assert_eq!(again.panes[0].terminal_id.as_ref(), Some(&ok_terminal_id));

        workspaces.shutdown().await?;
        Ok(())
    }

    #[compio::test]
    async fn user_var_capture_persists_session_independent_of_osc_order() {
        let dir = tempfile::tempdir_in(std::env::home_dir().unwrap()).unwrap();
        let layout = Layout::empty_terminal();
        let first = layout.primary().unwrap();
        let metadata = MetadataUpdates::in_memory(layout);
        let workspaces = Workspaces::new(metadata.clone());

        let term1 = Uuid::new_v4();
        let term2 = Uuid::new_v4();
        let mut layout = metadata.layout();
        let second = Arc::make_mut(&mut layout)
            .add_tab(first.workspace, "Second".into())
            .unwrap();
        metadata.update(Some(layout), std::iter::empty());

        workspaces
            .registry
            .request(move |registry| {
                registry.terminal_started(term1, first, None, false);
                registry.terminal_started(term2, second, None, false);

                // Order A: OSC 7501 app=claude arrives before SetUserVar corvid_session_id
                registry.record_program_status(
                    term1,
                    Some(corvid_protocol::wire::ProgramStatus {
                        phase: corvid_protocol::wire::ProgramPhase::Working as i32,
                        app: "claude".into(),
                        osc_7501: true,
                        ..Default::default()
                    }),
                );
                registry.record_user_vars(
                    term1,
                    vec![UserVar {
                        key: "corvid_session_id".into(),
                        value: "ses_order_a".into(),
                    }],
                );

                // Order B: SetUserVar corvid_session_id arrives before OSC 7501 app=codex
                registry.record_user_vars(
                    term2,
                    vec![UserVar {
                        key: "corvid_session_id".into(),
                        value: "ses_order_b".into(),
                    }],
                );
                registry.record_program_status(
                    term2,
                    Some(corvid_protocol::wire::ProgramStatus {
                        phase: corvid_protocol::wire::ProgramPhase::Working as i32,
                        app: "codex".into(),
                        osc_7501: true,
                        ..Default::default()
                    }),
                );

                registry.record_cwd(term1, dir.path(), CwdSource::ProcessDirectory);
            })
            .await;

        let saved1 = metadata.saved_session(first.pane).unwrap();
        assert_eq!(saved1.resolved_provider_id().as_str(), "claude");
        assert_eq!(saved1.key.provider_session_id, "ses_order_a");
        assert!(saved1.verified);
        assert!(saved1.cwd.is_some());

        let saved2 = metadata.saved_session(second.pane).unwrap();
        assert_eq!(saved2.resolved_provider_id().as_str(), "codex");
        assert_eq!(saved2.key.provider_session_id, "ses_order_b");
        assert!(saved2.verified);

        // Clearing user var marks saved session unverified.
        workspaces
            .registry
            .request(move |registry| {
                registry.record_user_vars(
                    term1,
                    vec![UserVar {
                        key: "corvid_session_id".into(),
                        value: String::new(),
                    }],
                );
            })
            .await;
        assert!(!metadata.saved_session(first.pane).unwrap().verified);

        // OSC 7501 ProgramStatus with session_id persists a verified SavedSession.
        workspaces
            .registry
            .request(move |registry| {
                registry.record_program_status(
                    term1,
                    Some(corvid_protocol::wire::ProgramStatus {
                        phase: corvid_protocol::wire::ProgramPhase::Working as i32,
                        app: "claude".into(),
                        osc_7501: true,
                        session_id: Some("ses_7501_live".into()),
                        ..Default::default()
                    }),
                );
            })
            .await;
        let saved7501 = metadata.saved_session(first.pane).unwrap();
        assert_eq!(saved7501.resolved_provider_id().as_str(), "claude");
        assert_eq!(saved7501.key.provider_session_id, "ses_7501_live");
        assert!(saved7501.verified);

        // Nested remote ExecutionContext blocks OSC 7501 from overwriting SavedSession.
        workspaces
            .registry
            .request(move |registry| {
                registry.record_execution_context(
                    term1,
                    Some(corvid_protocol::wire::ExecutionContext {
                        entries: vec![corvid_protocol::wire::ExecutionContextEntry {
                            id: "ssh-1".into(),
                            kind: "ssh".into(),
                            user: Some("alice".into()),
                            host: Some("remote-box.example".into()),
                            container: None,
                        }],
                    }),
                );
                registry.record_program_status(
                    term1,
                    Some(corvid_protocol::wire::ProgramStatus {
                        phase: corvid_protocol::wire::ProgramPhase::Working as i32,
                        app: "codex".into(),
                        osc_7501: true,
                        session_id: Some("ses_remote_spoof".into()),
                        ..Default::default()
                    }),
                );
            })
            .await;
        let still_local = metadata.saved_session(first.pane).unwrap();
        assert_eq!(still_local.resolved_provider_id().as_str(), "claude");
        assert_eq!(still_local.key.provider_session_id, "ses_7501_live");

        workspaces.shutdown().await.unwrap();
    }
}
