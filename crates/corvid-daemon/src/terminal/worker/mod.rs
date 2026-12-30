use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use corvid_async::{mpsc, oneshot, watch};
use corvid_core::{InputRoute, Viewport};
use corvid_protocol::{COMMAND_TIMEOUT, ProtocolFault, RENDER_LIMIT};
use uuid::Uuid;

use crate::workspaces::RegistryObservation;

use super::handle::{
    COMMAND_CAPACITY, Command, Event, Reply, input_busy, overloaded, stale_route, terminal_fault,
};
use super::launch::{Launch, LaunchScope, RetainedTerminal};
use super::lease::Lease;
use super::screen::ScreenSnapshot;
use super::ui::keys::InputMode;
use super::wakeup::WorkerWakeup;
use corvid_vt::input::{Kind, WriteFailure};

mod actions;
mod routing;
mod running;

#[cfg(test)]
mod tests;

use running::AdvanceResult;
pub(super) use running::Running;

const TICK: Duration = Duration::from_millis(8);
const IDLE_BACKOFF_MAX_LEASED: Duration = Duration::from_millis(32);
const IDLE_BACKOFF_MAX_UNLEASED: Duration = Duration::from_millis(125);
const DEFAULT_RESTORE_COLS: u16 = 112;
const DEFAULT_RESTORE_ROWS: u16 = 26;
pub(super) const MAX_ANSI: usize = RENDER_LIMIT - 16 * 1024 - 5;

pub(super) const PHASE_INIT: u8 = 0;
pub(super) const PHASE_IDLE_RECV: u8 = 1;
pub(super) const PHASE_RESTART_STOP: u8 = 2;
pub(super) const PHASE_RESTART_SPAWN: u8 = 3;
pub(super) const PHASE_HANDLE_COMMAND: u8 = 4;
pub(super) const PHASE_ADVANCE_POLL: u8 = 5;
pub(super) const PHASE_ADVANCE_RENDER: u8 = 6;
pub(super) const PHASE_TICK_SLEEP: u8 = 7;
pub(super) const PHASE_DROP_STOP_SESSION: u8 = 8;
pub(super) const PHASE_DROP_STOP_TERMINAL: u8 = 9;
pub(super) const PHASE_DROP_REGISTRY: u8 = 10;
pub(super) const PHASE_EXITED: u8 = 11;

pub(super) fn phase_name(code: u8) -> &'static str {
    match code {
        PHASE_INIT => "init",
        PHASE_IDLE_RECV => "idle_recv",
        PHASE_RESTART_STOP => "restart_stop",
        PHASE_RESTART_SPAWN => "restart_spawn",
        PHASE_HANDLE_COMMAND => "handle_command",
        PHASE_ADVANCE_POLL => "advance_poll",
        PHASE_ADVANCE_RENDER => "advance_render",
        PHASE_TICK_SLEEP => "tick_sleep",
        PHASE_DROP_STOP_SESSION => "drop_stop_session",
        PHASE_DROP_STOP_TERMINAL => "drop_stop_terminal",
        PHASE_DROP_REGISTRY => "drop_registry",
        PHASE_EXITED => "exited",
        _ => "unknown",
    }
}

