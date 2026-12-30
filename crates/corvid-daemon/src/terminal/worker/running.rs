use std::time::{Duration, Instant};

use anyhow::Result;
use corvid_core::layout::CwdSource;
use corvid_core::{InputRoute, Viewport};
use corvid_vt::input::WriteFailure;
use portable_pty::ExitStatus;
use uuid::Uuid;

use crate::workspaces::{RegistryObservation, WeakRegistry};

use super::super::backend::Backend;
use super::super::handle::terminal_fault;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use super::super::launch::TerminalProcess;
use super::super::launch::{Launch, LaunchScope, RetainedTerminal, local_hostname};

pub(in crate::terminal) struct Running {
    pub(in crate::terminal) id: Uuid,
    pub(super) registry: WeakRegistry,
    pub(in crate::terminal) session: Backend,
    pub(super) shell: bool,
    pub(in crate::terminal) dirty: bool,
    viewport: Option<Viewport>,
    cell_width_px: u32,
    cell_height_px: u32,
    kitty_graphics_policy: corvid_vt::KittyGraphicsPolicy,
    reported_title: String,
    reported_program_status: Option<corvid_protocol::wire::ProgramStatus>,
    reported_directory: Option<corvid_protocol::wire::ReportedDirectory>,
    reported_execution_context: Option<corvid_protocol::wire::ExecutionContext>,
    reported_user_vars: Vec<corvid_protocol::wire::UserVar>,
    clipboard_route: Option<InputRoute>,
    pub(super) last_resume_sweep: Instant,
    pub(super) has_program_resume_records: bool,
    pub(super) exit: Option<ExitStatus>,
    pub(super) notified_client: Option<Uuid>,
    stopped: bool,
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(super) process: TerminalProcess,
}

#[derive(Default)]
pub(super) struct AdvanceResult {
    pub(super) failure: Option<WriteFailure>,
    pub(super) clipboard: Option<String>,
    pub(super) notifications: Vec<corvid_protocol::wire::TerminalNotification>,
    pub(super) dnd_requests: Vec<corvid_protocol::wire::TerminalDndRequest>,
    pub(super) output: bool,
}

impl Running {
    pub(in crate::terminal) fn is_clean_exit(&self) -> bool {
        self.exit.as_ref().is_some_and(ExitStatus::success)
    }

    pub(super) fn is_held_exit(&self) -> bool {
        self.exit.as_ref().is_some_and(|status| !status.success())
    }

    pub(super) fn is_viewable(&self) -> bool {
        !self.is_clean_exit()
    }

    pub(super) fn fence_input(&mut self) -> Result<()> {
        self.session.fence()
    }

    pub(super) fn stop_session(&mut self) {
        if !self.stopped && self.exit.is_none() && !self.session.is_retained() {
            let _ = self.session.stop();
        }
        self.stopped = true;
    }

    pub(in crate::terminal) fn sync_kitty_graphics_policy(&mut self, enabled: bool) {
        let desired = if !enabled {
            corvid_vt::KittyGraphicsPolicy::disabled()
        } else if corvid_protocol::execution_context::is_nested_remote(
            self.reported_execution_context.as_ref(),
            local_hostname(),
        ) {
            corvid_vt::KittyGraphicsPolicy::remote()
        } else {
            corvid_vt::KittyGraphicsPolicy::local()
        };
        if self.kitty_graphics_policy != desired
            && self.session.set_kitty_graphics_policy(desired).is_ok()
        {
            self.kitty_graphics_policy = desired;
        }
    }

