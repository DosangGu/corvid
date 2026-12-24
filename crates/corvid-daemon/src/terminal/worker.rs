use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use corvid_async::{mpsc, oneshot, watch};
use corvid_core::layout::CwdSource;
use corvid_core::{InputRoute, Viewport};
use corvid_protocol::{COMMAND_TIMEOUT, ProtocolFault, RENDER_LIMIT};
use portable_pty::ExitStatus;
use uuid::Uuid;

use crate::workspaces::{RegistryObservation, WeakRegistry};

use super::backend::Backend;
use super::handle::{
    Action, AttachSpec, COMMAND_CAPACITY, Command, Event, Reply, input_busy, overloaded,
    stale_route, terminal_fault,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::launch::TerminalProcess;
use super::launch::{Launch, LaunchScope, RetainedTerminal, local_hostname, spawn_error_message};
use super::lease::{Lease, encode_mouse_click};
use super::screen::ScreenSnapshot;
use super::ui::history_view::HistoryView;
use super::ui::keys::{InputMode, KeyCommand};
use super::ui::navigation::Overlay;
use super::ui::paste::Paste;
use super::ui::status::TuiViewport;
use super::wakeup::WorkerWakeup;
use corvid_vt::input::{Kind, WriteFailure};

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

struct Worker {
    scope: LaunchScope,
    terminal: Option<Running>,
    lease: Option<Lease>,
    wakeup: Arc<WorkerWakeup>,
    needs_poll: bool,
    idle_backoff: Duration,
    live: Arc<AtomicBool>,
    viewing: Arc<AtomicBool>,
    screen_version: watch::Sender<u64>,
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
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if terminal.exit.is_none()
            && let Some(deadline) = terminal.process.next_probe_deadline()
        {
            consider_deadline(deadline);
        }
        if terminal.has_program_resume_records {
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
        if terminal.has_program_resume_records
            && terminal.last_resume_sweep.elapsed() >= Duration::from_secs(1)
        {
            terminal.last_resume_sweep = Instant::now();
            obs.sweep_program_resumes = true;
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if terminal.exit.is_none()
            && let Some(cwd) = terminal.process.sample(false)
        {
            obs.cwd = Some(cwd);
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
                    let result = if self.terminal.is_some() || self.lease.is_some() {
                        Err(ProtocolFault::new(
                            "TerminalExists",
                            "pane already has a terminal",
                        ))
                    } else {
                        let cold_seed = load_cold_seed(&self.scope);
                        let initial_viewport = preferred_viewport
                            .map(|(viewport, keymap)| {
                                self.scope.content(viewport, self.scope.location, keymap)
                            })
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
                    };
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

    fn input_mode(&self) -> Option<InputMode> {
        self.lease.as_ref().map(Lease::input_mode)
    }

    fn bump_screen_version(&self) {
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

    fn attach(&mut self, spec: AttachSpec) -> Reply<InputRoute> {
        if self.lease.is_some() {
            return Err(ProtocolFault::new(
                "WorkspaceBusy",
                "workspace already has a writer",
            ));
        }
        let content = self
            .scope
            .content(spec.viewport, spec.location, spec.keymap);
        let launch = spec
            .launch
            .filter(|launch| !launch.if_empty || self.terminal.is_none());
        match (&mut self.terminal, launch) {
            (Some(terminal), None) if !terminal.is_viewable() => return Err(terminal_fault()),
            (Some(_), None) if spec.dormant => {}
            (Some(terminal), None) => {
                terminal
                    .resize_with_cell_size(
                        content,
                        spec.viewport.cell_width_px,
                        spec.viewport.cell_height_px,
                    )
                    .map_err(|_| terminal_fault())?;
                self.bump_screen_version();
            }
            (Some(_), Some(_)) => {
                return Err(ProtocolFault::new(
                    "TerminalExists",
                    "attach to the existing terminal",
                ));
            }
            (None, Some(launch)) => {
                let display_label = launch.display_label.clone();
                let cold_seed = load_cold_seed(&self.scope);
                self.terminal = Some(
                    Running::spawn(launch, content, &self.scope, cold_seed).map_err(|error| {
                        ProtocolFault::new(
                            "TerminalStartFailed",
                            &spawn_error_message(display_label.as_deref(), &error),
                        )
                    })?,
                );
                self.live.store(true, Ordering::Release);
                self.bump_screen_version();
            }
            (None, None) => {
                return Err(ProtocolFault::new(
                    "NoTerminal",
                    "no terminal is running in this pane",
                ));
            }
        }
        let terminal = self.terminal.as_mut().ok_or_else(terminal_fault)?;
        if let Some(colors) = spec.terminal_colors {
            let _ = terminal.session.set_colors(*colors);
        }
        terminal.dirty = true;
        let route = InputRoute {
            client_id: spec.client_id,
            terminal_id: terminal.id,
            connection_generation: spec.generation,
            view_revision: spec.revision,
            writer_lease_generation: spec.lease_generation,
        };
        self.lease = Some(Lease::new(
            route,
            spec.events,
            !spec.dormant,
            spec.keymap,
            spec.viewport,
            spec.location,
            spec.palette_shortcut_hint,
        ));
        self.viewing.store(true, Ordering::Release);
        Ok(route)
    }

    fn fence(&mut self, route: InputRoute) -> Reply<bool> {
        let lease = self
            .lease
            .as_ref()
            .filter(|lease| lease.armed && lease.route == route)
            .ok_or_else(stale_route)?;
        let terminal = self.terminal.as_ref().ok_or_else(terminal_fault)?;
        if terminal.session.paste_pending() {
            return Err(input_busy());
        }
        let discarded = lease.paste.is_some();
        self.revoke();
        Ok(discarded)
    }

    fn transfer(
        &mut self,
        route: InputRoute,
        spec: AttachSpec,
    ) -> Reply<(InputRoute, mpsc::Sender<Event>)> {
        let lease = self
            .lease
            .as_ref()
            .filter(|lease| lease.route == route && lease.armed && lease.location == spec.location)
            .ok_or_else(stale_route)?;
        let terminal = self
            .terminal
            .as_mut()
            .filter(|terminal| terminal.is_viewable())
            .ok_or_else(terminal_fault)?;
        if lease.frozen
            || lease.switch_pending
            || lease.paste.is_some()
            || terminal.session.paste_pending()
        {
            return Err(input_busy());
        }
        terminal
            .resize_active_with_cell_size(
                self.scope
                    .content(spec.viewport, spec.location, spec.keymap),
                spec.viewport.cell_width_px,
                spec.viewport.cell_height_px,
            )
            .map_err(|_| input_busy())?;
        // Keep the retired connection's event stream alive through the registry commit.
        let previous_events = lease.events.clone();
        let route = InputRoute {
            client_id: spec.client_id,
            terminal_id: terminal.id,
            connection_generation: spec.generation,
            view_revision: spec.revision,
            writer_lease_generation: spec.lease_generation,
        };
        let lease = Lease::new(
            route,
            spec.events,
            true,
            spec.keymap,
            spec.viewport,
            spec.location,
            spec.palette_shortcut_hint,
        );
        self.lease = Some(lease);
        terminal.dirty = true;
        Ok((route, previous_events))
    }

    fn freeze(&mut self, route: InputRoute) -> Reply<()> {
        let lease = self
            .lease
            .as_mut()
            .filter(|lease| lease.armed && lease.route == route && !lease.frozen)
            .ok_or_else(stale_route)?;
        let terminal = self
            .terminal
            .as_mut()
            .filter(|terminal| terminal.is_viewable())
            .ok_or_else(terminal_fault)?;
        if lease.switch_pending || lease.paste.is_some() || terminal.session.paste_pending() {
            return Err(input_busy());
        }
        terminal.fence_input().map_err(|_| input_busy())?;
        lease.frozen = true;
        lease.leader = None;
        lease.command_help = false;
        lease.naming = None;
        Ok(())
    }

    fn thaw(&mut self, route: InputRoute) -> Reply<InputRoute> {
        let lease = self
            .lease
            .as_mut()
            .filter(|lease| lease.armed && lease.route == route && lease.frozen)
            .ok_or_else(stale_route)?;
        let terminal = self
            .terminal
            .as_mut()
            .filter(|terminal| terminal.is_viewable())
            .ok_or_else(terminal_fault)?;
        let revision = route.view_revision.checked_add(1).ok_or_else(overloaded)?;
        let generation = lease
            .render_generation
            .checked_add(1)
            .ok_or_else(overloaded)?;
        lease.route.view_revision = revision;
        lease.render_generation = generation;
        lease.previous = None;
        lease.in_flight = None;
        lease.frozen = false;
        terminal.dirty = true;
        Ok(lease.route)
    }

    fn activate(&mut self, route: InputRoute, viewport: TuiViewport) -> Reply<()> {
        let lease = self
            .lease
            .as_mut()
            .filter(|lease| !lease.armed && lease.route == route)
            .ok_or_else(stale_route)?;
        let terminal = self
            .terminal
            .as_mut()
            .filter(|terminal| terminal.is_viewable())
            .ok_or_else(terminal_fault)?;
        terminal
            .resize_with_cell_size(
                self.scope.content(viewport, lease.location, lease.keymap),
                viewport.cell_width_px,
                viewport.cell_height_px,
            )
            .map_err(|_| terminal_fault())?;
        lease.viewport = viewport;
        terminal.dirty = true;
        lease.armed = true;
        self.bump_screen_version();
        Ok(())
    }

    fn apply(&mut self, client: Uuid, request_id: Option<String>, action: Action) -> Reply<()> {
        let lease = self
            .lease
            .as_mut()
            .filter(|lease| lease.armed && lease.route.client_id == client)
            .ok_or_else(stale_route)?;
        let terminal = self.terminal.as_mut().ok_or_else(terminal_fault)?;
        if lease.frozen && !matches!(action, Action::FrameApplied { .. } | Action::Ping) {
            return Err(stale_route());
        }
        if lease.switch_pending
            && !matches!(
                action,
                Action::FrameApplied { .. } | Action::Ping | Action::Rejected(_)
            )
        {
            return Ok(());
        }
        match action {
            Action::Input {
                route,
                sequence,
                bytes,
            } => {
                lease.check_input(route, sequence, terminal)?;
                let passthrough = lease.input_mode() == InputMode::Passthrough && !bytes.is_empty();
                let exited = terminal.is_held_exit();
                let display = lease
                    .keymap
                    .workspace_ui
                    .then(|| self.scope.metadata.display());
                let command = lease.keys(
                    sequence,
                    bytes,
                    &mut terminal.session,
                    display.as_ref().map(|display| display.layout.as_ref()),
                    &self.scope,
                    exited,
                )?;
                if !exited
                    && passthrough
                    && command.is_none()
                    && lease.input_mode() == InputMode::Passthrough
                {
                    let id = terminal.id;
                    self.scope
                        .registry
                        .request(move |registry| registry.record_terminal_input(id));
                }
                match command {
                    Some(KeyCommand::BeginRename(target_tab)) => {
                        let display = display.unwrap_or_else(|| self.scope.metadata.display());
                        let tab_id = target_tab.unwrap_or(lease.location.tab);
                        let (label, manual) = display
                            .layout
                            .workspaces
                            .iter()
                            .find(|workspace| workspace.id == lease.location.workspace)
                            .and_then(|workspace| {
                                workspace
                                    .tabs
                                    .iter()
                                    .enumerate()
                                    .find(|(_, tab)| tab.id == tab_id)
                                    .map(|(index, tab)| {
                                        (
                                            tab.display_name(index, &display.titles),
                                            tab.manual_name.as_deref(),
                                        )
                                    })
                            })
                            .unwrap_or_else(|| (String::new(), None));
                        lease.naming = Some(super::ui::rename::NameEditor::for_tab(
                            tab_id, &label, manual,
                        ));
                    }
                    Some(KeyCommand::RenameTab { tab, name }) => {
                        if lease
                            .events
                            .try_send(Event::RenameTab {
                                route: lease.route,
                                tab,
                                name,
                            })
                            .is_err()
                        {
                            self.revoke();
                        }
                    }
                    None => {}
                    Some(KeyCommand::Detach) => {
                        let _ = lease.events.try_send(Event::Detached);
                        self.revoke();
                    }
                    Some(KeyCommand::Tab(command)) => {
                        lease.switch_pending = true;
                        if lease.events.try_send(Event::Tab(command)).is_err() {
                            self.revoke();
                        }
                    }
                    Some(KeyCommand::RequestRestartPane) => {
                        lease.confirm_restart = true;
                        lease.set_notice(
                            "Restart this pane with updated terminal host? Running jobs will stop. [y/N]",
                        );
                    }
                    Some(KeyCommand::ConfirmRestartPane) => {
                        lease.confirm_restart = false;
                        lease.notice = None;
                        if lease
                            .events
                            .try_send(Event::Restart(lease.location))
                            .is_err()
                        {
                            self.revoke();
                        }
                    }
                    Some(KeyCommand::Browse(kind)) => {
                        let display = display.expect("workspace navigation has a layout");
                        lease.overlay = Some(Overlay::open(kind, &display.layout, lease.location));
                    }
                    Some(KeyCommand::InvokePlugin {
                        plugin_id,
                        action_id,
                        title,
                    }) => match self.scope.invoke_plugin_command(&plugin_id, &action_id) {
                        Ok(Some(req)) => {
                            if !corvid_protocol::valid_launcher_argv(&req.argv) {
                                lease.set_notice(format!(
                                    "Plugin '{plugin_id}' provided an invalid launch command."
                                ));
                            } else {
                                let axis = match req.target {
                                    corvid_extension_host::PluginLaunchTarget::SplitHorizontal
                                        if lease.keymap.panes =>
                                    {
                                        Some(corvid_core::layout::Axis::Horizontal)
                                    }
                                    corvid_extension_host::PluginLaunchTarget::SplitVertical
                                        if lease.keymap.panes =>
                                    {
                                        Some(corvid_core::layout::Axis::Vertical)
                                    }
                                    _ => None,
                                };
                                let cmd = super::ui::keys::TabCommand::Launch {
                                    launch: Launch {
                                        argv: req
                                            .argv
                                            .into_iter()
                                            .map(std::ffi::OsString::from)
                                            .collect(),
                                        display_label: Some(req.label),
                                        use_shell_env: true,
                                        ..Default::default()
                                    },
                                    axis,
                                };
                                lease.switch_pending = true;
                                lease.navigation_dirty = true;
                                if lease.events.try_send(Event::Tab(cmd)).is_err() {
                                    self.revoke();
                                }
                            }
                        }
                        Ok(None) => {
                            lease.set_notice(format!("Ran {title}"));
                            lease.navigation_dirty = true;
                        }
                        Err(message) => {
                            lease.set_notice(message);
                            lease.navigation_dirty = true;
                        }
                    },
                    Some(KeyCommand::PreviousCommand) => {
                        let rows = lease.history_rows();
                        match terminal.session.history(false) {
                            Ok(history) => match HistoryView::open_previous(history, rows) {
                                Ok(view) => {
                                    lease.history = Some(view);
                                    lease.navigation_dirty = true;
                                }
                                Err(message) => lease.set_notice(message),
                            },
                            Err(_) => lease.set_notice("Terminal history is unavailable."),
                        }
                    }
                    Some(KeyCommand::CopyLastOutput) => match terminal.session.history(false) {
                        Ok(history) => {
                            match corvid_protocol::history::last_command_output(&history) {
                                Ok(output)
                                    if corvid_protocol::valid_clipboard_text(&output.text) =>
                                {
                                    let _ = lease.events.try_send(Event::ClipboardWrite {
                                        route: lease.route,
                                        text: output.text,
                                        user_initiated: true,
                                    });
                                    lease.set_notice(if output.truncated {
                                        "Copied last command output (older rows omitted)"
                                    } else {
                                        "Copied last command output"
                                    });
                                }
                                Ok(_) => lease.set_notice(
                                    "Last command output exceeds the 64 KiB clipboard limit.",
                                ),
                                Err(corvid_protocol::history::CommandOutputError::NoCommands) => {
                                    lease.set_notice("No command markers in this terminal.");
                                }
                                Err(corvid_protocol::history::CommandOutputError::NoOutput) => {
                                    lease.set_notice("Last command produced no output.");
                                }
                            }
                        }
                        Err(_) => lease.set_notice("Terminal history is unavailable."),
                    },
                    Some(KeyCommand::End(target)) => {
                        lease.switch_pending = true;
                        if lease.events.try_send(Event::Close(target)).is_err() {
                            self.revoke();
                        }
                    }
                    Some(KeyCommand::Click(pane, mouse)) => {
                        lease.switch_pending = true;
                        if lease.events.try_send(Event::Click(pane, mouse)).is_err() {
                            self.revoke();
                        }
                    }
                    Some(KeyCommand::DisconnectOthers)
                        if lease.events.try_send(Event::DisconnectOthers).is_err() =>
                    {
                        self.revoke();
                    }
                    Some(KeyCommand::DisconnectOthers) => {}
                }
            }
            Action::ToggleCommandPalette { route } => {
                if route != lease.route || terminal.is_clean_exit() {
                    return Err(stale_route());
                }
                if lease.paste.is_some() {
                    return Err(input_busy());
                }
                if lease.leader.is_some() {
                    let exited = terminal.is_held_exit();
                    lease.leader = None;
                    let _ = exited;
                }
                lease.command_help = false;
                lease.confirm_restart = false;
                lease.notice = None;
                lease.naming = None;
                if lease.is_command_palette_open() {
                    lease.overlay = None;
                } else if lease.keymap.workspace_ui {
                    let display = self.scope.metadata.display();
                    lease.overlay = Some(super::ui::navigation::Overlay::open(
                        super::ui::navigation::Kind::Commands,
                        &display.layout,
                        lease.location,
                    ));
                }
                lease.navigation_dirty = true;
            }
            Action::MouseClick { route, mouse } => {
                if route != lease.route || !lease.keymap.workspace_ui {
                    return Err(stale_route());
                }
                // Refresh the hosted renderer's input mode after the route has changed.
                let size = self
                    .scope
                    .content(lease.viewport, lease.location, lease.keymap);
                terminal
                    .session
                    .render(None, size, None)
                    .map_err(|_| terminal_fault())?;
                if !terminal.is_held_exit() {
                    let (bytes, swallow) =
                        encode_mouse_click(mouse, &terminal.session.rendered_meta());
                    if !bytes.is_empty() {
                        if !terminal.session.keys(bytes) {
                            return Err(overloaded());
                        }
                        lease.swallow_release = swallow;
                    }
                }
            }
            Action::PasteBegin {
                route,
                sequence,
                id,
            } => {
                lease.check_input(route, sequence, terminal)?;
                if terminal.session.paste_pending() {
                    return Err(input_busy());
                }
                if !lease.command_help && lease.naming.is_none() {
                    let exited = terminal.is_held_exit();
                    lease.flush_leader(&mut terminal.session, exited)?;
                }
                lease.paste = Some(Paste::new(id, route, request_id));
                lease.input_sequence = sequence;
            }
            Action::PasteChunk { id, bytes } => {
                let mut paste = lease.paste.take().ok_or_else(stale_route)?;
                paste.check(id, lease.route)?;
                paste.append(&bytes)?;
                lease.paste = Some(paste);
            }
            Action::PasteEnd { id } => {
                let paste = lease.paste.take().ok_or_else(stale_route)?;
                paste.check(id, lease.route)?;
                if terminal.is_clean_exit() {
                    return Err(stale_route());
                }
                let bytes = paste.finish();
                if let Some(editor) = &mut lease.naming {
                    editor.append(&String::from_utf8_lossy(&bytes));
                } else if !terminal.is_held_exit() && lease.overlay.is_none() && !lease.command_help
                {
                    let non_empty = !bytes.is_empty();
                    if !terminal.session.paste(bytes) {
                        return Err(input_busy());
                    }
                    if non_empty {
                        let id = terminal.id;
                        self.scope
                            .registry
                            .request(move |registry| registry.record_terminal_input(id));
                    }
                }
            }
            Action::Resize {
                connection_generation,
                viewport,
                cell_width_px,
                cell_height_px,
            } => {
                if connection_generation != lease.route.connection_generation {
                    return Err(stale_route());
                }
                if terminal.session.paste_pending() {
                    return Err(input_busy());
                }
                let revision = lease
                    .route
                    .view_revision
                    .checked_add(1)
                    .ok_or_else(overloaded)?;
                let generation = lease
                    .render_generation
                    .checked_add(1)
                    .ok_or_else(overloaded)?;
                let next_viewport = TuiViewport {
                    outer: viewport,
                    cell_width_px,
                    cell_height_px,
                    ..lease.viewport
                };
                terminal
                    .resize_active_with_cell_size(
                        self.scope
                            .content(next_viewport, lease.location, lease.keymap),
                        cell_width_px,
                        cell_height_px,
                    )
                    .map_err(|_| terminal_fault())?;
                lease.viewport = next_viewport;
                if let Some(cache) = &mut lease.composition {
                    cache.visible = None;
                    cache.pending_layout = None;
                }
                lease.leader = None;
                if let Some(paste) = lease.paste.take()
                    && lease
                        .events
                        .try_send(Event::Error {
                            request_id: paste.request_id,
                            fault: stale_route(),
                        })
                        .is_err()
                {
                    self.revoke();
                    return Ok(());
                }
                terminal.dirty = true;
                lease.route.view_revision = revision;
                lease.render_generation = generation;
                lease.previous = None;
                bump_version(&self.screen_version);
                if lease
                    .events
                    .try_send(Event::ViewChanged {
                        route: lease.route,
                        viewport,
                        cell_width_px,
                        cell_height_px,
                    })
                    .is_err()
                {
                    self.revoke();
                }
            }
            Action::FrameApplied {
                generation,
                frame_id,
            } => lease.ack(generation, frame_id)?,
            Action::Redraw { view_revision } => {
                if view_revision != lease.route.view_revision {
                    return Err(stale_route());
                }
                lease.render_generation = lease
                    .render_generation
                    .checked_add(1)
                    .ok_or_else(overloaded)?;
                lease.previous = None;
                lease.in_flight = None;
                terminal.dirty = true;
            }
            Action::Ping => {
                if lease.events.try_send(Event::Pong { request_id }).is_err() {
                    self.revoke();
                }
            }
            Action::Rejected(fault) => return Err(fault),
        }
        Ok(())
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
                || (!lease.frozen
                    && lease
                        .in_flight
                        .as_ref()
                        .is_some_and(|flight| flight.sent.elapsed() >= COMMAND_TIMEOUT))
        }) {
            self.revoke();
        }
    }

    fn revoke(&mut self) {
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

pub(super) struct Running {
    pub(super) id: Uuid,
    registry: WeakRegistry,
    pub(super) session: Backend,
    shell: bool,
    pub(super) dirty: bool,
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
    last_resume_sweep: Instant,
    has_program_resume_records: bool,
    pub(super) exit: Option<ExitStatus>,
    notified_client: Option<Uuid>,
    stopped: bool,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    process: TerminalProcess,
}

#[derive(Default)]
struct AdvanceResult {
    failure: Option<WriteFailure>,
    clipboard: Option<String>,
    notifications: Vec<corvid_protocol::wire::TerminalNotification>,
    dnd_requests: Vec<corvid_protocol::wire::TerminalDndRequest>,
    output: bool,
}

impl Running {
    pub(super) fn is_clean_exit(&self) -> bool {
        self.exit.as_ref().is_some_and(ExitStatus::success)
    }

    pub(super) fn is_held_exit(&self) -> bool {
        self.exit.as_ref().is_some_and(|status| !status.success())
    }

    pub(super) fn is_viewable(&self) -> bool {
        !self.is_clean_exit()
    }

    fn fence_input(&mut self) -> Result<()> {
        self.session.fence()
    }

    pub(super) fn stop_session(&mut self) {
        if !self.stopped && self.exit.is_none() && !self.session.is_retained() {
            let _ = self.session.stop();
        }
        self.stopped = true;
    }

    pub(super) fn sync_kitty_graphics_policy(&mut self, enabled: bool) {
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

    fn spawn(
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
        let (session, shell) = {
            let shell = launch.argv.is_empty();
            (
                Self::start_native(launch, viewport, scope, id, cold_seed)?,
                shell,
            )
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
            #[cfg(any(target_os = "linux", target_os = "macos"))]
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
        let command = launch.into_command()?;
        let session = Backend::start(scope.host.as_ref(), id, command, viewport, cold_seed);
        if let Ok(ref started) = session {
            let location = scope.location;
            let host_version = started.host_version();
            let host_outdated = started.host_outdated();
            scope.registry.defer(move |registry| {
                registry.terminal_started(id, location, host_version, host_outdated);
                if let Some(cwd) = cwd {
                    registry.record_cwd(id, &cwd, CwdSource::LaunchDirectory);
                }
            });
        }
        session
    }

    pub(super) fn resize(&mut self, viewport: Viewport) -> Result<()> {
        self.session.resize(viewport)?;
        self.viewport = Some(viewport);
        Ok(())
    }

    fn resize_with_cell_size(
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

    fn resize_active_with_cell_size(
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

    fn sync_idle_viewport(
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

    fn recover(saved: RetainedTerminal, scope: &LaunchScope) -> Result<Self> {
        let host = scope.host.as_ref();
        let root = &host.ok_or_else(terminal_fault)?.root;
        let session = Backend::recover(host, root, &saved)?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let process = TerminalProcess::started(&session, scope, saved.id);
        let location = scope.location;
        let host_version = session.host_version();
        let host_outdated = session.host_outdated();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let pty_pid = session.pid();
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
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
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            process,
        })
    }

    fn advance(&mut self, clipboard_route: Option<InputRoute>) -> Result<AdvanceResult> {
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
        if self.has_program_resume_records
            && self.last_resume_sweep.elapsed() >= Duration::from_secs(1)
        {
            self.last_resume_sweep = Instant::now();
            obs.sweep_program_resumes = true;
        }
        self.dirty |= tick.output;
        if let Some(status) = tick.exit {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                self.process.clear_probe();
            }
            if !status.success() {
                self.reported_program_status = None;
                obs.exit_status = Some(wire_exit_status(&status));
            }
            self.exit = Some(status);
        } else {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if let Some(cwd) = self.process.sample(tick.output) {
                obs.cwd = Some(cwd);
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

fn wire_exit_status(status: &ExitStatus) -> corvid_protocol::wire::TerminalExitStatus {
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

fn bump_version(screen_version: &watch::Sender<u64>) {
    screen_version.send_modify(|version| {
        *version = version.wrapping_add(1);
    });
}

fn load_cold_seed(scope: &LaunchScope) -> Option<crate::sync::cold_snapshots::ColdSnapshotSeed> {
    scope
        .snapshots
        .as_ref()?
        .load_for_restore(scope.location.pane)
}