#[expect(clippy::too_many_arguments)]
pub(super) fn run_worker(
    scope: LaunchScope,
    recovery: Option<(RetainedTerminal, oneshot::Sender<Result<()>>)>,
    receiver: mpsc::Receiver<Command>,
    wakeup: Arc<WorkerWakeup>,
    live: Arc<AtomicBool>,
    viewing: Arc<AtomicBool>,
    screen_version: watch::Sender<u64>,
    phase: Arc<AtomicU8>,
) {
    let mut worker = Worker {
        scope,
        terminal: None,
        lease: None,
        wakeup,
        needs_poll: true,
        idle_backoff: TICK,
        live,
        viewing,
        screen_version,
        phase: Arc::clone(&phase),
        retaining: false,
    };
    if let Some((saved, ready)) = recovery {
        let result = Running::recover(saved, &worker.scope).map(|terminal| {
            worker.terminal = Some(terminal);
            worker.live.store(true, Ordering::Release);
            worker.bump_screen_version();
        });
        let recovered = result.is_ok();
        let _ = ready.send(result);
        if !recovered {
            phase.store(PHASE_EXITED, Ordering::Relaxed);
            return;
        }
    }
    worker.run(receiver);
    phase.store(PHASE_DROP_STOP_SESSION, Ordering::Relaxed);
    if let Some(terminal) = worker.terminal.as_mut() {
        terminal.stop_session();
    }
    phase.store(PHASE_DROP_STOP_TERMINAL, Ordering::Relaxed);
    worker.terminal = None;
    phase.store(PHASE_DROP_REGISTRY, Ordering::Relaxed);
    drop(worker);
    phase.store(PHASE_EXITED, Ordering::Relaxed);
}

pub(super) struct Worker {
    pub(super) scope: LaunchScope,
    pub(super) terminal: Option<Running>,
    pub(super) lease: Option<Lease>,
    wakeup: Arc<WorkerWakeup>,
    needs_poll: bool,
    idle_backoff: Duration,
    pub(super) live: Arc<AtomicBool>,
    pub(super) viewing: Arc<AtomicBool>,
    pub(super) screen_version: watch::Sender<u64>,
    phase: Arc<AtomicU8>,
    retaining: bool,
}

impl Worker {
    fn set_phase(&self, phase: u8) {
        self.phase.store(phase, Ordering::Relaxed);
    }

