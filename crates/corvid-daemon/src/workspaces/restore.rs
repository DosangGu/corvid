use std::ffi::OsString;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use corvid_core::layout::Location;
use corvid_protocol::wire::{
    AgentRestoreMode, PaneRestoreResult, PaneRestoreStatus, ProgramResumeInfo, RestoreWorkspace,
    WorkspaceRestored,
};
use futures_util::future::join_all;
use uuid::Uuid;

use super::{Launch, ProtocolFault, Registry, Reply, Workspaces};
use crate::AutoRestorePolicy;
use crate::agents::provider_registry::ProviderRegistry;
use crate::runtime::executor::{blocking, spawn};
use crate::sync::metadata::{AutoRestoreGuard, MetadataView, SavedProgramResume, SavedSession};
use crate::sync::projection;
use crate::terminal::TerminalHandle;

const AUTO_RESTORE_MAX_CONCURRENT: usize = 4;
const AUTO_RESTORE_CRASH_WINDOW_SECS: u64 = 60;
const AUTO_RESTORE_MAX_RAPID_ATTEMPTS: u32 = 2;
const AUTO_RESTORE_REQUEST_ID: &str = "daemon-startup-auto-restore";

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
                    if mode == AgentRestoreMode::Retry {
                        registry.metadata.clear_auto_restore_guard(location.pane);
                    }
                    let resume_info = result.resume_info.clone();
                    let prepared = registry
                        .check_not_closing(location)
                        .and_then(|()| {
                            prepare_pane_launch(
                                registry.metadata.saved_program_resume(location.pane),
                                registry.metadata.saved_session(location.pane),
                                registry.agents.providers(),
                            )
                        })
                        .and_then(|(launch, cwd_required)| {
                            workspaces
                                .reserve_slot(registry, location, true)
                                .map(|terminal| (launch, cwd_required, terminal))
                        });
                    match prepared {
                        Ok((launch, cwd_required, terminal)) => {
                            result = pane_result_with_info(
                                location,
                                PaneRestoreStatus::Starting,
                                resume_info.clone(),
                            );
                            registry.restores.insert(
                                location.pane,
                                Attempt {
                                    request: request_id.clone(),
                                    result: result.clone(),
                                },
                            );
                            let workspaces = workspaces.clone();
                            let task = spawn(async move {
                                workspaces
                                    .run_restore(
                                        location,
                                        terminal,
                                        launch,
                                        cwd_required,
                                        resume_info,
                                    )
                                    .await;
                            });
                            registry.retired.push(task);
                        }
                        Err(error) => {
                            result = failed_with_info(location, error, resume_info);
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

    async fn run_restore(
        &self,
        location: Location,
        terminal: TerminalHandle,
        mut launch: Launch,
        cwd_required: bool,
        resume_info: Option<ProgramResumeInfo>,
    ) {
        let directory_ok = {
            let cwd = launch.cwd.clone();
            blocking(move || match cwd {
                Some(cwd) => cwd.is_absolute() && cwd.is_dir(),
                None => !cwd_required,
            })
            .await
            .unwrap_or(false)
        };
        let result = if !directory_ok && cwd_required {
            failed_with_info(location, resume_directory_unavailable(), resume_info)
        } else {
            if !directory_ok {
                // Non-required OS fallback CWD no longer exists; fall back to default shell dir.
                launch.cwd = None;
            }
            match terminal.restore(launch).await {
                Ok(id) => {
                    let mut result =
                        pane_result_with_info(location, PaneRestoreStatus::Resumed, resume_info);
                    result.terminal_id = Some(id.to_string());
                    result
                }
                Err(error) => failed_with_info(location, error, resume_info),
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

    /// Automatically restores eligible empty panes at daemon startup when
    /// permitted by `policy`, using a persisted crash-loop circuit breaker so
    /// repeated rapid daemon crashes pause automatic launching.
    pub(crate) async fn auto_restore_on_startup(
        &self,
        policy: AutoRestorePolicy,
        metadata_view: MetadataView,
    ) {
        let now_unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_secs());
        self.auto_restore_on_startup_at(policy, metadata_view, now_unix_secs)
            .await;
    }

    async fn auto_restore_on_startup_at(
        &self,
        policy: AutoRestorePolicy,
        mut metadata_view: MetadataView,
        now_unix_secs: u64,
    ) {
        if policy == AutoRestorePolicy::Off {
            return;
        }

        // Phase 1: collect eligible empty panes and evaluate crash-loop guards.
        let candidates: Vec<(Location, AutoRestoreGuard, Option<ProgramResumeInfo>)> = self
            .transaction(move |registry, _| {
                registry.sweep();
                let layout = registry.metadata.layout();
                let mut candidates = Vec::new();
                for location in layout.locations() {
                    if registry.has_live_at(location)
                        || registry.restores.contains_key(&location.pane)
                    {
                        continue;
                    }
                    let saved_program = registry
                        .metadata
                        .saved_program_resume(location.pane)
                        .filter(SavedProgramResume::matches_current_user);
                    let saved_session = (policy == AutoRestorePolicy::All)
                        .then(|| registry.metadata.saved_session(location.pane))
                        .flatten()
                        .filter(|saved| saved.summary(registry.agents.providers()).is_some());
                    if saved_program.is_none() && saved_session.is_none() {
                        continue;
                    }
                    let resume_info = saved_program
                        .as_ref()
                        .map(SavedProgramResume::summary)
                        .or_else(|| {
                            saved_session
                                .as_ref()
                                .and_then(|saved| saved.summary(registry.agents.providers()))
                        });
                    let guard = registry
                        .metadata
                        .auto_restore_guard(location.pane)
                        .unwrap_or_default();
                    let within_window = guard.last_attempt_unix_secs > 0
                        && now_unix_secs.saturating_sub(guard.last_attempt_unix_secs)
                            <= AUTO_RESTORE_CRASH_WINDOW_SECS;
                    if within_window && guard.consecutive_attempts >= AUTO_RESTORE_MAX_RAPID_ATTEMPTS
                    {
                        registry.restores.insert(
                            location.pane,
                            Attempt {
                                request: AUTO_RESTORE_REQUEST_ID.to_owned(),
                                result: failed_with_info(
                                    location,
                                    ProtocolFault::new(
                                        "AutoRestorePaused",
                                        "automatic restore paused after repeated rapid restarts; use Restore / retry to launch manually",
                                    ),
                                    resume_info,
                                ),
                            },
                        );
                        continue;
                    }
                    let next_guard = AutoRestoreGuard {
                        last_attempt_unix_secs: now_unix_secs,
                        consecutive_attempts: if within_window {
                            guard.consecutive_attempts.saturating_add(1)
                        } else {
                            1
                        },
                    };
                    candidates.push((location, next_guard, resume_info));
                }
                candidates
            })
            .await;

        if candidates.is_empty() {
            return;
        }

        // Phase 2: persist crash-loop guards to disk BEFORE spawning any child process.
        let guard_pairs: Vec<(Uuid, AutoRestoreGuard)> = candidates
            .iter()
            .map(|(location, guard, _)| (location.pane, guard.clone()))
            .collect();
        self.metadata.record_auto_restore_attempts(&guard_pairs);
        match crate::runtime::executor::time::timeout(
            corvid_protocol::COMMAND_TIMEOUT,
            metadata_view.wait_saved(),
        )
        .await
        {
            Ok(true) => {}
            Ok(false) => {
                eprintln!(
                    "corvid daemon: skipping startup auto-restore because metadata failed to save"
                );
                return;
            }
            Err(_) => {
                eprintln!(
                    "corvid daemon: skipping startup auto-restore because metadata save timed out"
                );
                return;
            }
        }

        // Phase 3: restore eligible panes in bounded concurrent batches.
        for chunk in candidates.chunks(AUTO_RESTORE_MAX_CONCURRENT) {
            let chunk_locations: Vec<(Location, Option<ProgramResumeInfo>)> = chunk
                .iter()
                .map(|(location, _, resume_info)| (*location, resume_info.clone()))
                .collect();
            let batch: Vec<(
                Location,
                TerminalHandle,
                Launch,
                bool,
                Option<ProgramResumeInfo>,
            )> = self
                .transaction(move |registry, workspaces| {
                    let mut batch = Vec::new();
                    for (location, resume_info) in chunk_locations {
                        if registry.has_live_at(location)
                            || registry.restores.contains_key(&location.pane)
                        {
                            continue;
                        }
                        let saved_session = (policy == AutoRestorePolicy::All)
                            .then(|| registry.metadata.saved_session(location.pane))
                            .flatten();
                        let prepared = registry
                            .check_not_closing(location)
                            .and_then(|()| {
                                prepare_pane_launch(
                                    registry.metadata.saved_program_resume(location.pane),
                                    saved_session,
                                    registry.agents.providers(),
                                )
                            })
                            .and_then(|(launch, cwd_required)| {
                                workspaces
                                    .reserve_slot(registry, location, true)
                                    .map(|terminal| (launch, cwd_required, terminal))
                            });
                        match prepared {
                            Ok((launch, cwd_required, terminal)) => {
                                registry.restores.insert(
                                    location.pane,
                                    Attempt {
                                        request: AUTO_RESTORE_REQUEST_ID.to_owned(),
                                        result: pane_result_with_info(
                                            location,
                                            PaneRestoreStatus::Starting,
                                            resume_info.clone(),
                                        ),
                                    },
                                );
                                batch.push((location, terminal, launch, cwd_required, resume_info));
                            }
                            Err(error) => {
                                registry.restores.insert(
                                    location.pane,
                                    Attempt {
                                        request: AUTO_RESTORE_REQUEST_ID.to_owned(),
                                        result: failed_with_info(location, error, resume_info),
                                    },
                                );
                            }
                        }
                    }
                    batch
                })
                .await;

            join_all(batch.into_iter().map(
                |(location, terminal, launch, cwd_required, resume_info)| {
                    self.run_restore(location, terminal, launch, cwd_required, resume_info)
                },
            ))
            .await;
        }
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
        let saved_program = self
            .metadata
            .saved_program_resume(location.pane)
            .filter(SavedProgramResume::matches_current_user);
        let saved_session = self.metadata.saved_session(location.pane);
        let resume_info = saved_program
            .as_ref()
            .map(SavedProgramResume::summary)
            .or_else(|| {
                saved_session
                    .as_ref()
                    .and_then(|saved| saved.summary(self.agents.providers()))
            });
        if self.has_live_at(location) {
            let mut result =
                pane_result_with_info(location, PaneRestoreStatus::Existing, resume_info);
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
        if let Some(program_resume) = saved_program {
            return match prepare_program_resume_launch(&program_resume, self.agents.providers()) {
                Ok(_) => pane_result_with_info(location, PaneRestoreStatus::Available, resume_info),
                Err(error) => failed_with_info(location, error, resume_info),
            };
        }
        match saved_session {
            None => pane_result_with_info(location, PaneRestoreStatus::Empty, None),
            Some(saved) if saved.verified => {
                let provider_id = saved.resolved_provider_id();
                match self
                    .agents
                    .providers()
                    .resume_argv(&provider_id, &saved.key.provider_session_id)
                {
                    Ok(_) => {
                        pane_result_with_info(location, PaneRestoreStatus::Available, resume_info)
                    }
                    Err(error) => failed_with_info(location, error, resume_info),
                }
            }
            Some(_) => failed_with_info(
                location,
                ProtocolFault::new(
                    "SessionUnverified",
                    "the last conversation transition could not be verified; open a shell to choose the session",
                ),
                None,
            ),
        }
    }
}

fn prepare_pane_launch(
    program_resume: Option<SavedProgramResume>,
    saved_session: Option<SavedSession>,
    providers: &ProviderRegistry,
) -> Reply<(Launch, bool)> {
    if let Some(resume) = program_resume.filter(SavedProgramResume::matches_current_user) {
        return prepare_program_resume_launch(&resume, providers);
    }
    prepare_launch(saved_session, providers).map(|launch| (launch, true))
}

fn prepare_program_resume_launch(
    resume: &SavedProgramResume,
    providers: &ProviderRegistry,
) -> Reply<(Launch, bool)> {
    if resume.argv.is_empty()
        || resume.argv.len() > corvid_vt::MAX_PROGRAM_RESUME_ARGV
        || resume
            .argv
            .iter()
            .any(|arg| arg.chars().any(char::is_control))
        || !corvid_vt::valid_program_resume_argv0(&resume.argv[0], cfg!(windows))
    {
        return Err(ProtocolFault::new(
            "InvalidResumeRecord",
            "saved OSC 7577 resume command is invalid; open a shell to continue",
        ));
    }
    let cwd = match resume.cwd.as_deref() {
        Some(raw) if corvid_vt::is_program_resume_absolute_path(raw, cfg!(windows)) => {
            Some(PathBuf::from(raw))
        }
        Some(_) if resume.cwd_required => return Err(resume_directory_unavailable()),
        None if resume.cwd_required => return Err(resume_directory_unavailable()),
        _ => None,
    };
    let provider_label = resume
        .provider_id
        .as_ref()
        .and_then(|id| providers.display_name(id).map(str::to_owned))
        .or_else(|| Some(resume.summary().program));
    Ok((
        Launch {
            argv: resume.argv.iter().map(OsString::from).collect(),
            cwd,
            provider: None,
            provider_program: None,
            provider_label,
            if_empty: true,
            use_shell_env: true,
        },
        resume.cwd_required,
    ))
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
        .and_then(|cwd| crate::runtime::platform::decode_os_string(&cwd.path))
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
        use_shell_env: true,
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

fn pane_result_with_info(
    location: Location,
    status: PaneRestoreStatus,
    resume_info: Option<ProgramResumeInfo>,
) -> PaneRestoreResult {
    PaneRestoreResult {
        location: Some(projection::selection(location)),
        status: status as i32,
        resume_info,
        ..Default::default()
    }
}

fn failed_with_info(
    location: Location,
    error: ProtocolFault,
    resume_info: Option<ProgramResumeInfo>,
) -> PaneRestoreResult {
    PaneRestoreResult {
        error: Some(error.into_wire()),
        ..pane_result_with_info(location, PaneRestoreStatus::Failed, resume_info)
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
    use crate::runtime::executor::time::{sleep, timeout};
    #[cfg(unix)]
    use crate::runtime::platform::StateDirectory;
    #[cfg(unix)]
    use crate::sync::metadata;
    use crate::sync::metadata::MetadataUpdates;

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

    #[compio::test]
    async fn osc_7577_takes_priority_and_clear_removes_both_7577_and_saved_session() {
        let layout = Layout::empty_terminal();
        let pane = layout.primary().unwrap();
        let metadata = MetadataUpdates::in_memory(layout);
        let workspaces = Workspaces::new(metadata.clone());
        let term = Uuid::new_v4();
        let dir = tempfile::tempdir().unwrap();
        let dir_str = dir.path().to_str().unwrap().to_owned();
        let program = if cfg!(windows) {
            r"C:\Tools\claude.exe"
        } else {
            "/usr/local/bin/claude"
        };

        // Seed both a verified SavedSession (OSC 7501) and an OSC 7577 report.
        workspaces
            .registry
            .request(move |registry| {
                registry.terminal_started(term, pane, None, false);
                registry.record_cwd(term, dir.path(), CwdSource::LaunchDirectory);
                registry.record_terminal_observation(
                    term,
                    crate::workspaces::RegistryObservation {
                        program_status_transitions: vec![Some(
                            corvid_protocol::wire::ProgramStatus {
                                phase: corvid_protocol::wire::ProgramPhase::Working as i32,
                                app: "claude".into(),
                                osc_7501: true,
                                session_id: Some("ses_old_7501".into()),
                                ..Default::default()
                            },
                        )],
                        program_resume_events: vec![corvid_vt::ProgramResumeEvent::Reported(
                            corvid_vt::ProgramResumeRecord {
                                pid: std::process::id(),
                                reported_unix_secs: 1_795_543_200,
                                argv: vec![
                                    program.into(),
                                    "--resume".into(),
                                    "ses_new_7577".into(),
                                ],
                                cwd: Some(dir_str.clone()),
                            },
                        )],
                        ..Default::default()
                    },
                );
            })
            .await;

        assert!(metadata.saved_session(pane.pane).is_some());
        let saved7577 = metadata.saved_program_resume(pane.pane).unwrap();
        assert_eq!(saved7577.argv[2], "ses_new_7577");

        // Prepare launch prioritizes OSC 7577 over SavedSession.
        let (launch, cwd_required) = prepare_pane_launch(
            metadata.saved_program_resume(pane.pane),
            metadata.saved_session(pane.pane),
            &ProviderRegistry::builtin(),
        )
        .unwrap();
        assert!(cwd_required);
        assert_eq!(
            launch.argv,
            vec![
                OsStr::new(program),
                OsStr::new("--resume"),
                OsStr::new("ses_new_7577"),
            ]
        );

        // Policy A3: OSC 7577 clear=1 removes BOTH program_resumes AND SavedSession.
        workspaces
            .registry
            .request(move |registry| {
                registry.record_terminal_observation(
                    term,
                    crate::workspaces::RegistryObservation {
                        program_resume_events: vec![corvid_vt::ProgramResumeEvent::Cleared {
                            pid: std::process::id(),
                            reported_unix_secs: 1_795_543_205,
                        }],
                        ..Default::default()
                    },
                );
            })
            .await;
        assert!(metadata.saved_program_resume(pane.pane).is_none());
        assert!(metadata.saved_session(pane.pane).is_none());

        workspaces.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[compio::test]
    async fn osc_7577_persists_across_daemon_restart_and_restores_shell_free() -> anyhow::Result<()>
    {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir_in(
            std::env::home_dir().ok_or_else(|| anyhow::anyhow!("home directory unavailable"))?,
        )?;
        let state_dir = root.path().join("state");
        let work_dir = root.path().join("work");
        let missing_dir = root.path().join("removed");
        let script = root.path().join("fake-agent");
        let marker = root.path().join("argv.out");
        std::fs::create_dir_all(&work_dir)?;
        std::fs::create_dir_all(&missing_dir)?;
        // Record exact argv elements without shell expansion and stay alive briefly.
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nsleep 2\n",
                marker.display()
            ),
        )?;
        let mut perms = std::fs::metadata(&script)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms)?;

        // Boot 1: persist two panes with OSC 7577 records, plus one with a mismatched UID.
        let (ws_id, ok_pane, missing_cwd_pane, foreign_uid_pane) = {
            let directory = StateDirectory::create_all(&state_dir)?;
            let lock = directory.lock_storage()?;
            let (mut view, metadata, store_task) = metadata::start(directory, lock)?;
            let mut layout = Layout::empty_terminal();
            let p1 = layout.primary().unwrap();
            let p2 = layout.split_pane(p1, corvid_core::layout::Axis::Vertical)?;
            let p3 = layout.split_pane(p2, corvid_core::layout::Axis::Vertical)?;
            metadata.update(Some(Arc::new(layout)), std::iter::empty());

            let my_uid = nix::unistd::geteuid().as_raw();
            metadata.observe_program_resume(
                p1,
                Some(SavedProgramResume {
                    argv: vec![
                        script.to_str().unwrap().to_owned(),
                        "--resume".to_owned(),
                        "$(echo SHELL_INJECTION_FORBIDDEN); literal".to_owned(),
                    ],
                    cwd: Some(work_dir.to_str().unwrap().to_owned()),
                    cwd_required: true,
                    owner_uid: Some(my_uid),
                    reported_unix_secs: 1_795_543_200,
                    provider_id: None,
                }),
            );
            metadata.observe_program_resume(
                p2,
                Some(SavedProgramResume {
                    argv: vec![script.to_str().unwrap().to_owned()],
                    cwd: Some(missing_dir.to_str().unwrap().to_owned()),
                    cwd_required: true,
                    owner_uid: Some(my_uid),
                    reported_unix_secs: 1_795_543_200,
                    provider_id: None,
                }),
            );
            metadata.observe_program_resume(
                p3,
                Some(SavedProgramResume {
                    argv: vec![script.to_str().unwrap().to_owned()],
                    cwd: Some(work_dir.to_str().unwrap().to_owned()),
                    cwd_required: true,
                    owner_uid: Some(my_uid.wrapping_add(1)),
                    reported_unix_secs: 1_795_543_200,
                    provider_id: None,
                }),
            );
            assert!(timeout(Duration::from_secs(5), view.wait_saved()).await?);
            drop(metadata);
            drop(view);
            timeout(Duration::from_secs(5), store_task.finish()).await??;
            (p1.workspace, p1.pane, p2.pane, p3.pane)
        };

        // Simulate missing cwd before restart.
        std::fs::remove_dir_all(&missing_dir)?;

        // Boot 2: reload from state.json (simulating daemon crash / OS reboot).
        let directory = StateDirectory::create_all(&state_dir)?;
        let lock = directory.lock_storage()?;
        let (_view, metadata, store_task) = metadata::start(directory, lock)?;
        let workspaces = Workspaces::new(metadata);

        // Inspect shows Available + sanitized resume_info for ok_pane, Empty for mismatched UID.
        let inspected = workspaces
            .restore_workspace(
                &RestoreWorkspace {
                    workspace_id: ws_id.to_string(),
                    pane_id: None,
                    mode: AgentRestoreMode::Inspect as i32,
                },
                "inspect-7577",
            )
            .await?;
        let by_pane = |panes: &[PaneRestoreResult], id: Uuid| {
            panes
                .iter()
                .find(|p| p.location.as_ref().unwrap().pane_id == id.to_string())
                .unwrap()
                .clone()
        };
        let p1_inspect = by_pane(&inspected.panes, ok_pane);
        assert_eq!(p1_inspect.status(), PaneRestoreStatus::Available);
        let info = p1_inspect.resume_info.as_ref().expect("resume_info");
        assert_eq!(info.program, "fake-agent");
        assert_eq!(info.arg_count, 3);
        assert!(info.osc_7577);
        // Foreign UID record must be ignored (Empty).
        assert_eq!(
            by_pane(&inspected.panes, foreign_uid_pane).status(),
            PaneRestoreStatus::Empty
        );

        // Resume restores ok_pane shell-free and fails missing_cwd_pane cleanly.
        let _ = workspaces
            .restore_workspace(
                &RestoreWorkspace {
                    workspace_id: ws_id.to_string(),
                    pane_id: None,
                    mode: AgentRestoreMode::Resume as i32,
                },
                "resume-7577",
            )
            .await?;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let final_state = loop {
            let reply = workspaces
                .restore_workspace(
                    &RestoreWorkspace {
                        workspace_id: ws_id.to_string(),
                        pane_id: None,
                        mode: AgentRestoreMode::Inspect as i32,
                    },
                    "poll-7577",
                )
                .await?;
            if reply
                .panes
                .iter()
                .all(|p| p.status() != PaneRestoreStatus::Starting)
            {
                break reply;
            }
            assert!(std::time::Instant::now() < deadline, "restore timed out");
            sleep(Duration::from_millis(25)).await;
        };
        assert_eq!(
            by_pane(&final_state.panes, ok_pane).status(),
            PaneRestoreStatus::Resumed
        );
        let p2_final = by_pane(&final_state.panes, missing_cwd_pane);
        assert_eq!(p2_final.status(), PaneRestoreStatus::Failed);
        assert_eq!(
            p2_final.error.as_ref().unwrap().code,
            "ResumeDirectoryUnavailable"
        );

        // Verify shell metacharacters reached the resumed program verbatim, unexpanded.
        let wait_marker = std::time::Instant::now() + Duration::from_secs(3);
        while !marker.exists() && std::time::Instant::now() < wait_marker {
            sleep(Duration::from_millis(25)).await;
        }
        let recorded = std::fs::read_to_string(&marker)?;
        assert_eq!(
            recorded,
            "--resume\n$(echo SHELL_INJECTION_FORBIDDEN); literal\n"
        );

        workspaces.shutdown().await?;
        drop(store_task);
        Ok(())
    }

    #[cfg(unix)]
    #[compio::test]
    async fn osc_7577_live_pty_receives_token_authenticates_persists_and_survives_restart()
    -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        use base64::Engine as _;
        use base64::engine::general_purpose::STANDARD_NO_PAD;
        use corvid_core::Viewport;
        use corvid_protocol::wire::layout_node_state::Body as NodeBody;
        use corvid_protocol::wire::snapshot_entity::Body as EntityBody;

        let root = tempfile::tempdir_in(
            std::env::home_dir().ok_or_else(|| anyhow::anyhow!("home directory unavailable"))?,
        )?;
        let state_dir = root.path().join("state");
        let work_dir = root.path().join("work");
        let token_tmp = root.path().join("token.tmp");
        let token_file = root.path().join("token.txt");
        let seq_tmp = root.path().join("seq.tmp");
        let seq_file = root.path().join("seq.txt");
        let resumed_marker = root.path().join("resumed.out");
        let producer = root.path().join("osc7577-producer");
        let resumed_agent = root.path().join("fake-resumed-agent");
        std::fs::create_dir_all(&work_dir)?;

        // Live PTY script: dumps injected $OSC7577_TOKEN and $$, waits for signed OSC 7577
        // payload, writes it to the real PTY stdout, and stays alive until shutdown kills it.
        std::fs::write(
            &producer,
            format!(
                "#!/bin/sh\n\
                 printf '%s\\n%s\\n' \"$OSC7577_TOKEN\" \"$$\" > '{}'\n\
                 mv '{}' '{}'\n\
                 while [ ! -f '{}' ]; do sleep 0.02; done\n\
                 cat '{}'\n\
                 sleep 30\n",
                token_tmp.display(),
                token_tmp.display(),
                token_file.display(),
                seq_file.display(),
                seq_file.display(),
            ),
        )?;
        let mut perms = std::fs::metadata(&producer)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&producer, perms)?;

        std::fs::write(
            &resumed_agent,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$PWD\" \"$@\" > '{}'\nsleep 2\n",
                resumed_marker.display(),
            ),
        )?;
        let mut perms = std::fs::metadata(&resumed_agent)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&resumed_agent, perms)?;

        // Boot 1: attach a real PTY running `producer`, emit signed OSC 7577 through kernel PTY.
        let (ws_id, pane_id, emitted_token) = {
            let directory = StateDirectory::create_all(&state_dir)?;
            let lock = directory.lock_storage()?;
            let (mut view, metadata, store_task) = metadata::start(directory, lock)?;
            let workspaces = Workspaces::new(metadata.clone());

            let (focus_tx, _focus_rx) = corvid_async::mpsc::channel(1);
            let active = workspaces
                .attach(
                    Uuid::new_v4(),
                    crate::workspaces::AttachTarget {
                        workspace: None,
                        tab: None,
                        pane: None,
                        new_workspace: None,
                        workspace_directory: None,
                        fallback_directory: Some(work_dir.clone()),
                        new_tab: None,
                        keymap: crate::workspaces::Keymap {
                            pane_writer: true,
                            ..Default::default()
                        },
                        viewport: crate::workspaces::TuiViewport {
                            outer: Viewport::new(80, 24).unwrap(),
                            status_bar: false,
                            cell_width_px: 0,
                            cell_height_px: 0,
                        },
                        launch: Some(crate::terminal::Launch {
                            argv: vec![producer.as_os_str().to_os_string()],
                            cwd: Some(work_dir.clone()),
                            use_shell_env: false,
                            ..Default::default()
                        }),
                        take_over: false,
                        expected_terminal: None,
                        resume_token: None,
                        agent_run: None,
                        issue_resume_token: false,
                        offer_recovery: false,
                        terminal_colors: None,
                    },
                    focus_tx,
                    None,
                )
                .await
                .expect("attach live PTY");
            let loc = active.location;

            // Wait for the real PTY child to observe and publish its per-PTY OSC7577_TOKEN.
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !token_file.exists() && std::time::Instant::now() < deadline {
                sleep(Duration::from_millis(20)).await;
            }
            let token_contents = std::fs::read_to_string(&token_file)?;
            let mut lines = token_contents.lines();
            let token = lines.next().unwrap_or_default().to_owned();
            let pid: u32 = lines.next().unwrap_or_default().parse()?;
            assert_eq!(token.len(), 43, "expected 256-bit base64url OSC7577_TOKEN");
            assert!(corvid_vt::valid_program_resume_token(&token));

            // Sign a rev 0.6 OSC 7577 report with that per-PTY token and hand it to the PTY child.
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs();
            let argv_b64 = [resumed_agent.to_str().unwrap(), "--session", "live-pty-ok"]
                .into_iter()
                .map(|arg| STANDARD_NO_PAD.encode(arg.as_bytes()))
                .collect::<Vec<_>>()
                .join(",");
            let head = format!(
                "pid={pid}:time={now}:argv={argv_b64}:cwd={}:need=cwd",
                STANDARD_NO_PAD.encode(work_dir.to_str().unwrap().as_bytes()),
            );
            let osc = corvid_vt::format_program_resume_osc(&head, &token);
            std::fs::write(&seq_tmp, osc.as_bytes())?;
            std::fs::rename(&seq_tmp, &seq_file)?;

            // Wait for the live PTY -> corvid-vt -> TerminalWorker -> ProgramResumeTracker -> metadata pipeline.
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let saved = loop {
                if let Some(saved) = metadata.saved_program_resume(loc.pane) {
                    break saved;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for live PTY OSC 7577 ingestion"
                );
                sleep(Duration::from_millis(25)).await;
            };
            assert_eq!(
                saved.argv,
                vec![
                    resumed_agent.to_str().unwrap().to_owned(),
                    "--session".to_owned(),
                    "live-pty-ok".to_owned(),
                ]
            );
            assert_eq!(saved.cwd.as_deref(), work_dir.to_str());
            assert!(saved.cwd_required);
            assert_eq!(saved.owner_uid, Some(nix::unistd::geteuid().as_raw()));

            // Verify live snapshot projects sanitized ProgramResumeInfo and never leaks the token.
            let snap = workspaces.snapshot(false).await?;
            let term_resume = snap
                .entities
                .iter()
                .find_map(|entity| match entity.body.as_ref() {
                    Some(EntityBody::Terminal(t))
                        if t.location
                            .as_ref()
                            .is_some_and(|l| l.pane_id == loc.pane.to_string()) =>
                    {
                        t.program_resume.clone()
                    }
                    _ => None,
                })
                .expect("live TerminalState.program_resume");
            assert_eq!(term_resume.program, "fake-resumed-agent");
            assert_eq!(term_resume.arg_count, 3);
            assert!(term_resume.osc_7577);
            assert!(!format!("{:?}", snap.entities).contains(&token));

            assert!(timeout(Duration::from_secs(5), view.wait_saved()).await?);
            drop(active);
            workspaces.shutdown().await?;
            drop(workspaces);
            drop(metadata);
            drop(view);
            timeout(Duration::from_secs(5), store_task.finish()).await??;
            (loc.workspace, loc.pane, token)
        };

        // Boot 2: reload from state.json (simulating daemon restart / OS reboot).
        let directory = StateDirectory::create_all(&state_dir)?;
        let lock = directory.lock_storage()?;
        let (_view, metadata, store_task) = metadata::start(directory, lock)?;
        let workspaces = Workspaces::new(metadata);

        // Verify persisted LayoutNodeState.resume_info is published on the empty rebooted pane.
        let snap = workspaces.snapshot(false).await?;
        let layout_resume = snap
            .entities
            .iter()
            .find_map(|entity| match entity.body.as_ref() {
                Some(EntityBody::Workspace(ws)) if ws.workspace_id == ws_id.to_string() => {
                    ws.tabs.iter().find_map(|tab| {
                        tab.nodes.iter().find_map(|node| {
                            matches!(
                                node.body.as_ref(),
                                Some(NodeBody::PaneId(id)) if id == &pane_id.to_string()
                            )
                            .then(|| node.resume_info.clone())
                            .flatten()
                        })
                    })
                }
                _ => None,
            })
            .expect("empty pane LayoutNodeState.resume_info after restart");
        assert_eq!(layout_resume.program, "fake-resumed-agent");
        assert!(layout_resume.osc_7577);
        assert!(!format!("{:?}", snap.entities).contains(&emitted_token));

        // Restore the empty pane and verify shell-free execution in the saved cwd.
        let _ = workspaces
            .restore_workspace(
                &RestoreWorkspace {
                    workspace_id: ws_id.to_string(),
                    pane_id: Some(pane_id.to_string()),
                    mode: AgentRestoreMode::Resume as i32,
                },
                "resume-live-pty",
            )
            .await?;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !resumed_marker.exists() && std::time::Instant::now() < deadline {
            sleep(Duration::from_millis(25)).await;
        }
        let recorded = std::fs::read_to_string(&resumed_marker)?;
        let expected_pwd = std::fs::canonicalize(&work_dir)?;
        let expected_lines = format!("{}\n--session\nlive-pty-ok\n", expected_pwd.display());
        assert_eq!(recorded, expected_lines);

        workspaces.shutdown().await?;
        drop(store_task);
        Ok(())
    }

    #[test]
    fn auto_restore_policy_parses_env_values() {
        assert_eq!(AutoRestorePolicy::parse("0"), Some(AutoRestorePolicy::Off));
        assert_eq!(
            AutoRestorePolicy::parse("false"),
            Some(AutoRestorePolicy::Off)
        );
        assert_eq!(
            AutoRestorePolicy::parse(" OFF "),
            Some(AutoRestorePolicy::Off)
        );
        assert_eq!(
            AutoRestorePolicy::parse("osc7577"),
            Some(AutoRestorePolicy::Osc7577Only)
        );
        assert_eq!(
            AutoRestorePolicy::parse("OSC7577"),
            Some(AutoRestorePolicy::Osc7577Only)
        );
        assert_eq!(AutoRestorePolicy::parse("1"), Some(AutoRestorePolicy::All));
        assert_eq!(
            AutoRestorePolicy::parse("true"),
            Some(AutoRestorePolicy::All)
        );
        assert_eq!(
            AutoRestorePolicy::parse("all"),
            Some(AutoRestorePolicy::All)
        );
        assert_eq!(AutoRestorePolicy::parse("unknown"), None);
    }

    #[cfg(unix)]
    #[compio::test]
    async fn daemon_startup_auto_restores_osc_7577_and_trips_crash_loop_circuit_breaker()
    -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir_in(
            std::env::home_dir().ok_or_else(|| anyhow::anyhow!("home directory unavailable"))?,
        )?;
        let runtime_dir = root.path().join("runtime");
        let state_dir = root.path().join("state");
        let work_dir = root.path().join("work");
        let counter_file = root.path().join("runs.log");
        let script = root.path().join("auto-agent");
        std::fs::create_dir_all(&work_dir)?;
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf 'run\\n' >> '{}'\nsleep 10\n",
                counter_file.display()
            ),
        )?;
        let mut perms = std::fs::metadata(&script)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms)?;

        // Boot 1: persist an OSC 7577 pane in state.json.
        let (ws_id, pane_id) = {
            let directory = StateDirectory::create_all(&state_dir)?;
            let lock = directory.lock_storage()?;
            let (mut view, metadata, store_task) = metadata::start(directory, lock)?;
            let layout = Layout::empty_terminal();
            let loc = layout.primary().unwrap();
            metadata.update(Some(Arc::new(layout)), std::iter::empty());
            metadata.observe_program_resume(
                loc,
                Some(SavedProgramResume {
                    argv: vec![script.to_str().unwrap().to_owned()],
                    cwd: Some(work_dir.to_str().unwrap().to_owned()),
                    cwd_required: true,
                    owner_uid: Some(nix::unistd::geteuid().as_raw()),
                    reported_unix_secs: 1_795_543_200,
                    provider_id: None,
                }),
            );
            assert!(timeout(Duration::from_secs(5), view.wait_saved()).await?);
            drop(metadata);
            drop(view);
            timeout(Duration::from_secs(5), store_task.finish()).await??;
            (loc.workspace, loc.pane)
        };

        let run_daemon_boot = async |expected_runs: usize| -> anyhow::Result<()> {
            let (stop_tx, stop_rx) = corvid_async::oneshot::channel::<()>();
            let rt = runtime_dir.clone();
            let st = state_dir.clone();
            let daemon = corvid_async::task::spawn(async move {
                crate::run_native_with_policy(&rt, &st, false, AutoRestorePolicy::All, async {
                    let _ = stop_rx.await;
                })
                .await
            });
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                let count = std::fs::read_to_string(&counter_file)
                    .map(|text| text.lines().count())
                    .unwrap_or(0);
                if count >= expected_runs && corvid_client::ping(&runtime_dir).await.is_ok() {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for auto-restore run #{expected_runs} (got {count})"
                );
                sleep(Duration::from_millis(25)).await;
            }
            drop(stop_tx);
            timeout(Duration::from_secs(10), daemon).await???;
            Ok(())
        };

        // Boot 2 (attempt 1) & Boot 3 (attempt 2): both auto-restore cleanly.
        run_daemon_boot(1).await?;
        run_daemon_boot(2).await?;

        // Boot 4 (3rd rapid boot within 60s): circuit breaker trips -> AutoRestorePaused.
        {
            let (stop_tx, stop_rx) = corvid_async::oneshot::channel::<()>();
            let rt = runtime_dir.clone();
            let st = state_dir.clone();
            let daemon = corvid_async::task::spawn(async move {
                crate::run_native_with_policy(&rt, &st, false, AutoRestorePolicy::All, async {
                    let _ = stop_rx.await;
                })
                .await
            });
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while corvid_client::ping(&runtime_dir).await.is_err() {
                assert!(std::time::Instant::now() < deadline, "daemon did not start");
                sleep(Duration::from_millis(25)).await;
            }

            let endpoint = corvid_client::ControlEndpoint::Local(runtime_dir.clone());
            let mut client = endpoint
                .interactive(vec![corvid_protocol::RESTORE_AGENTS_CAPABILITY.into()])
                .await?;
            let inspected = loop {
                let reply = client
                    .restore_workspace(RestoreWorkspace {
                        workspace_id: ws_id.to_string(),
                        pane_id: Some(pane_id.to_string()),
                        mode: AgentRestoreMode::Inspect as i32,
                    })
                    .await?;
                if reply.panes[0].status() == PaneRestoreStatus::Failed {
                    break reply;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "expected AutoRestorePaused status, got {:?}",
                    reply.panes[0]
                );
                sleep(Duration::from_millis(25)).await;
            };
            assert_eq!(
                inspected.panes[0].error.as_ref().unwrap().code,
                "AutoRestorePaused"
            );
            assert_eq!(std::fs::read_to_string(&counter_file)?.lines().count(), 2);

            // Explicit Retry clears the circuit breaker and launches run #3.
            let _ = client
                .restore_workspace(RestoreWorkspace {
                    workspace_id: ws_id.to_string(),
                    pane_id: Some(pane_id.to_string()),
                    mode: AgentRestoreMode::Retry as i32,
                })
                .await?;
            while std::fs::read_to_string(&counter_file)?.lines().count() < 3 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "manual Retry did not launch after AutoRestorePaused"
                );
                sleep(Duration::from_millis(25)).await;
            }

            drop(client);
            drop(stop_tx);
            timeout(Duration::from_secs(10), daemon).await???;
        }
        Ok(())
    }

    #[cfg(unix)]
    #[compio::test]
    async fn daemon_startup_auto_restore_respects_off_and_osc7577_only_policies()
    -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir_in(
            std::env::home_dir().ok_or_else(|| anyhow::anyhow!("home directory unavailable"))?,
        )?;
        let state_dir = root.path().join("state");
        let work_dir = root.path().join("work");
        let osc_script = root.path().join("osc-agent");
        std::fs::create_dir_all(&work_dir)?;
        std::fs::write(&osc_script, "#!/bin/sh\nsleep 10\n")?;
        let mut perms = std::fs::metadata(&osc_script)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&osc_script, perms)?;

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

        let directory = StateDirectory::create_all(&state_dir)?;
        let lock = directory.lock_storage()?;
        let (view, metadata, store_task) = metadata::start(directory, lock)?;
        let mut layout = Layout::empty_terminal();
        let osc_pane = layout.primary().unwrap();
        let session_pane = layout.add_tab(osc_pane.workspace, "Saved".into())?;
        layout.record_cwd(
            session_pane,
            CwdObservation {
                path: work_dir.as_os_str().as_encoded_bytes().to_vec(),
                source: CwdSource::LaunchDirectory,
                observed_unix_ms: 1,
            },
        )?;
        metadata.update(Some(Arc::new(layout)), std::iter::empty());
        metadata.observe_program_resume(
            osc_pane,
            Some(SavedProgramResume {
                argv: vec![osc_script.to_str().unwrap().to_owned()],
                cwd: Some(work_dir.to_str().unwrap().to_owned()),
                cwd_required: true,
                owner_uid: Some(nix::unistd::geteuid().as_raw()),
                reported_unix_secs: 1_795_543_200,
                provider_id: None,
            }),
        );
        metadata.observe_provider_session(
            session_pane,
            Some((ProviderId::parse("mock-sleep").unwrap(), "10".into())),
        );

        let workspaces = Workspaces::with_providers(metadata, providers);

        // Policy::Off leaves both panes empty.
        workspaces
            .auto_restore_on_startup(AutoRestorePolicy::Off, view.clone())
            .await;
        let after_off = workspaces
            .restore_workspace(
                &RestoreWorkspace {
                    workspace_id: osc_pane.workspace.to_string(),
                    pane_id: None,
                    mode: AgentRestoreMode::Inspect as i32,
                },
                "inspect-off",
            )
            .await?;
        assert!(
            after_off
                .panes
                .iter()
                .all(|pane| pane.status() == PaneRestoreStatus::Available)
        );

        // Policy::Osc7577Only restores only the OSC 7577 pane and leaves SavedSession Available.
        workspaces
            .auto_restore_on_startup(AutoRestorePolicy::Osc7577Only, view)
            .await;
        let after_osc = workspaces
            .restore_workspace(
                &RestoreWorkspace {
                    workspace_id: osc_pane.workspace.to_string(),
                    pane_id: None,
                    mode: AgentRestoreMode::Inspect as i32,
                },
                "inspect-osc-only",
            )
            .await?;
        let status_for = |pane_id: Uuid| {
            after_osc
                .panes
                .iter()
                .find(|p| p.location.as_ref().unwrap().pane_id == pane_id.to_string())
                .unwrap()
                .status()
        };
        assert_eq!(status_for(osc_pane.pane), PaneRestoreStatus::Resumed);
        assert_eq!(status_for(session_pane.pane), PaneRestoreStatus::Available);

        workspaces.shutdown().await?;
        drop(store_task);
        Ok(())
    }
}