    pub(super) fn spawn(
        launch: Launch,
        viewport: Viewport,
        scope: &LaunchScope,
        cold_seed: Option<crate::sync::cold_snapshots::ColdSnapshotSeed>,
    ) -> Result<Self> {
        let id = Uuid::new_v4();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let (session, process, shell) = {
            let cwd = launch.cwd.clone();
            let (session, process, shell) =
                TerminalProcess::spawn(launch, viewport, scope, id, cold_seed)?;
            let location = scope.location;
            let host_version = session.host_version();
            let host_outdated = session.host_outdated();
            let pty_pid = session.pid();
            scope.registry.defer(move |registry| {
                registry.terminal_started(id, location, host_version, host_outdated);
                registry.register_program_resume_terminal(id, pty_pid);
                if let Some(cwd) = cwd {
                    registry.record_cwd(id, &cwd, CwdSource::LaunchDirectory);
                }
            });
            (session, process, shell)
        };
        #[cfg(windows)]
        let (session, process, shell) = {
            let shell = launch.argv.is_empty();
            let session = Self::start_native(launch, viewport, scope, id, cold_seed)?;
            let process = TerminalProcess::started(&session, scope, id);
            (session, process, shell)
        };
        Ok(Self {
            id,
            registry: scope.registry.clone(),
            session,
            shell,
            dirty: true,
            viewport: Some(viewport),
            cell_width_px: 0,
            cell_height_px: 0,
            kitty_graphics_policy: corvid_vt::KittyGraphicsPolicy::disabled(),
            reported_title: String::new(),
            reported_program_status: None,
            reported_directory: None,
            reported_execution_context: None,
            reported_user_vars: Vec::new(),
            clipboard_route: None,
            last_resume_sweep: Instant::now(),
            has_program_resume_records: false,
            exit: None,
            notified_client: None,
            stopped: false,
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            process,
        })
    }

    #[cfg(windows)]
    fn start_native(
        launch: Launch,
        viewport: Viewport,
        scope: &LaunchScope,
        id: Uuid,
        cold_seed: Option<crate::sync::cold_snapshots::ColdSnapshotSeed>,
    ) -> Result<Backend> {
        let cwd = launch.cwd.clone();
        let mut command = launch.into_command()?;
        super::super::launch::apply_pty_context_env(&mut command, scope);
        let session = Backend::start(scope.host.as_ref(), id, command, viewport, cold_seed);
        if let Ok(ref started) = session {
            let location = scope.location;
            let host_version = started.host_version();
            let host_outdated = started.host_outdated();
            let pty_pid = started.pid();
            scope.registry.defer(move |registry| {
                registry.terminal_started(id, location, host_version, host_outdated);
                registry.register_program_resume_terminal(id, pty_pid);
                if let Some(cwd) = cwd {
                    registry.record_cwd(id, &cwd, CwdSource::LaunchDirectory);
                }
            });
        }
        session
    }

    pub(in crate::terminal) fn resize(&mut self, viewport: Viewport) -> Result<()> {
        self.session.resize(viewport)?;
        self.viewport = Some(viewport);
        Ok(())
    }