    fn run(&mut self, mut commands: mpsc::Receiver<Command>) {
        loop {
            if self.terminal.is_none() {
                self.set_phase(PHASE_IDLE_RECV);
                let Some(command) = commands.blocking_recv() else {
                    return;
                };
                self.handle(command);
            }
            let mut saw_command = false;
            for _ in 0..COMMAND_CAPACITY {
                match commands.try_recv() {
                    Ok(command) => {
                        saw_command = true;
                        self.handle(command);
                    }
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Closed) => return,
                }
            }
            if saw_command {
                self.idle_backoff = TICK;
            }
            let mode = self.input_mode();
            if self.needs_poll {
                self.needs_poll = false;
                let had_output = self.advance();
                if saw_command || had_output {
                    self.idle_backoff = TICK;
                } else {
                    let cap = if self.lease.is_some() {
                        IDLE_BACKOFF_MAX_LEASED
                    } else {
                        IDLE_BACKOFF_MAX_UNLEASED
                    };
                    self.idle_backoff = (self.idle_backoff.saturating_mul(2)).min(cap);
                }
            } else {
                self.advance_timers_only();
            }
            self.publish_mode_change(mode);
            if self.terminal.is_some() && commands.is_empty() {
                let (extra_fd, timeout) = self.next_wait();
                self.set_phase(PHASE_TICK_SLEEP);
                let outcome = self.wakeup.wait(extra_fd, timeout);
                if outcome.fd_ready {
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    if let Some(terminal) = self.terminal.as_mut() {
                        terminal.session.drain_event();
                    }
                    self.needs_poll = true;
                    self.idle_backoff = TICK;
                } else if outcome.command {
                    self.idle_backoff = TICK;
                } else if extra_fd.is_none()
                    || self.terminal.as_mut().is_some_and(|terminal| {
                        terminal.session.has_pending_local_input()
                            || terminal.session.local_render_held()
                    })
                {
                    self.needs_poll = true;
                }
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn next_wait(&mut self) -> (Option<std::os::fd::RawFd>, Option<Duration>) {
        let Some(terminal) = self.terminal.as_ref() else {
            return (None, None);
        };
        let extra_fd = if terminal.exit.is_none() {
            terminal.session.event_raw_fd()
        } else {
            None
        };
        let timeout = self.next_wait_timeout(extra_fd.is_some());
        (extra_fd, timeout)
    }

    #[cfg(windows)]
    fn next_wait(&mut self) -> (Option<()>, Option<Duration>) {
        if self.terminal.is_none() {
            return (None, None);
        }
        let timeout = self.next_wait_timeout(false);
        (None, timeout)
    }

    fn next_wait_timeout(&mut self, terminal_has_event_fd: bool) -> Option<Duration> {
        if self.needs_poll {
            return Some(Duration::ZERO);
        }
        let terminal = self.terminal.as_mut()?;
        if terminal.session.has_pending_local_input() {
            return Some(TICK);
        }
        let now = Instant::now();
        let mut best: Option<Duration> = None;
        let mut consider_deadline = |deadline: Instant| {
            let delay = deadline.saturating_duration_since(now);
            best = Some(best.map_or(delay, |prev| prev.min(delay)));
        };
        if let Some(lease) = self.lease.as_ref()
            && let Some(deadline) = lease.next_deadline(terminal.dirty)
        {
            consider_deadline(deadline);
        }
        if let Some(deadline) = terminal.session.next_local_compression_deadline() {
            consider_deadline(deadline);
        }
        if terminal.session.local_render_held() {
            consider_deadline(now + Duration::from_millis(50));
        }
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        if terminal.exit.is_none()
            && let Some(deadline) = terminal.process.next_probe_deadline()
        {
            consider_deadline(deadline);
        }
        if terminal.exit.is_none() {
            consider_deadline(terminal.last_resume_sweep + Duration::from_secs(1));
        }
        if !terminal_has_event_fd && terminal.exit.is_none() {
            let fallback = self.idle_backoff;
            best = Some(best.map_or(fallback, |prev| prev.min(fallback)));
        }
        best
    }

    fn advance_timers_only(&mut self) {
        self.revoke_if_disconnected();
        let Some(terminal) = &mut self.terminal else {
            return;
        };
        terminal.session.compress_local_if_idle();
        let mut obs = RegistryObservation::default();
        if terminal.exit.is_none() && terminal.last_resume_sweep.elapsed() >= Duration::from_secs(1)
        {
            terminal.last_resume_sweep = Instant::now();
            obs.sweep_program_resumes = true;
        }
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        if terminal.exit.is_none() {
            let sample = terminal.process.sample(false);
            obs.cwd = sample.cwd;
            obs.process = sample.process;
        }
        if !obs.is_empty() {
            let id = terminal.id;
            terminal.registry.defer(move |registry| {
                registry.record_terminal_observation(id, obs);
            });
        }
        let exited = terminal.is_held_exit();
        if let Some(lease) = &mut self.lease
            && lease.expire_input(&mut terminal.session, exited).is_err()
        {
            self.fail(overloaded(), false);
            return;
        }
        let lease_result = if let Some(lease) = &mut self.lease {
            self.phase.store(PHASE_ADVANCE_RENDER, Ordering::Relaxed);
            lease.render(terminal, &self.scope)
        } else {
            Ok(())
        };
        if lease_result.is_err() {
            self.revoke();
        }
        self.finish_exited();
    }

    fn handle(&mut self, command: Command) {
        self.set_phase(PHASE_HANDLE_COMMAND);
        self.revoke_if_disconnected();
        let mode = self.input_mode();
        match &command {
            Command::Restore(..)
            | Command::SyncIdleViewport { .. }
            | Command::Attach(..)
            | Command::Transfer(..)
            | Command::Thaw(..)
            | Command::Activate(..)
            | Command::Resume(..)
            | Command::FinishPluginInvoke { .. }
            | Command::SetColors(..)
            | Command::Restart(..)
            | Command::Action { .. } => {
                self.needs_poll = true;
            }
            _ => {}
        }
        match command {
            Command::Restore(launch, preferred_viewport, reply) => {
                if !reply.is_closed() {
                    let result = self.restore_terminal(launch, preferred_viewport);
                    let _ = reply.send(result);
                }
            }
            Command::SyncIdleViewport {
                viewport,
                location,
                keymap,
            } => {
                if self.lease.is_some() {
                    return;
                }
                if let Some(terminal) = self.terminal.as_mut().filter(|t| t.is_viewable()) {
                    let content = self.scope.content(viewport, location, keymap);
                    if matches!(
                        terminal.sync_idle_viewport(
                            content,
                            viewport.cell_width_px,
                            viewport.cell_height_px,
                        ),
                        Ok(true)
                    ) {
                        terminal.dirty = true;
                        self.bump_screen_version();
                    }
                }
            }
            Command::Attach(spec, reply) if !reply.is_closed() => {
                let _ = reply.send(self.attach(spec));
            }
            Command::Attach(_, _) => {}
            Command::Fence(route, reply) => {
                if !reply.is_closed() {
                    let _ = reply.send(self.fence(route));
                }
            }
            Command::RetireView(route, reply) => {
                if self.lease.as_ref().is_some_and(|lease| {
                    lease.route.client_id == route.client_id
                        && lease.route.connection_generation == route.connection_generation
                }) {
                    self.revoke();
                }
                let _ = reply.send(Ok(()));
            }
            Command::Freeze(route, reply) => {
                if !reply.is_closed() {
                    let _ = reply.send(self.freeze(route));
                }
            }
            Command::Thaw(route, reply) => {
                if !reply.is_closed() {
                    let _ = reply.send(self.thaw(route));
                }
            }
            Command::Activate(route, viewport, reply) => {
                if !reply.is_closed() {
                    let _ = reply.send(self.activate(route, viewport));
                }
            }
            Command::Resume(route) => {
                if let Some(lease) = &mut self.lease
                    && lease.route == route
                {
                    lease.switch_pending = false;
                    if let Some(flight) = &mut lease.in_flight {
                        flight.sent = Instant::now();
                    }
                }
            }
            Command::FinishPluginInvoke { route, notice } => {
                if let Some(lease) = &mut self.lease
                    && lease.route == route
                {
                    lease.switch_pending = false;
                    if let Some(flight) = &mut lease.in_flight {
                        flight.sent = Instant::now();
                    }
                    lease.set_notice(notice);
                    lease.navigation_dirty = true;
                }
            }
            Command::Preview(reply) => {
                if !reply.is_closed() {
                    let _ = reply.send(self.preview());
                }
            }
            Command::PreviewSnapshot(reply) => {
                if !reply.is_closed() {
                    let _ = reply.send(self.preview_snapshot());
                }
            }
            Command::Transfer(route, spec, reply) => {
                if !reply.is_closed() && !spec.events.is_closed() {
                    let _ = reply.send(self.transfer(route, spec));
                }
            }
            Command::History(route, shell_only, reply) => {
                if !reply.is_closed() {
                    let _ = reply.send(self.history(route, shell_only));
                }
            }
            Command::SetColors(route, colors, reply) => {
                if !reply.is_closed() {
                    let _ = reply.send(self.set_colors(route, colors));
                }
            }
            Command::Retain(retain, reply) => {
                if !reply.is_closed() {
                    let _ = reply.send(self.retain(retain));
                }
            }
            Command::ExportColdSnapshot {
                include_kitty_images,
                max_compressed_bytes,
                reply,
            } => {
                if !reply.is_closed() {
                    let _ = reply.send(
                        self.export_cold_snapshot(include_kitty_images, max_compressed_bytes),
                    );
                }
            }
            Command::Restart(cwd, launch_override, reply) => {
                if !reply.is_closed() {
                    let _ = reply.send(self.restart(cwd, launch_override));
                }
            }
            Command::Action {
                client,
                request_id,
                action,
            } => {
                if let Err(fault) = self.apply(client, request_id.clone(), action)
                    && let Some(lease) = &self.lease
                    && lease.route.client_id == client
                    && lease
                        .events
                        .try_send(Event::Error { request_id, fault })
                        .is_err()
                {
                    self.revoke();
                }
            }
        }
        self.publish_mode_change(mode);
    }

    fn restore_terminal(
        &mut self,
        launch: Launch,
        preferred_viewport: Option<(super::ui::status::TuiViewport, super::ui::keys::Keymap)>,
    ) -> Reply<Uuid> {
        if self.terminal.is_some() || self.lease.is_some() {
            return Err(ProtocolFault::new(
                "TerminalExists",
                "pane already has a terminal",
            ));
        }
        let cold_seed = load_cold_seed(&self.scope);
        let initial_viewport = preferred_viewport
            .map(|(viewport, keymap)| self.scope.content(viewport, self.scope.location, keymap))
            .or_else(|| cold_seed.as_ref().and_then(|seed| seed.viewport))
            .unwrap_or_else(|| {
                Viewport::new(DEFAULT_RESTORE_COLS, DEFAULT_RESTORE_ROWS)
                    .expect("valid restore size")
            });
        Running::spawn(launch, initial_viewport, &self.scope, cold_seed)
            .map(|mut terminal| {
                if let Some((viewport, _)) = preferred_viewport
                    && (viewport.cell_width_px > 0 || viewport.cell_height_px > 0)
                {
                    let _ = terminal.resize_with_cell_size(
                        initial_viewport,
                        viewport.cell_width_px,
                        viewport.cell_height_px,
                    );
                }
                let id = terminal.id;
                self.terminal = Some(terminal);
                self.live.store(true, Ordering::Release);
                self.bump_screen_version();
                id
            })
            .map_err(|error| {
                let detail: String = error
                    .to_string()
                    .chars()
                    .filter(|ch| !ch.is_control())
                    .take(256)
                    .collect();
                let msg = if detail.is_empty() {
                    "could not start the saved command; check its installation on the daemon host"
                        .to_owned()
                } else {
                    format!("could not start the saved command: {detail}")
                };
                ProtocolFault::new("TerminalStartFailed", &msg)
            })
    }

    fn input_mode(&self) -> Option<InputMode> {
        self.lease.as_ref().map(Lease::input_mode)
    }

    pub(super) fn bump_screen_version(&self) {
        bump_version(&self.screen_version);
    }

    fn preview(&mut self) -> Reply<super::handle::PreviewFrame> {
        let running = self
            .terminal
            .as_mut()
            .filter(|terminal| terminal.is_viewable())
            .ok_or_else(terminal_fault)?;
        let (viewport, ansi, wrapped_rows) =
            running.session.preview().map_err(|_| terminal_fault())?;
        if ansi.len() > MAX_ANSI {
            return Err(terminal_fault());
        }
        Ok((viewport, ansi, wrapped_rows))
    }

    fn preview_snapshot(&mut self) -> Reply<(Viewport, Arc<ScreenSnapshot>)> {
        let running = self
            .terminal
            .as_mut()
            .filter(|terminal| terminal.is_viewable())
            .ok_or_else(terminal_fault)?;
        running
            .session
            .preview_snapshot()
            .map_err(|_| terminal_fault())
    }

    fn history(
        &mut self,
        route: InputRoute,
        shell_only: bool,
    ) -> Reply<corvid_protocol::wire::TerminalHistory> {
        if self
            .lease
            .as_ref()
            .is_none_or(|lease| lease.route != route || lease.switch_pending)
        {
            return Err(stale_route());
        }
        let terminal = self
            .terminal
            .as_mut()
            .filter(|terminal| terminal.is_viewable())
            .ok_or_else(terminal_fault)?;
        terminal
            .session
            .history(shell_only)
            .map_err(|_| terminal_fault())
    }

    fn set_colors(
        &mut self,
        route: InputRoute,
        colors: corvid_protocol::wire::TerminalColors,
    ) -> Reply<()> {
        if self
            .lease
            .as_ref()
            .is_none_or(|lease| lease.route != route || !lease.armed || lease.frozen)
        {
            return Err(stale_route());
        }
        let terminal = self
            .terminal
            .as_mut()
            .filter(|terminal| terminal.is_viewable())
            .ok_or_else(terminal_fault)?;
        terminal
            .session
            .set_colors(colors)
            .map_err(|_| terminal_fault())
    }

    fn publish_mode_change(&self, previous: Option<InputMode>) {
        let Some(lease) = self
            .lease
            .as_ref()
            .filter(|lease| lease.armed && !lease.frozen)
        else {
            return;
        };
        let mode = lease.input_mode();
        if previous.is_some_and(|previous| previous != mode) {
            let route = lease.route;
            self.scope
                .registry
                .defer(move |registry| registry.record_input_mode(route, mode));
        }
    }

    fn export_cold_snapshot(
        &mut self,
        include_kitty_images: bool,
        max_compressed_bytes: u64,
    ) -> Reply<Option<crate::sync::cold_snapshots::ExportedColdSnapshot>> {
        if self.retaining {
            return Ok(None);
        }
        let Some(terminal) = self.terminal.as_mut().filter(|t| t.is_viewable()) else {
            return Ok(None);
        };
        let host_root = self.scope.host.as_ref().map(|host| host.root.as_path());
        terminal
            .session
            .export_cold_snapshot(host_root, include_kitty_images, max_compressed_bytes)
            .map(Some)
            .map_err(|_| terminal_fault())
    }

    fn retain(&mut self, retain: bool) -> Reply<Option<RetainedTerminal>> {
        if !retain && !self.retaining {
            return Ok(None);
        }
        let Some(terminal) = self
            .terminal
            .as_mut()
            .filter(|terminal| terminal.exit.is_none())
        else {
            return Ok(None);
        };
        if retain
            && (terminal.session.paste_pending()
                || self.lease.as_ref().is_some_and(|lease| {
                    lease.paste.is_some()
                        || lease.switch_pending
                        || (lease.frozen && !self.retaining)
                }))
        {
            return Err(input_busy());
        }
        let live = terminal
            .session
            .retain(retain)
            .map_err(|_| terminal_fault())?;
        if retain && !live {
            return Err(ProtocolFault::new(
                "DaemonBusy",
                "a live terminal cannot be handed to the replacement daemon",
            ));
        }
        if let Some(lease) = &mut self.lease {
            lease.frozen = retain;
            lease.leader = None;
            lease.command_help = false;
            lease.host_outdated = false;
            lease.naming = None;
        }
        self.retaining = retain;
        Ok(live.then_some(RetainedTerminal {
            id: terminal.id,
            shell: terminal.shell,
            host_id: terminal.session.host_id(),
        }))
    }

    fn restart(
        &mut self,
        cwd: Option<std::path::PathBuf>,
        launch_override: Option<Launch>,
    ) -> Reply<(Uuid, Option<InputRoute>)> {
        if self.retaining
            || self
                .lease
                .as_ref()
                .is_some_and(|lease| lease.frozen || lease.switch_pending)
        {
            return Err(input_busy());
        }
        if let Some(dir) = &cwd
            && !dir.is_dir()
        {
            return Err(ProtocolFault::new(
                "InvalidArgument",
                "workspace directory is unavailable",
            ));
        }
        let viewport = if let Some(lease) = &self.lease {
            self.scope
                .content(lease.viewport, lease.location, lease.keymap)
        } else {
            Viewport::new(80, 24).expect("default viewport")
        };
        if let Some(mut old) = self.terminal.take() {
            self.set_phase(PHASE_RESTART_STOP);
            old.stop_session();
        }
        if let Some(snapshots) = &self.scope.snapshots {
            snapshots.remove_pane(self.scope.location.pane);
        }
        self.set_phase(PHASE_RESTART_SPAWN);
        let launch = launch_override.unwrap_or_else(|| Launch {
            cwd,
            ..Default::default()
        });
        let spawned = Running::spawn(launch, viewport, &self.scope, None).map_err(|error| {
            self.live.store(false, Ordering::Release);
            self.revoke();
            ProtocolFault::new("TerminalUnavailable", &error.to_string())
        })?;
        let new_id = spawned.id;
        self.terminal = Some(spawned);
        self.live.store(true, Ordering::Release);
        let route = if let Some(lease) = &mut self.lease {
            lease.route.terminal_id = new_id;
            lease.render_generation = lease.render_generation.checked_add(1).unwrap_or(1);
            lease.previous = None;
            lease.in_flight = None;
            lease.status = None;
            lease.sent_images.clear();
            lease.pending_image_upload = None;
            lease.paste = None;
            lease.leader = None;
            lease.command_help = false;
            lease.host_outdated = false;
            lease.naming = None;
            lease.armed = true;
            lease.next_frame = Instant::now();
            Some(lease.route)
        } else {
            None
        };
        self.bump_screen_version();
        Ok((new_id, route))
    }

    fn advance(&mut self) -> bool {
        self.revoke_if_disconnected();
        let Some(terminal) = &mut self.terminal else {
            return false;
        };
        let was_exited = terminal.exit.is_some();
        let clipboard_route = self.lease.as_ref().and_then(Lease::clipboard_route);
        let notifications_route = self.lease.as_ref().and_then(Lease::notifications_route);
        self.phase.store(PHASE_ADVANCE_POLL, Ordering::Relaxed);
        let result = terminal.advance(clipboard_route);
        self.phase.store(PHASE_HANDLE_COMMAND, Ordering::Relaxed);
        let AdvanceResult {
            failure,
            clipboard,
            notifications,
            dnd_requests,
            output,
        } = match result {
            Ok(result) => result,
            Err(_) => {
                self.fail(terminal_fault(), true);
                return false;
            }
        };
        if output {
            bump_version(&self.screen_version);
        }
        if terminal.is_clean_exit() {
            self.live.store(false, Ordering::Release);
            if let Some(lease) = &mut self.lease {
                lease.command_help = false;
                lease.naming = None;
                lease.overlay = None;
                lease.history = None;
                lease.notice = None;
            }
            if let Some(failure) = failure {
                self.write_failed(failure);
                self.finish_exited();
                return false;
            }
        } else if terminal.is_held_exit() {
            if !was_exited {
                terminal.dirty = true;
                bump_version(&self.screen_version);
                if failure.is_some()
                    || self
                        .lease
                        .as_ref()
                        .is_some_and(|lease| lease.paste.is_some())
                {
                    if let Some(lease) = &mut self.lease {
                        lease.paste = None;
                    }
                    let _ = terminal.fence_input();
                }
            }
        } else if let Some(error) = failure {
            self.write_failed(error);
            return false;
        }
        let exited = terminal.is_held_exit();
        if let Some(lease) = &mut self.lease
            && lease.expire_input(&mut terminal.session, exited).is_err()
        {
            self.fail(overloaded(), false);
            return false;
        }
        if let Some(text) = clipboard
            && let Some(lease) = &self.lease
            && let Some(route) = clipboard_route
            && lease.events.is_empty()
        {
            // Keep space for view changes and renders even if the PTY floods copies.
            let _ = lease.events.try_send(Event::ClipboardWrite {
                route,
                text,
                user_initiated: false,
            });
        }
        if let Some(lease) = &self.lease
            && let Some(route) = notifications_route
        {
            for notification in notifications {
                if lease
                    .events
                    .try_send(Event::TerminalNotification {
                        route,
                        notification,
                    })
                    .is_err()
                {
                    break;
                }
            }
        }
        if let Some(lease) = &self.lease
            && lease.armed
            && !lease.frozen
            && !lease.switch_pending
            && lease.keymap.kitty_dnd
        {
            for mut request in dnd_requests {
                request.pane_id = lease.location.pane.to_string();
                if lease
                    .events
                    .try_send(Event::TerminalDndRequest {
                        route: lease.route,
                        request,
                    })
                    .is_err()
                {
                    break;
                }
            }
        }
        let lease_result = if let Some(lease) = &mut self.lease {
            self.phase.store(PHASE_ADVANCE_RENDER, Ordering::Relaxed);
            lease.render(terminal, &self.scope)
        } else {
            Ok(())
        };
        if lease_result.is_err() {
            self.revoke();
        }
        self.finish_exited();
        output
    }

    fn write_failed(&mut self, error: WriteFailure) {
        if error.kind == Kind::Reply {
            self.fail(terminal_fault(), true);
            return;
        }
        let fault = if error.partial {
            ProtocolFault::new(
                "PartialDelivery",
                "input was partially written; inspect the terminal before retrying",
            )
        } else {
            ProtocolFault::new("InputFailed", "PTY input write failed before delivery")
        };
        self.fail(fault, false);
    }

    fn fail(&mut self, fault: ProtocolFault, terminal_failed: bool) {
        if let Some(lease) = &self.lease {
            let _ = lease.events.try_send(Event::Error {
                request_id: None,
                fault,
            });
        }
        self.revoke();
        if terminal_failed {
            self.terminal = None;
            self.live.store(false, Ordering::Release);
        }
    }

    fn finish_exited(&mut self) {
        let Some(terminal) = &mut self.terminal else {
            return;
        };
        let Some(status) = terminal
            .exit
            .as_ref()
            .filter(|status| status.success())
            .cloned()
        else {
            return;
        };
        if let Some(lease) = &self.lease {
            if terminal.dirty || lease.in_flight.is_some() {
                return;
            }
            if lease
                .events
                .try_send(Event::Exited {
                    terminal_id: terminal.id,
                    status,
                })
                .is_ok()
            {
                terminal.notified_client = Some(lease.route.client_id);
            }
        }
        self.lease = None;
        self.viewing.store(false, Ordering::Release);
        self.terminal = None;
    }

    fn revoke_if_disconnected(&mut self) {
        if self.lease.as_ref().is_some_and(|lease| {
            lease.events.is_closed()
                || lease_render_timed_out(
                    lease.frozen,
                    lease.switch_pending,
                    lease.in_flight.as_ref().map(|flight| flight.sent.elapsed()),
                    COMMAND_TIMEOUT,
                )
        }) {
            self.revoke();
        }
    }

    pub(super) fn revoke(&mut self) {
        self.lease = None;
        self.viewing.store(false, Ordering::Release);
        if let Some(terminal) = &mut self.terminal {
            terminal.sync_kitty_graphics_policy(false);
            if terminal.fence_input().is_err() {
                self.terminal = None;
                self.live.store(false, Ordering::Release);
            }
        }
    }
}

pub(super) fn lease_render_timed_out(
    frozen: bool,
    switch_pending: bool,
    in_flight_elapsed: Option<Duration>,
    timeout: Duration,
) -> bool {
    !frozen && !switch_pending && in_flight_elapsed.is_some_and(|elapsed| elapsed >= timeout)
}

pub(super) fn bump_version(screen_version: &watch::Sender<u64>) {
    screen_version.send_modify(|version| {
        *version = version.wrapping_add(1);
    });
}

pub(super) fn load_cold_seed(
    scope: &LaunchScope,
) -> Option<crate::sync::cold_snapshots::ColdSnapshotSeed> {
    scope
        .snapshots
        .as_ref()?
        .load_for_restore(scope.location.pane)
}