    pub(super) fn resize_with_cell_size(
        &mut self,
        viewport: Viewport,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> Result<()> {
        self.session
            .resize_with_cell_size(viewport, cell_width_px, cell_height_px)?;
        self.viewport = Some(viewport);
        self.cell_width_px = cell_width_px;
        self.cell_height_px = cell_height_px;
        Ok(())
    }

    pub(super) fn resize_active_with_cell_size(
        &mut self,
        viewport: Viewport,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> Result<()> {
        self.session
            .resize_active_with_cell_size(viewport, cell_width_px, cell_height_px)?;
        self.viewport = Some(viewport);
        self.cell_width_px = cell_width_px;
        self.cell_height_px = cell_height_px;
        Ok(())
    }

    pub(super) fn sync_idle_viewport(
        &mut self,
        viewport: Viewport,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> Result<bool> {
        if self.viewport == Some(viewport)
            && self.cell_width_px == cell_width_px
            && self.cell_height_px == cell_height_px
        {
            return Ok(false);
        }
        self.resize_with_cell_size(viewport, cell_width_px, cell_height_px)?;
        Ok(true)
    }

    pub(super) fn recover(saved: RetainedTerminal, scope: &LaunchScope) -> Result<Self> {
        let host = scope.host.as_ref();
        let root = &host.ok_or_else(terminal_fault)?.root;
        let session = Backend::recover(host, root, &saved)?;
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        let process = TerminalProcess::started(&session, scope, saved.id);
        let location = scope.location;
        let host_version = session.host_version();
        let host_outdated = session.host_outdated();
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        let pty_pid = session.pid();
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        let pty_pid = None;
        scope
            .registry
            .request(move |registry| {
                registry.terminal_started(saved.id, location, host_version, host_outdated);
                registry.register_program_resume_terminal(saved.id, pty_pid);
            })
            .ok_or_else(terminal_fault)?;
        Ok(Self {
            id: saved.id,
            registry: scope.registry.clone(),
            session,
            shell: saved.shell,
            dirty: true,
            viewport: None,
            cell_width_px: 0,
            cell_height_px: 0,
            kitty_graphics_policy: corvid_vt::KittyGraphicsPolicy::disabled(),
            reported_title: String::new(),
            reported_program_status: None,
            reported_directory: None,
            reported_execution_context: None,
            reported_user_vars: Vec::new(),
            clipboard_route: None,
            last_resume_sweep: Instant::now(),
            has_program_resume_records: false,
            exit: None,
            notified_client: None,
            stopped: false,
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            process,
        })
    }

    pub(super) fn advance(&mut self, clipboard_route: Option<InputRoute>) -> Result<AdvanceResult> {
        if self.exit.is_some() {
            return Ok(AdvanceResult::default());
        }
        let clipboard_reset = self.clipboard_route != clipboard_route;
        self.clipboard_route = clipboard_route;
        let tick = self
            .session
            .poll(clipboard_route.is_some(), clipboard_reset)?;
        let mut obs = RegistryObservation::default();
        if tick.title != self.reported_title {
            self.reported_title = tick.title;
            obs.title = Some(self.reported_title.clone());
        }
        if !tick.program_status_transitions.is_empty() {
            self.reported_program_status = tick.program_status;
            obs.program_status_transitions = tick.program_status_transitions;
        } else if tick.program_status != self.reported_program_status {
            self.reported_program_status = tick.program_status;
            obs.program_status_transitions = vec![self.reported_program_status.clone()];
        }
        if tick.reported_directory != self.reported_directory {
            self.reported_directory = tick.reported_directory;
            obs.reported_directory = Some(self.reported_directory.clone());
        }
        if tick.execution_context != self.reported_execution_context {
            self.reported_execution_context = tick.execution_context;
            obs.execution_context = Some(self.reported_execution_context.clone());
            if self.kitty_graphics_policy.enabled {
                self.sync_kitty_graphics_policy(true);
            }
        }
        if tick.user_vars != self.reported_user_vars {
            self.reported_user_vars = tick.user_vars;
            obs.user_vars = Some(self.reported_user_vars.clone());
        }
        if !tick.program_resume_events.is_empty() {
            self.has_program_resume_records = true;
            obs.program_resume_events = tick.program_resume_events;
        }
        if self.exit.is_none() && self.last_resume_sweep.elapsed() >= Duration::from_secs(1) {
            self.last_resume_sweep = Instant::now();
            obs.sweep_program_resumes = true;
        }
        self.dirty |= tick.output;
        if let Some(status) = tick.exit {
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            {
                self.process.clear_probe();
            }
            obs.process = Some(None);
            if !status.success() {
                self.reported_program_status = None;
                obs.exit_status = Some(wire_exit_status(&status));
            }
            self.exit = Some(status);
        } else {
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            {
                let sample = self.process.sample(tick.output);
                obs.cwd = sample.cwd;
                obs.process = sample.process;
            }
        }
        if !tick.notifications.is_empty() {
            obs.notifications = tick.notifications.clone();
        }
        if !obs.is_empty() {
            let id = self.id;
            self.registry.defer(move |registry| {
                registry.record_terminal_observation(id, obs);
            });
        }
        Ok(AdvanceResult {
            failure: tick.failure,
            clipboard: tick.clipboard,
            notifications: tick.notifications,
            dnd_requests: tick.dnd_requests,
            output: tick.output,
        })
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.stop_session();
        let process_exited = self.exit.is_some();
        let clean_exit = self.exit.as_ref().is_some_and(ExitStatus::success);
        let notified_client = self.notified_client;
        let id = self.id;
        self.registry.defer(move |registry| {
            registry.terminal_closed_with_exit(
                id,
                None,
                process_exited,
                clean_exit,
                notified_client,
            )
        });
    }
}

pub(super) fn wire_exit_status(status: &ExitStatus) -> corvid_protocol::wire::TerminalExitStatus {
    let signal = status.signal().and_then(|raw| {
        let mut cleaned = corvid_core::layout::clean_title(raw);
        if cleaned.len() > 64 {
            let mut end = 64;
            while end > 0 && !cleaned.is_char_boundary(end) {
                end -= 1;
            }
            cleaned.truncate(end);
        }
        (!cleaned.is_empty()).then_some(cleaned)
    });
    corvid_protocol::wire::TerminalExitStatus {
        exit_code: status.exit_code(),
        signal,
    }
}
