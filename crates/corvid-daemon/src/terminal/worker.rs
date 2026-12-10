use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::screen::ScreenSnapshot;
use crate::executor::{self, Task};
use anyhow::Result;
use corvid_async::{mpsc, oneshot, watch};
use corvid_core::agent::Provider;
use corvid_core::layout::{CwdSource, Layout, Location};
use corvid_core::{InputRoute, KEY_LEADER, Viewport};
use corvid_protocol::{COMMAND_TIMEOUT, ProtocolFault, RENDER_LIMIT};
use portable_pty::{CommandBuilder, ExitStatus};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::metadata::MetadataUpdates;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::process::{Probe, ProbeBudget};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::provider;
use crate::workspaces::WeakRegistry;

use super::backend::Backend;
use super::commands;
use super::composition::{Composition, HeaderMotion};
use super::history_view::{HistoryAction, HistoryView};
use super::host::HostConfig;
use super::keys::{InputMode, KeyCommand, Keymap, TabCommand};
use super::navigation::{self, Mouse, Overlay};
use super::paste::Paste;
use super::status::{self, TuiViewport};
use super::tabs::{PickerAction, TabPicker};
use super::title_motion::TitleMotion;
use corvid_vt::input::{Kind, WriteFailure};

const COMMAND_CAPACITY: usize = 32;
const TICK: Duration = Duration::from_millis(8);
const FRAME_INTERVAL: Duration = Duration::from_millis(34);
const MAX_ANSI: usize = RENDER_LIMIT - 16 * 1024 - 5;
const LEADER_TIMEOUT: Duration = Duration::from_secs(2);

type Reply<T> = Result<T, ProtocolFault>;

#[derive(Debug, Default)]
pub(crate) struct Launch {
    pub(crate) argv: Vec<OsString>,
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) provider: Option<Provider>,
    pub(crate) provider_program: Option<String>,
    pub(crate) provider_label: Option<String>,
    pub(crate) if_empty: bool,
}

pub(crate) struct LaunchScope {
    pub(crate) location: Location,
    pub(crate) metadata: MetadataUpdates,
    pub(crate) registry: WeakRegistry,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) boot_id: Option<Uuid>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) probes: Arc<ProbeBudget>,
    pub(crate) host: Option<HostConfig>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct RetainedTerminal {
    pub(crate) id: Uuid,
    shell: bool,
    #[serde(default)]
    pub(crate) host_id: Option<Uuid>,
}

impl LaunchScope {
    fn content(&self, viewport: TuiViewport, location: Location, keymap: Keymap) -> Viewport {
        if keymap.workspace_ui {
            Composition::new(
                viewport.outer,
                &self.metadata.layout(),
                location,
                None,
                None,
            )
            .active_size(location)
        } else {
            viewport.content()
        }
    }

    fn tab_picker(&self, location: Location) -> Option<TabPicker> {
        let metadata = self.metadata.clone();
        self.registry
            .request(move |registry| {
                let layout = metadata.display().layout;
                let workspace = layout
                    .workspaces
                    .iter()
                    .find(|workspace| workspace.id == location.workspace)?;
                TabPicker::new(workspace, location.tab, |tab| {
                    registry.live_tab(&layout, workspace.id, tab).is_some()
                })
            })
            .flatten()
    }

    fn launchable_providers(&self) -> Vec<crate::provider_registry::LaunchableProvider> {
        self.registry
            .request(|registry| registry.agents.providers().launchable_providers())
            .unwrap_or_else(|| {
                crate::provider_registry::ProviderRegistry::builtin().launchable_providers()
            })
    }
}

pub(crate) struct AttachSpec {
    pub(crate) location: Location,
    pub(crate) client_id: Uuid,
    pub(crate) generation: u64,
    pub(crate) lease_generation: u64,
    pub(crate) revision: u64,
    pub(crate) dormant: bool,
    pub(crate) keymap: Keymap,
    pub(crate) viewport: TuiViewport,
    pub(crate) launch: Option<Launch>,
    pub(crate) terminal_colors: Option<Box<corvid_protocol::wire::TerminalColors>>,
    pub(crate) events: mpsc::Sender<Event>,
}

pub(crate) enum Action {
    Input {
        route: InputRoute,
        sequence: u64,
        bytes: Vec<u8>,
    },
    MouseClick {
        route: InputRoute,
        mouse: Mouse,
    },
    PasteBegin {
        route: InputRoute,
        sequence: u64,
        id: Uuid,
    },
    PasteChunk {
        id: Uuid,
        bytes: Vec<u8>,
    },
    PasteEnd {
        id: Uuid,
    },
    Resize {
        connection_generation: u64,
        viewport: Viewport,
        cell_width_px: u32,
        cell_height_px: u32,
    },
    FrameApplied {
        generation: u64,
        frame_id: u64,
    },
    Redraw {
        view_revision: u64,
    },
    Ping,
    Rejected(ProtocolFault),
}

pub(crate) enum Event {
    RenameTab(InputRoute, String),
    ClipboardWrite {
        route: InputRoute,
        text: String,
        user_initiated: bool,
    },
    TerminalNotification {
        route: InputRoute,
        notification: corvid_protocol::wire::TerminalNotification,
    },
    TerminalDndRequest {
        route: InputRoute,
        request: corvid_protocol::wire::TerminalDndRequest,
    },
    TerminalImage {
        route: InputRoute,
        image: corvid_protocol::wire::TerminalImage,
    },
    Render(Box<Render>),
    ViewChanged {
        route: InputRoute,
        viewport: Viewport,
        cell_width_px: u32,
        cell_height_px: u32,
    },
    Exited {
        terminal_id: Uuid,
        status: ExitStatus,
    },
    Error {
        request_id: Option<String>,
        fault: ProtocolFault,
    },
    Pong {
        request_id: Option<String>,
    },
    Detached,
    Tab(TabCommand),
    Click(Uuid, Mouse),
    Close(corvid_core::layout::CloseTarget),
    Restart(corvid_core::layout::Location),
    PairController,
    DisconnectOthers,
}

pub(crate) struct Render {
    pub(crate) route: InputRoute,
    pub(crate) generation: u64,
    pub(crate) frame_id: u64,
    pub(crate) base_frame_id: Option<u64>,
    pub(crate) meta: corvid_protocol::TerminalFrameMeta,
    pub(crate) ansi: Vec<u8>,
}

enum Command {
    Restore(Launch, oneshot::Sender<Reply<Uuid>>),
    Transfer(
        InputRoute,
        AttachSpec,
        oneshot::Sender<Reply<(InputRoute, mpsc::Sender<Event>)>>,
    ),
    Attach(AttachSpec, oneshot::Sender<Reply<InputRoute>>),
    Action {
        client: Uuid,
        request_id: Option<String>,
        action: Action,
    },
    Fence(InputRoute, oneshot::Sender<Reply<bool>>),
    RetireView(InputRoute, oneshot::Sender<Reply<()>>),
    Freeze(InputRoute, oneshot::Sender<Reply<()>>),
    Thaw(InputRoute, oneshot::Sender<Reply<InputRoute>>),
    Activate(InputRoute, TuiViewport, oneshot::Sender<Reply<()>>),
    Resume(InputRoute),
    Preview(oneshot::Sender<Reply<(Viewport, Vec<u8>)>>),
    PreviewSnapshot(oneshot::Sender<Reply<(Viewport, Arc<ScreenSnapshot>)>>),
    History(
        InputRoute,
        bool,
        oneshot::Sender<Reply<corvid_protocol::wire::TerminalHistory>>,
    ),
    SetColors(
        InputRoute,
        corvid_protocol::wire::TerminalColors,
        oneshot::Sender<Reply<()>>,
    ),
    Retain(bool, oneshot::Sender<Reply<Option<RetainedTerminal>>>),
    Restart(
        Option<std::path::PathBuf>,
        oneshot::Sender<Reply<(Uuid, Option<InputRoute>)>>,
    ),
}

#[derive(Clone)]
pub(crate) struct TerminalHandle {
    commands: mpsc::Sender<Command>,
    live: Arc<AtomicBool>,
    viewing: Arc<AtomicBool>,
    hidden_viewport: watch::Sender<Option<Viewport>>,
    screen_version: watch::Sender<u64>,
}

impl TerminalHandle {
    pub(crate) async fn restore(&self, launch: Launch) -> Reply<Uuid> {
        let (send, receive) = oneshot::channel();
        self.commands
            .try_send(Command::Restore(launch, send))
            .map_err(|_| overloaded())?;
        timeout_reply(receive).await
    }

    pub(crate) fn start(scope: LaunchScope) -> (Self, Task) {
        Self::start_worker(scope, None)
    }

    pub(crate) async fn recover(
        scope: LaunchScope,
        saved: RetainedTerminal,
    ) -> Result<(Self, Task)> {
        let (ready, result) = oneshot::channel();
        let (handle, worker) = Self::start_worker(scope, Some((saved, ready)));
        result.await.map_err(|_| terminal_fault())??;
        Ok((handle, worker))
    }

    fn start_worker(
        scope: LaunchScope,
        recovery: Option<(RetainedTerminal, oneshot::Sender<Result<()>>)>,
    ) -> (Self, Task) {
        let (commands, receiver) = mpsc::channel(COMMAND_CAPACITY);
        let live = Arc::new(AtomicBool::new(false));
        let viewing = Arc::new(AtomicBool::new(false));
        let (hidden_viewport, pending_viewport) = watch::channel(None);
        let (screen_version, _) = watch::channel(0u64);
        let worker_live = Arc::clone(&live);
        let worker_viewing = Arc::clone(&viewing);
        let worker_version = screen_version.clone();
        let worker = executor::spawn_worker(move || {
            // Terminal engines are created, used, and dropped on this worker.
            let mut worker = Worker {
                scope,
                terminal: None,
                lease: None,
                live: worker_live,
                viewing: worker_viewing,
                hidden_viewport: pending_viewport,
                screen_version: worker_version,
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
                    return;
                }
            }
            worker.run(receiver);
        });
        (
            Self {
                commands,
                live,
                viewing,
                hidden_viewport,
                screen_version,
            },
            worker,
        )
    }

    pub(crate) fn has_live_terminal(&self) -> bool {
        self.live.load(Ordering::Acquire)
    }

    pub(crate) fn has_view(&self) -> bool {
        self.viewing.load(Ordering::Acquire)
    }

    pub(crate) fn resize_hidden(&self, viewport: Viewport) {
        self.hidden_viewport.send_replace(Some(viewport));
    }

    pub(crate) async fn attach(&self, spec: AttachSpec) -> Reply<InputRoute> {
        let (send, receive) = oneshot::channel();
        self.commands
            .try_send(Command::Attach(spec, send))
            .map_err(|_| overloaded())?;
        receive.await.map_err(|_| overloaded())?
    }

    pub(crate) async fn transfer(
        &self,
        route: InputRoute,
        spec: AttachSpec,
    ) -> Reply<(InputRoute, mpsc::Sender<Event>)> {
        let (send, receive) = oneshot::channel();
        self.commands
            .try_send(Command::Transfer(route, spec, send))
            .map_err(|_| overloaded())?;
        timeout_reply(receive).await
    }

    pub(crate) fn screen_version(&self) -> watch::Receiver<u64> {
        self.screen_version.subscribe()
    }

    pub(crate) async fn preview(&self) -> Reply<(Viewport, Vec<u8>)> {
        let (send, receive) = oneshot::channel();
        self.commands
            .try_send(Command::Preview(send))
            .map_err(|_| overloaded())?;
        timeout_reply(receive).await
    }

    pub(crate) async fn history(
        &self,
        route: InputRoute,
        shell_only: bool,
    ) -> Reply<corvid_protocol::wire::TerminalHistory> {
        let (send, receive) = oneshot::channel();
        self.commands
            .try_send(Command::History(route, shell_only, send))
            .map_err(|_| overloaded())?;
        timeout_reply(receive).await
    }

    pub(crate) async fn set_colors(
        &self,
        route: InputRoute,
        colors: corvid_protocol::wire::TerminalColors,
    ) -> Reply<()> {
        let (send, receive) = oneshot::channel();
        self.commands
            .try_send(Command::SetColors(route, colors, send))
            .map_err(|_| overloaded())?;
        timeout_reply(receive).await
    }

    pub(crate) async fn retain(&self, retain: bool) -> Reply<Option<RetainedTerminal>> {
        let (send, receive) = oneshot::channel();
        self.commands
            .try_send(Command::Retain(retain, send))
            .map_err(|_| overloaded())?;
        timeout_reply(receive).await
    }

    pub(crate) async fn restart(
        &self,
        cwd: Option<std::path::PathBuf>,
    ) -> Reply<(Uuid, Option<InputRoute>)> {
        let (send, receive) = oneshot::channel();
        self.commands
            .try_send(Command::Restart(cwd, send))
            .map_err(|_| overloaded())?;
        timeout_reply(receive).await
    }

    pub(crate) async fn fence(&self, route: InputRoute) -> Reply<bool> {
        let (send, receive) = oneshot::channel();
        self.commands
            .try_send(Command::Fence(route, send))
            .map_err(|_| overloaded())?;
        timeout_reply(receive).await
    }

    pub(crate) async fn retire_view(&self, route: InputRoute) -> Reply<()> {
        let (send, receive) = oneshot::channel();
        self.commands
            .try_send(Command::RetireView(route, send))
            .map_err(|_| overloaded())?;
        timeout_reply(receive).await
    }

    pub(crate) async fn freeze(&self, route: InputRoute) -> Reply<()> {
        let (send, receive) = oneshot::channel();
        self.commands
            .try_send(Command::Freeze(route, send))
            .map_err(|_| overloaded())?;
        timeout_reply(receive).await
    }

    pub(crate) async fn thaw(&self, route: InputRoute) -> Reply<InputRoute> {
        let (send, receive) = oneshot::channel();
        self.commands
            .try_send(Command::Thaw(route, send))
            .map_err(|_| overloaded())?;
        timeout_reply(receive).await
    }

    pub(crate) async fn activate(&self, route: InputRoute, viewport: TuiViewport) -> Reply<()> {
        let (send, receive) = oneshot::channel();
        self.commands
            .try_send(Command::Activate(route, viewport, send))
            .map_err(|_| overloaded())?;
        timeout_reply(receive).await
    }

    pub(crate) async fn resume(&self, route: InputRoute) -> Reply<()> {
        crate::executor::time::timeout(COMMAND_TIMEOUT, self.commands.send(Command::Resume(route)))
            .await
            .map_err(|_| overloaded())?
            .map_err(|_| terminal_fault())
    }

    pub(crate) async fn action(
        &self,
        client: Uuid,
        request_id: Option<String>,
        action: Action,
    ) -> Reply<()> {
        crate::executor::time::timeout(
            COMMAND_TIMEOUT,
            self.commands.send(Command::Action {
                client,
                request_id,
                action,
            }),
        )
        .await
        .map_err(|_| overloaded())?
        .map_err(|_| overloaded())
    }
}

fn overloaded() -> ProtocolFault {
    ProtocolFault::new("LimitExceeded", "terminal command queue is unavailable")
}

async fn timeout_reply<T>(reply: oneshot::Receiver<Reply<T>>) -> Reply<T> {
    crate::executor::time::timeout(COMMAND_TIMEOUT, reply)
        .await
        .map_err(|_| ProtocolFault::new("Timeout", "terminal transition timed out"))?
        .map_err(|_| terminal_fault())?
}

struct Worker {
    scope: LaunchScope,
    terminal: Option<Running>,
    lease: Option<Lease>,
    live: Arc<AtomicBool>,
    viewing: Arc<AtomicBool>,
    hidden_viewport: watch::Receiver<Option<Viewport>>,
    screen_version: watch::Sender<u64>,
    retaining: bool,
}

impl Worker {
    fn run(&mut self, mut commands: mpsc::Receiver<Command>) {
        loop {
            if self.terminal.is_none() {
                let Some(command) = commands.blocking_recv() else {
                    return;
                };
                self.handle(command);
            }
            for _ in 0..COMMAND_CAPACITY {
                match commands.try_recv() {
                    Ok(command) => self.handle(command),
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Closed) => return,
                }
            }
            let mode = self.input_mode();
            self.advance();
            self.publish_mode_change(mode);
            if self.terminal.is_some() {
                std::thread::sleep(TICK);
            }
        }
    }

    fn handle(&mut self, command: Command) {
        self.revoke_if_disconnected();
        let mode = self.input_mode();
        match command {
            Command::Restore(launch, reply) => {
                if !reply.is_closed() {
                    let result = if self.terminal.is_some() || self.lease.is_some() {
                        Err(ProtocolFault::new(
                            "TerminalExists",
                            "pane already has a terminal",
                        ))
                    } else {
                        Running::spawn(
                            launch,
                            Viewport::new(112, 26).expect("valid restore size"),
                            &self.scope,
                        )
                        .map(|terminal| {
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
                                "could not launch the provider; check its installation on the daemon host"
                                    .to_owned()
                            } else {
                                format!("could not launch the provider: {detail}")
                            };
                            ProtocolFault::new("TerminalStartFailed", &msg)
                        })
                    };
                    let _ = reply.send(result);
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
            Command::Restart(cwd, reply) => {
                if !reply.is_closed() {
                    let _ = reply.send(self.restart(cwd));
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

    fn preview(&mut self) -> Reply<(Viewport, Vec<u8>)> {
        let running = self
            .terminal
            .as_mut()
            .filter(|terminal| terminal.exit.is_none())
            .ok_or_else(terminal_fault)?;
        let (viewport, ansi) = running.session.preview().map_err(|_| terminal_fault())?;
        if ansi.len() > MAX_ANSI {
            return Err(terminal_fault());
        }
        Ok((viewport, ansi))
    }

    fn preview_snapshot(&mut self) -> Reply<(Viewport, Arc<ScreenSnapshot>)> {
        let running = self
            .terminal
            .as_mut()
            .filter(|terminal| terminal.exit.is_none())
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
            .filter(|terminal| terminal.exit.is_none())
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
            .filter(|terminal| terminal.exit.is_none())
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
                .request(move |registry| registry.record_input_mode(route, mode));
        }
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
            lease.picker = None;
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

    fn restart(&mut self, cwd: Option<std::path::PathBuf>) -> Reply<(Uuid, Option<InputRoute>)> {
        if self.retaining
            || self
                .lease
                .as_ref()
                .is_some_and(|lease| lease.frozen || lease.switch_pending)
        {
            return Err(input_busy());
        }
        let viewport = if let Some(lease) = &self.lease {
            self.scope
                .content(lease.viewport, lease.location, lease.keymap)
        } else {
            self.hidden_viewport
                .borrow()
                .unwrap_or_else(|| Viewport::new(80, 24).expect("default viewport"))
        };
        if let Some(mut old) = self.terminal.take() {
            let _ = old.session.stop();
        }
        let launch = Launch {
            cwd,
            ..Default::default()
        };
        let spawned = Running::spawn(launch, viewport, &self.scope).map_err(|error| {
            self.live.store(false, Ordering::Release);
            ProtocolFault::new("TerminalUnavailable", &error.to_string())
        })?;
        let new_id = spawned.id;
        self.terminal = Some(spawned);
        self.live.store(true, Ordering::Release);
        let route = if let Some(lease) = &mut self.lease {
            lease.route.terminal_id = new_id;
            lease.previous = None;
            lease.in_flight = None;
            lease.status = None;
            lease.sent_images.entries.clear();
            lease.pending_image_upload = None;
            lease.paste = None;
            lease.leader = None;
            lease.picker = None;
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
            (Some(terminal), None) if terminal.exit.is_some() => return Err(terminal_fault()),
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
                let provider = launch.provider;
                self.terminal = Some(Running::spawn(launch, content, &self.scope).map_err(
                    |error| {
                        ProtocolFault::new(
                            "TerminalStartFailed",
                            &spawn_error_message(provider, &error),
                        )
                    },
                )?);
                self.live.store(true, Ordering::Release);
                self.bump_screen_version();
            }
            (None, None) => {
                return Err(ProtocolFault::new(
                    "NoTerminal",
                    "use corvid attach --new to start a terminal",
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
            .filter(|terminal| terminal.exit.is_none())
            .ok_or_else(terminal_fault)?;
        if lease.frozen
            || lease.switch_pending
            || lease.paste.is_some()
            || terminal.session.paste_pending()
        {
            return Err(input_busy());
        }
        terminal
            .session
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
            .filter(|terminal| terminal.exit.is_none())
            .ok_or_else(terminal_fault)?;
        if lease.switch_pending || lease.paste.is_some() || terminal.session.paste_pending() {
            return Err(input_busy());
        }
        terminal.fence_input().map_err(|_| input_busy())?;
        lease.frozen = true;
        lease.leader = None;
        lease.picker = None;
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
            .filter(|terminal| terminal.exit.is_none())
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
            .filter(|terminal| terminal.exit.is_none())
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
                )?;
                if passthrough && command.is_none() && lease.input_mode() == InputMode::Passthrough
                {
                    let id = terminal.id;
                    self.scope
                        .registry
                        .request(move |registry| registry.record_terminal_input(id));
                }
                match command {
                    Some(KeyCommand::BeginRename) => {
                        let display = display.unwrap_or_else(|| self.scope.metadata.display());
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
                                    .find(|(_, tab)| tab.id == lease.location.tab)
                                    .map(|(index, tab)| {
                                        (
                                            tab.display_name(index, &display.titles),
                                            tab.manual_name.as_deref(),
                                        )
                                    })
                            })
                            .unwrap_or_else(|| (String::new(), None));
                        lease.naming = Some(super::rename::NameEditor::new(&label, manual));
                    }
                    Some(KeyCommand::RenameTab(name)) => {
                        if lease
                            .events
                            .try_send(Event::RenameTab(lease.route, name))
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
                    Some(KeyCommand::Close(kind)) => {
                        lease.switch_pending = true;
                        let target = kind.target(lease.location);
                        if lease.events.try_send(Event::Close(target)).is_err() {
                            self.revoke();
                        }
                    }
                    Some(KeyCommand::RestartPane) => {
                        if lease.confirm_restart {
                            lease.confirm_restart = false;
                            lease.notice = None;
                            if lease
                                .events
                                .try_send(Event::Restart(lease.location))
                                .is_err()
                            {
                                self.revoke();
                            }
                        } else {
                            lease.confirm_restart = true;
                            lease.set_notice(
                                "Restart this pane with updated terminal host? Running jobs will stop. [y/N]",
                            );
                        }
                    }
                    Some(KeyCommand::Browse(kind)) => {
                        let display = display.expect("workspace navigation has a layout");
                        let providers = if matches!(kind, super::navigation::Kind::Agents) {
                            self.scope.launchable_providers()
                        } else {
                            Vec::new()
                        };
                        lease.overlay = Some(Overlay::open(
                            kind,
                            &display.layout,
                            lease.location,
                            providers,
                        ));
                    }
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
                    Some(KeyCommand::PickTab) => {
                        lease.picker = self.scope.tab_picker(lease.location);
                    }
                    Some(KeyCommand::PairController) => {
                        if lease.events.try_send(Event::PairController).is_err() {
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
                let (bytes, swallow) = encode_mouse_click(mouse, &terminal.session.rendered_meta());
                if !bytes.is_empty() {
                    if !terminal.session.keys(bytes) {
                        return Err(overloaded());
                    }
                    lease.swallow_release = swallow;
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
                    lease.flush_leader(&mut terminal.session)?;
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
                if terminal.exit.is_some() {
                    return Err(stale_route());
                }
                let bytes = paste.finish();
                if let Some(editor) = &mut lease.naming {
                    editor.append(&String::from_utf8_lossy(&bytes));
                } else if lease.picker.is_none() && lease.overlay.is_none() && !lease.command_help {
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
                    .session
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

    fn advance(&mut self) {
        self.revoke_if_disconnected();
        let Some(terminal) = &mut self.terminal else {
            return;
        };
        let viewport = if self.hidden_viewport.has_changed().unwrap_or(false) {
            *self.hidden_viewport.borrow_and_update()
        } else {
            None
        };
        if self.lease.is_none()
            && terminal.exit.is_none()
            && let Some(viewport) = viewport
            && terminal.resize(viewport).is_ok()
        {
            bump_version(&self.screen_version);
        }
        let clipboard_route = self.lease.as_ref().and_then(Lease::clipboard_route);
        let notifications_route = self.lease.as_ref().and_then(Lease::notifications_route);
        let AdvanceResult {
            failure,
            clipboard,
            notifications,
            dnd_requests,
            output,
        } = match terminal.advance(clipboard_route) {
            Ok(result) => result,
            Err(_) => {
                self.fail(terminal_fault(), true);
                return;
            }
        };
        if output {
            bump_version(&self.screen_version);
        }
        if terminal.exit.is_some() {
            self.live.store(false, Ordering::Release);
            if let Some(lease) = &mut self.lease {
                lease.picker = None;
                lease.command_help = false;
                lease.naming = None;
                lease.overlay = None;
                lease.history = None;
                lease.notice = None;
            }
        }
        if terminal.exit.is_some()
            && let Some(failure) = failure
        {
            self.write_failed(failure);
            self.finish_exited();
            return;
        }
        if let Some(lease) = &mut self.lease
            && lease.expire_input(&mut terminal.session).is_err()
        {
            self.fail(overloaded(), false);
            return;
        }
        if let Some(error) = failure {
            self.write_failed(error);
            return;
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
        if !notifications.is_empty() {
            let id = terminal.id;
            let registry_notifications = notifications.clone();
            self.scope.registry.request(move |registry| {
                registry.record_terminal_notifications(id, registry_notifications)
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
        if let Some(lease) = &mut self.lease
            && lease.render(terminal, &self.scope).is_err()
        {
            self.revoke();
        }
        self.finish_exited();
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
        let Some(terminal) = &self.terminal else {
            return;
        };
        let Some(status) = &terminal.exit else { return };
        if let Some(lease) = &self.lease {
            if terminal.dirty || lease.in_flight.is_some() {
                return;
            }
            let _ = lease.events.try_send(Event::Exited {
                terminal_id: terminal.id,
                status: status.clone(),
            });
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

fn local_hostname() -> Option<&'static str> {
    static HOSTNAME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    HOSTNAME
        .get_or_init(|| {
            #[cfg(unix)]
            {
                nix::unistd::gethostname()
                    .ok()
                    .and_then(|name| name.into_string().ok())
                    .filter(|name| !name.is_empty())
            }
            #[cfg(windows)]
            {
                std::env::var("COMPUTERNAME")
                    .ok()
                    .filter(|name| !name.is_empty())
            }
        })
        .as_deref()
}

struct Running {
    id: Uuid,
    registry: WeakRegistry,
    session: Backend,
    shell: bool,
    dirty: bool,
    kitty_graphics_policy: corvid_vt::KittyGraphicsPolicy,
    reported_title: String,
    reported_program_status: Option<corvid_protocol::wire::ProgramStatus>,
    reported_directory: Option<corvid_protocol::wire::ReportedDirectory>,
    reported_execution_context: Option<corvid_protocol::wire::ExecutionContext>,
    reported_user_vars: Vec<corvid_protocol::wire::UserVar>,
    clipboard_route: Option<InputRoute>,
    exit: Option<ExitStatus>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    process: TerminalProcess,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct TerminalProcess {
    probe: Option<Probe>,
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
    fn fence_input(&mut self) -> Result<()> {
        self.session.fence()
    }

    fn sync_kitty_graphics_policy(&mut self, enabled: bool) {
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

    fn spawn(launch: Launch, viewport: Viewport, scope: &LaunchScope) -> Result<Self> {
        let id = Uuid::new_v4();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let (session, process, shell) = {
            let cwd = launch.cwd.clone();
            let (session, process, shell) = TerminalProcess::spawn(launch, viewport, scope, id)?;
            let location = scope.location;
            let host_version = session.host_version();
            let host_outdated = session.host_outdated();
            scope.registry.request(move |registry| {
                registry.terminal_started(id, location, host_version, host_outdated);
                if let Some(cwd) = cwd {
                    registry.record_cwd(id, &cwd, CwdSource::LaunchDirectory);
                }
            });
            (session, process, shell)
        };
        #[cfg(windows)]
        let (session, shell) = {
            let shell = launch.provider.is_none() && launch.argv.is_empty();
            (Self::start_native(launch, viewport, scope, id)?, shell)
        };
        Ok(Self {
            id,
            registry: scope.registry.clone(),
            session,
            shell,
            dirty: true,
            kitty_graphics_policy: corvid_vt::KittyGraphicsPolicy::disabled(),
            reported_title: String::new(),
            reported_program_status: None,
            reported_directory: None,
            reported_execution_context: None,
            reported_user_vars: Vec::new(),
            clipboard_route: None,
            exit: None,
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
    ) -> Result<Backend> {
        let cwd = launch.cwd.clone();
        let command = launch.into_command()?;
        let session = Backend::start(scope.host.as_ref(), id, command, viewport);
        if let Ok(ref started) = session {
            let location = scope.location;
            let host_version = started.host_version();
            let host_outdated = started.host_outdated();
            scope.registry.request(move |registry| {
                registry.terminal_started(id, location, host_version, host_outdated);
                if let Some(cwd) = cwd {
                    registry.record_cwd(id, &cwd, CwdSource::LaunchDirectory);
                }
            });
        }
        session
    }

    fn resize(&mut self, viewport: Viewport) -> Result<()> {
        self.session.resize(viewport)
    }

    fn resize_with_cell_size(
        &mut self,
        viewport: Viewport,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> Result<()> {
        self.session
            .resize_with_cell_size(viewport, cell_width_px, cell_height_px)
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
        scope
            .registry
            .request(move |registry| {
                registry.terminal_started(saved.id, location, host_version, host_outdated);
            })
            .ok_or_else(terminal_fault)?;
        Ok(Self {
            id: saved.id,
            registry: scope.registry.clone(),
            session,
            shell: saved.shell,
            dirty: true,
            kitty_graphics_policy: corvid_vt::KittyGraphicsPolicy::disabled(),
            reported_title: String::new(),
            reported_program_status: None,
            reported_directory: None,
            reported_execution_context: None,
            reported_user_vars: Vec::new(),
            clipboard_route: None,
            exit: None,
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
        if tick.title != self.reported_title {
            self.reported_title = tick.title;
            let id = self.id;
            let title = self.reported_title.clone();
            self.registry
                .request(move |registry| registry.record_title(id, title));
        }
        if !tick.program_status_transitions.is_empty() {
            self.reported_program_status = tick.program_status;
            let id = self.id;
            let transitions = tick.program_status_transitions;
            self.registry.request(move |registry| {
                registry.record_program_status_transitions(id, transitions)
            });
        } else if tick.program_status != self.reported_program_status {
            self.reported_program_status = tick.program_status;
            let id = self.id;
            let status = self.reported_program_status.clone();
            self.registry
                .request(move |registry| registry.record_program_status(id, status));
        }
        if tick.reported_directory != self.reported_directory {
            self.reported_directory = tick.reported_directory;
            let id = self.id;
            let directory = self.reported_directory.clone();
            self.registry
                .request(move |registry| registry.record_reported_directory(id, directory));
        }
        if tick.execution_context != self.reported_execution_context {
            self.reported_execution_context = tick.execution_context;
            let id = self.id;
            let context = self.reported_execution_context.clone();
            self.registry
                .request(move |registry| registry.record_execution_context(id, context));
            if self.kitty_graphics_policy.enabled {
                self.sync_kitty_graphics_policy(true);
            }
        }
        if tick.user_vars != self.reported_user_vars {
            self.reported_user_vars = tick.user_vars;
            let id = self.id;
            let vars = self.reported_user_vars.clone();
            self.registry
                .request(move |registry| registry.record_user_vars(id, vars));
        }
        self.dirty |= tick.output;
        if let Some(status) = tick.exit {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                self.process.probe = None;
            }
            self.exit = Some(status);
        } else {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if let Some(cwd) = self.process.sample(tick.output) {
                let id = self.id;
                self.registry.request(move |registry| {
                    registry.record_cwd(id, &cwd, CwdSource::ProcessDirectory)
                });
            }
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
        if self.exit.is_none() && !self.session.is_retained() {
            let _ = self.session.stop();
        }
        let id = self.id;
        self.registry
            .request(move |registry| registry.terminal_closed(id, None));
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl TerminalProcess {
    fn spawn(
        launch: Launch,
        viewport: Viewport,
        scope: &LaunchScope,
        id: Uuid,
    ) -> Result<(Backend, Self, bool)> {
        let shell = launch.provider.is_none()
            && launch.provider_program.is_none()
            && launch.argv.is_empty();
        let launcher = if let Some(program) = launch.provider_program.as_deref() {
            let label = launch.provider_label.as_deref().unwrap_or(program);
            Some(provider::installed_program_by_name(program).ok_or_else(|| {
                anyhow::anyhow!("{label} ({program}) is not installed or not on the daemon PATH")
            })?)
        } else {
            match launch.provider {
                Some(provider) => Some(provider::installed_program(provider).ok_or_else(|| {
                    anyhow::anyhow!(
                        "{} ({}) is not installed or not on the daemon PATH",
                        provider.label(),
                        provider::program(provider),
                    )
                })?),
                None => None,
            }
        };
        let command = launch.into_command(launcher);
        let session = Backend::start(scope.host.as_ref(), id, command, viewport)?;
        let process = Self::started(&session, scope, id);
        Ok((session, process, shell))
    }

    fn started(session: &Backend, scope: &LaunchScope, terminal: Uuid) -> Self {
        let expected_parent_pid = session.expected_parent_pid();
        let probe = session.pid().zip(scope.boot_id).map(|(pid, boot)| {
            Probe::new(
                Arc::clone(&scope.probes),
                pid,
                expected_parent_pid,
                boot,
                terminal,
            )
        });
        Self { probe }
    }

    fn sample(&mut self, output: bool) -> Option<PathBuf> {
        self.probe.as_mut()?.sample(output)
    }
}

impl Launch {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn into_command(self, program: Option<PathBuf>) -> CommandBuilder {
        let has_provider = self.provider.is_some() || self.provider_program.is_some();
        let mut argv = self.argv.into_iter();
        let program = program
            .map(PathBuf::into_os_string)
            .or_else(|| self.provider_program.map(OsString::from))
            .or_else(|| {
                self.provider
                    .map(|provider| OsString::from(provider::program(provider)))
            })
            .or_else(|| argv.next());
        let mut command = if let Some(program) = program {
            let mut command = CommandBuilder::new(program);
            if has_provider {
                for (key, value) in provider::agent_environment() {
                    command.env(key, value);
                }
                corvid_vt::shell::configure_shell(&mut command);
            }
            command.args(argv);
            command
        } else {
            let mut command = CommandBuilder::new_default_prog();
            corvid_vt::shell::configure_shell(&mut command);
            command
        };
        if let Some(cwd) = self.cwd {
            command.cwd(cwd);
        }
        // Use the standard xterm-256color profile so nested SSH hops and remote
        // hosts without custom terminfo entries handle editing keys reliably.
        command.env("TERM", "xterm-256color");
        command.env("COLORTERM", "truecolor");
        command.env("TERM_PROGRAM", "ghostty");
        command.env("TERM_PROGRAM_VERSION", corvid_vt::GHOSTTY_COMPAT_VERSION);
        command
    }

    #[cfg(windows)]
    fn into_command(self) -> Result<CommandBuilder> {
        let mut argv = self.argv.into_iter();
        let program = match (
            self.provider_program.as_deref(),
            self.provider,
            argv.as_slice().is_empty(),
        ) {
            (Some(name), _, _) => resolve_windows_program(name)?.into_os_string(),
            (None, Some(provider), _) => {
                let name = crate::provider::program(provider);
                resolve_windows_program(name)?.into_os_string()
            }
            (None, None, false) => argv.next().expect("first argument"),
            (None, None, true) => {
                let root = std::env::var_os("SystemRoot")
                    .ok_or_else(|| anyhow::anyhow!("SystemRoot is unavailable"))?;
                PathBuf::from(root)
                    .join("System32/WindowsPowerShell/v1.0/powershell.exe")
                    .into_os_string()
            }
        };
        let is_exe = std::path::Path::new(&program)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
        let mut command = CommandBuilder::new(program);
        if self.provider.is_some() && is_exe {
            // The child handle must identify the native executable. Do not
            // fall back to a shell script through PATHEXT.
            command.env("PATHEXT", ".EXE");
        }
        command.args(argv);
        if let Some(cwd) = self.cwd {
            command.cwd(cwd);
        }
        command.env("TERM", "xterm-256color");
        command.env("COLORTERM", "truecolor");
        command.env("TERM_PROGRAM", "ghostty");
        command.env("TERM_PROGRAM_VERSION", corvid_vt::GHOSTTY_COMPAT_VERSION);
        Ok(command)
    }
}

#[cfg(windows)]
fn resolve_windows_program(name: &str) -> Result<PathBuf> {
    let raw_exts = std::env::var_os("PATHEXT")
        .filter(|val| !val.is_empty())
        .unwrap_or_else(|| OsString::from(".COM;.EXE;.BAT;.CMD"));
    let mut exts: Vec<String> = vec![".exe".to_owned()];
    for ext in raw_exts
        .to_string_lossy()
        .split(';')
        .map(str::trim)
        .filter(|ext| ext.starts_with('.') && ext.len() > 1)
    {
        let lower = ext.to_ascii_lowercase();
        if matches!(lower.as_str(), ".exe" | ".cmd" | ".bat" | ".com") && !exts.contains(&lower) {
            exts.push(lower);
        }
    }
    let has_known_ext = std::path::Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            let dotted = format!(".{}", ext.to_ascii_lowercase());
            exts.contains(&dotted)
        });
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    for directory in std::env::split_paths(&path_var).filter(|dir| dir.is_absolute()) {
        if has_known_ext {
            let candidate = directory.join(name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        } else {
            for ext in &exts {
                let candidate = directory.join(format!("{name}{ext}"));
                if candidate.is_file() {
                    return Ok(candidate);
                }
            }
        }
    }
    anyhow::bail!("{name} is not on the daemon PATH")
}

struct Flight {
    generation: u64,
    frame_id: u64,
    sent: Instant,
}

struct Lease {
    naming: Option<super::rename::NameEditor>,
    route: InputRoute,
    input_sequence: u64,
    events: mpsc::Sender<Event>,
    render_generation: u64,
    previous: Option<LastFrame>,
    frame_id: u64,
    in_flight: Option<Flight>,
    next_frame: Instant,
    paste: Option<Paste>,
    leader: Option<Instant>,
    picker: Option<TabPicker>,
    overlay: Option<Overlay>,
    history: Option<HistoryView>,
    notice: Option<Notice>,
    composition: Option<CompositionCache>,
    navigation_dirty: bool,
    command_help: bool,
    confirm_restart: bool,
    host_outdated: bool,
    armed: bool,
    frozen: bool,
    switch_pending: bool,
    swallow_release: Option<u8>,
    keymap: Keymap,
    viewport: TuiViewport,
    location: Location,
    status: Option<Status>,
    sent_images: SentImageCache,
    pending_image_upload: Option<PendingImageUpload>,
    anim_epoch: Instant,
    next_animation_due: Option<Instant>,
}

const MAX_SENT_IMAGES: usize = 64;

#[derive(Default)]
struct SentImageCache {
    entries: VecDeque<((Uuid, u32), u64)>,
}

impl SentImageCache {
    fn touch(&mut self, terminal_id: Uuid, image_id: u32, generation: u64) -> bool {
        let key = (terminal_id, image_id);
        let Some(index) = self
            .entries
            .iter()
            .rposition(|(existing, img_gen)| *existing == key && *img_gen == generation)
        else {
            return false;
        };
        if index + 1 < self.entries.len()
            && let Some(entry) = self.entries.remove(index)
        {
            self.entries.push_back(entry);
        }
        true
    }

    fn insert(&mut self, terminal_id: Uuid, image_id: u32, generation: u64) {
        let key = (terminal_id, image_id);
        self.entries.retain(|(existing, _)| *existing != key);
        self.entries.push_back((key, generation));
        while self.entries.len() > MAX_SENT_IMAGES {
            self.entries.pop_front();
        }
    }
}

struct PendingImageUpload {
    terminal_id: Uuid,
    pane_id: String,
    image_id: u32,
    generation: u64,
    width: u32,
    height: u32,
    png_bytes: Vec<u8>,
    next_chunk_idx: usize,
}

impl PendingImageUpload {
    fn send_available(&mut self, route: InputRoute, events: &mpsc::Sender<Event>) -> bool {
        let total_bytes = self.png_bytes.len() as u32;
        let chunks = self
            .png_bytes
            .chunks(corvid_protocol::TERMINAL_IMAGE_CHUNK_BYTES);
        for (idx, chunk) in chunks.enumerate().skip(self.next_chunk_idx) {
            if events.capacity().is_some_and(|cap| events.len() + 1 >= cap) {
                return false;
            }
            let offset = (idx * corvid_protocol::TERMINAL_IMAGE_CHUNK_BYTES) as u32;
            let image = corvid_protocol::wire::TerminalImage {
                pane_id: self.pane_id.clone(),
                image_id: self.image_id,
                image_generation: self.generation,
                width: self.width,
                height: self.height,
                total_bytes,
                offset,
                png_chunk: chunk.to_vec(),
            };
            if events
                .try_send(Event::TerminalImage { route, image })
                .is_err()
            {
                return false;
            }
            self.next_chunk_idx = idx + 1;
        }
        true
    }
}

struct Notice {
    text: String,
    expires: Instant,
}

enum LastFrame {
    Naming,
    Terminal(Option<Box<ScreenSnapshot>>),
    Picker,
    Commands(bool),
    History,
    Notice,
    Composition,
}

struct Status {
    layout: Arc<Layout>,
    mode: InputMode,
    cols: u16,
    program: Option<String>,
    ansi: String,
}

impl Lease {
    fn new(
        route: InputRoute,
        events: mpsc::Sender<Event>,
        armed: bool,
        keymap: Keymap,
        viewport: TuiViewport,
        location: Location,
    ) -> Self {
        Self {
            route,
            input_sequence: 0,
            events,
            render_generation: route.view_revision,
            previous: None,
            frame_id: 0,
            in_flight: None,
            next_frame: Instant::now(),
            paste: None,
            leader: None,
            picker: None,
            overlay: None,
            history: None,
            notice: None,
            composition: keymap.workspace_ui.then(CompositionCache::new),
            navigation_dirty: false,
            command_help: false,
            confirm_restart: false,
            host_outdated: false,
            naming: None,
            armed,
            frozen: false,
            switch_pending: false,
            swallow_release: None,
            keymap,
            viewport,
            location,
            status: None,
            sent_images: SentImageCache::default(),
            pending_image_upload: None,
            anim_epoch: Instant::now(),
            next_animation_due: None,
        }
    }

    fn clipboard_route(&self) -> Option<InputRoute> {
        (self.keymap.clipboard_write && self.armed && !self.frozen && !self.switch_pending)
            .then_some(self.route)
    }

    fn notifications_route(&self) -> Option<InputRoute> {
        (self.keymap.terminal_notifications && self.armed && !self.frozen && !self.switch_pending)
            .then_some(self.route)
    }

    fn input_mode(&self) -> InputMode {
        if self.leader.is_some()
            || self.picker.is_some()
            || self.overlay.is_some()
            || self.history.is_some()
            || self.command_help
            || self.naming.is_some()
        {
            InputMode::Command
        } else {
            InputMode::Passthrough
        }
    }

    fn history_rows(&self) -> usize {
        if let Some(view) = self
            .composition
            .as_ref()
            .and_then(|cache| cache.visible.as_ref())
            && let Some((_, rect)) = view
                .panes
                .iter()
                .find(|(pane, _)| *pane == self.location.pane)
        {
            return usize::from(view.body(*rect).height.max(1));
        }
        usize::from(self.viewport.content().rows.get())
    }

    fn set_notice(&mut self, text: impl Into<String>) {
        self.notice = Some(Notice {
            text: text.into(),
            expires: Instant::now() + Duration::from_secs(3),
        });
        self.navigation_dirty = true;
    }

    fn check_input(&self, route: InputRoute, sequence: u64, terminal: &Running) -> Reply<()> {
        if route != self.route || sequence <= self.input_sequence || terminal.exit.is_some() {
            return Err(stale_route());
        }
        if self.paste.is_some() {
            return Err(input_busy());
        }
        Ok(())
    }

    fn keys(
        &mut self,
        sequence: u64,
        mut bytes: Vec<u8>,
        queue: &mut Backend,
        layout: Option<&Layout>,
        scope: &LaunchScope,
    ) -> Reply<Option<KeyCommand>> {
        if self.notice.take().is_some() {
            self.navigation_dirty = true;
        }
        if self.history.is_some() {
            self.input_sequence = sequence;
            let rows = self.history_rows();
            let action = self.history.as_mut().unwrap().key(&bytes, rows);
            match action {
                HistoryAction::Keep => {
                    self.navigation_dirty = true;
                }
                HistoryAction::Close => {
                    self.history = None;
                    self.navigation_dirty = true;
                }
                HistoryAction::Copy { text, truncated } => {
                    let _ = self.events.try_send(Event::ClipboardWrite {
                        route: self.route,
                        text,
                        user_initiated: true,
                    });
                    if let Some(history) = &mut self.history {
                        history.set_notice(if truncated {
                            "Copied output (older rows omitted)"
                        } else {
                            "Copied command output"
                        });
                    }
                    self.navigation_dirty = true;
                }
            }
            return Ok(None);
        }
        if let Some(layout) = layout {
            self.navigation_dirty |=
                self.input_mode() == InputMode::Command || bytes == [KEY_LEADER];
            if let Some(overlay) = self.overlay.take() {
                self.input_sequence = sequence;
                let route = self.route;
                let workspace = self.location.workspace;
                let mut result = Ok(());
                let (next, command) = overlay.key(
                    &bytes,
                    layout,
                    self.location,
                    self.keymap,
                    |tab, placement| {
                        result = scope
                            .registry
                            .request(move |registry| {
                                registry.reorder_tab(route, workspace, tab, placement)
                            })
                            .ok_or_else(terminal_fault)
                            .and_then(|result| result.map(|_| ()));
                        result.as_ref().ok().map(|()| scope.metadata.layout())
                    },
                );
                self.overlay = next;
                return result.map(|()| command);
            }
            if let Some(mouse) = Mouse::parse(&bytes) {
                self.input_sequence = sequence;
                if self
                    .swallow_release
                    .take()
                    .is_some_and(|code| mouse.is_release_of(code))
                {
                    return Ok(None);
                }
                if self.input_mode() == InputMode::Command {
                    return Ok(None);
                }
                // Resolve clicks against the layout the client acknowledged drawing.
                let Some(view) = self
                    .composition
                    .as_ref()
                    .and_then(|cache| cache.visible.as_ref())
                    .filter(|view| !view.tab_mode)
                else {
                    return Ok(None);
                };
                if mouse.y == 0 && view.panes[0].1.y > 0 {
                    let tab = mouse
                        .is_primary()
                        .then(|| {
                            view.tabs
                                .iter()
                                .find(|tab| tab.rect.contains(mouse.x, mouse.y))
                        })
                        .flatten();
                    return Ok(tab.map(|tab| KeyCommand::Tab(TabCommand::Select(tab.id))));
                }
                if let Some((pane, region)) = view
                    .panes
                    .iter()
                    .find(|(_, rect)| rect.contains(mouse.x, mouse.y))
                {
                    let relative = mouse.relative(view.body(*region));
                    if *pane != self.location.pane {
                        return Ok(route_unfocused_pane_mouse(*pane, view.body(*region), mouse));
                    }
                    if let Some(relative) = relative {
                        let bytes = relative.encode(queue.rendered_wheel_encoding(), false);
                        if !bytes.is_empty() && !queue.keys(bytes) {
                            return Err(overloaded());
                        }
                    }
                }
                return Ok(None);
            }
            self.swallow_release = None;
            if self
                .leader
                .is_some_and(|started| started.elapsed() < LEADER_TIMEOUT)
            {
                if bytes == b"?" {
                    self.leader = None;
                    self.input_sequence = sequence;
                    return Ok(Some(KeyCommand::Browse(navigation::Kind::Commands)));
                }
                if let Some(direction) = navigation::direction(&bytes) {
                    self.leader = None;
                    self.input_sequence = sequence;
                    return Ok(navigation::neighbor(
                        layout,
                        self.location,
                        self.location.pane,
                        direction,
                    )
                    .map(|pane| KeyCommand::Tab(TabCommand::Pane(pane))));
                }
            }
        }
        if let Some(editor) = &mut self.naming {
            self.input_sequence = sequence;
            return Ok(match editor.key(&bytes) {
                super::rename::Edit::Keep => None,
                super::rename::Edit::Cancel => {
                    self.naming = None;
                    None
                }
                super::rename::Edit::Save(name) => {
                    self.naming = None;
                    Some(KeyCommand::RenameTab(name))
                }
            });
        }
        if let Some(picker) = &mut self.picker {
            self.input_sequence = sequence;
            return Ok(match picker.key(&bytes) {
                PickerAction::Keep => None,
                PickerAction::Cancel => {
                    self.picker = None;
                    None
                }
                PickerAction::Select(tab) => {
                    self.picker = None;
                    Some(KeyCommand::Tab(TabCommand::Select(tab)))
                }
            });
        }

        if self.confirm_restart {
            self.confirm_restart = false;
            self.notice = None;
            self.input_sequence = sequence;
            if matches!(bytes.as_slice(), b"y" | b"Y") {
                return Ok(Some(KeyCommand::RestartPane));
            }
            return Ok(None);
        }

        if self
            .leader
            .is_some_and(|started| started.elapsed() >= LEADER_TIMEOUT)
        {
            self.flush_leader(queue)?;
        }
        if self.command_help || self.leader.is_some() {
            if matches!(bytes.as_slice(), b"\x1b" | b"\x03") {
                self.leader = None;
                self.command_help = false;
                self.input_sequence = sequence;
                return Ok(None);
            }
            if bytes == b"?" {
                self.leader = None;
                self.command_help = true;
                self.input_sequence = sequence;
                return Ok(None);
            }
        }
        if self.command_help {
            self.input_sequence = sequence;
            if let Some(command) = self.keymap.command(&bytes) {
                if queue.paste_pending() {
                    return Err(input_busy());
                }
                self.command_help = false;
                return Ok(Some(command));
            }
            if bytes == [KEY_LEADER] {
                if !queue.keys(bytes) {
                    return Err(overloaded());
                }
                self.command_help = false;
            }
            return Ok(None);
        }
        if self.leader.take().is_some() {
            if let Some(command) = self.keymap.command(&bytes) {
                if queue.paste_pending() {
                    return Err(input_busy());
                }
                self.input_sequence = sequence;
                return Ok(Some(command));
            }
            if bytes != [KEY_LEADER] {
                bytes.insert(0, KEY_LEADER);
            }
        } else if bytes == [KEY_LEADER] {
            self.leader = Some(Instant::now());
            self.input_sequence = sequence;
            return Ok(None);
        }
        if !queue.keys(bytes) {
            return Err(overloaded());
        }
        self.input_sequence = sequence;
        Ok(None)
    }

    fn flush_leader(&mut self, queue: &mut Backend) -> Reply<()> {
        if self.leader.is_some() {
            self.navigation_dirty = true;
            if !queue.keys(vec![KEY_LEADER]) {
                return Err(overloaded());
            }
            self.leader = None;
        }
        Ok(())
    }

    fn expire_input(&mut self, queue: &mut Backend) -> Reply<()> {
        if self
            .notice
            .as_ref()
            .is_some_and(|notice| Instant::now() >= notice.expires)
        {
            self.notice = None;
            self.navigation_dirty = true;
        }
        if self
            .leader
            .is_some_and(|started| started.elapsed() >= LEADER_TIMEOUT)
        {
            self.flush_leader(queue)?;
        }
        if self.paste.as_ref().is_some_and(Paste::expired)
            && let Some(paste) = self.paste.take()
        {
            self.events
                .try_send(Event::Error {
                    request_id: paste.request_id,
                    fault: ProtocolFault::new("Timeout", "paste expired before completion"),
                })
                .map_err(|_| overloaded())?;
        }
        Ok(())
    }

    fn ack(&mut self, generation: u64, frame_id: u64) -> Reply<()> {
        if self
            .in_flight
            .as_ref()
            .is_some_and(|flight| flight.generation == generation && flight.frame_id == frame_id)
        {
            self.in_flight = None;
            if let Some(cache) = &mut self.composition
                && let Some(layout) = cache.pending_layout.take()
            {
                cache.visible = Some(layout);
            }
            Ok(())
        } else if generation < self.render_generation {
            Ok(())
        } else {
            Err(ProtocolFault::new(
                "InvalidMessage",
                "unexpected render acknowledgement",
            ))
        }
    }

    fn refresh_status(&mut self, metadata: &MetadataUpdates) -> bool {
        if self.viewport.status_row().is_none() {
            return self.status.take().is_some();
        }
        let display = metadata.display();
        let layout = Arc::clone(&display.layout);
        let program = super::composition::pane_status(&display, self.location.pane);
        let cols = self.viewport.outer.cols.get();
        let mode = self.input_mode();
        if self.status.as_ref().is_some_and(|previous| {
            Arc::ptr_eq(&previous.layout, &layout)
                && previous.mode == mode
                && previous.cols == cols
                && previous.program == program
        }) {
            return false;
        }
        let split = layout
            .workspaces
            .iter()
            .flat_map(|workspace| &workspace.tabs)
            .any(|tab| {
                tab.id == self.location.tab
                    && matches!(tab.root, corvid_core::layout::Node::Split { .. })
            });
        let pane = program.clone().or_else(|| {
            split
                .then(|| layout.pane_title(self.location, &display.titles))
                .flatten()
        });
        let ansi = status::line(
            &layout,
            self.location,
            cols,
            mode,
            pane.as_deref(),
            self.host_outdated,
        );
        let changed = self
            .status
            .as_ref()
            .is_none_or(|previous| previous.ansi != ansi);
        self.status = Some(Status {
            layout,
            mode,
            cols,
            program,
            ansi,
        });
        changed
    }

    fn render(&mut self, terminal: &mut Running, scope: &LaunchScope) -> Result<()> {
        let now = Instant::now();
        if !self.armed || self.frozen || self.in_flight.is_some() || now < self.next_frame {
            return Ok(());
        }
        terminal.sync_kitty_graphics_policy(self.keymap.kitty_graphics);
        if self.keymap.kitty_graphics && self.next_animation_due.is_some_and(|due| now >= due) {
            let now_ms = now.saturating_duration_since(self.anim_epoch).as_millis() as u64;
            if terminal
                .session
                .tick_kitty_animations(now_ms)
                .ok()
                .flatten()
                .is_some()
            {
                terminal.dirty = true;
            }
        }
        let Some((ansi, painted)) = self.paint(terminal, scope, now)? else {
            return Ok(());
        };

        let mut meta = if matches!(painted, LastFrame::Terminal(_) | LastFrame::Composition) {
            terminal.session.rendered_meta()
        } else {
            corvid_protocol::TerminalFrameMeta {
                mouse_tracking: Some(corvid_protocol::wire::MouseTrackingMode::None),
                ..Default::default()
            }
        };

        let mut pending_images = false;
        if self.keymap.kitty_graphics
            && matches!(painted, LastFrame::Terminal(_) | LastFrame::Composition)
        {
            if matches!(painted, LastFrame::Composition) {
                if self.overlay.is_some()
                    || self.naming.is_some()
                    || self.leader.is_some()
                    || self.notice.is_some()
                    || self.history.is_some()
                {
                    meta.image_placements.clear();
                } else if let Some(body) = self.composition.as_ref().and_then(|c| c.active_body) {
                    translate_and_clip_placements(
                        &mut meta.image_placements,
                        body,
                        self.viewport.cell_width_px,
                        self.viewport.cell_height_px,
                    );
                } else {
                    meta.image_placements.clear();
                }
            }
            let now_ms = now.saturating_duration_since(self.anim_epoch).as_millis() as u64;
            self.next_animation_due = terminal
                .session
                .tick_kitty_animations(now_ms)
                .ok()
                .flatten()
                .map(|delay_ms| now + Duration::from_millis(delay_ms.max(33)));
            let pane_id = self.location.pane.to_string();
            if let Some(mut upload) = self.pending_image_upload.take() {
                let still_needed = upload.terminal_id == terminal.id
                    && upload.pane_id == pane_id
                    && meta.image_placements.iter().any(|placement| {
                        placement.image_id == upload.image_id
                            && placement.image_generation == upload.generation
                    });
                if still_needed {
                    if upload.send_available(self.route, &self.events) {
                        self.sent_images.insert(
                            upload.terminal_id,
                            upload.image_id,
                            upload.generation,
                        );
                    } else {
                        self.pending_image_upload = Some(upload);
                        pending_images = true;
                    }
                }
            }
            for placement in &meta.image_placements {
                if pending_images {
                    break;
                }
                if self.sent_images.touch(
                    terminal.id,
                    placement.image_id,
                    placement.image_generation,
                ) {
                    continue;
                }
                if let Ok(Some(encoded)) = terminal.session.encode_image_png(placement.image_id) {
                    let mut upload = PendingImageUpload {
                        terminal_id: terminal.id,
                        pane_id: pane_id.clone(),
                        image_id: placement.image_id,
                        generation: encoded.generation,
                        width: encoded.width,
                        height: encoded.height,
                        png_bytes: encoded.png_bytes,
                        next_chunk_idx: 0,
                    };
                    if upload.send_available(self.route, &self.events) {
                        self.sent_images.insert(
                            upload.terminal_id,
                            upload.image_id,
                            upload.generation,
                        );
                    } else {
                        self.pending_image_upload = Some(upload);
                        pending_images = true;
                    }
                }
            }
        } else {
            meta.image_placements.clear();
        }
        if !self.keymap.kitty_dnd {
            meta.dnd_accept_mimes.clear();
        }

        anyhow::ensure!(ansi.len() <= MAX_ANSI, "render payload exceeds frame limit");
        let frame_id = self.frame_id.checked_add(1).ok_or_else(overloaded)?;
        let render = Render {
            route: self.route,
            generation: self.render_generation,
            frame_id,
            base_frame_id: self.previous.as_ref().map(|_| self.frame_id),
            meta,
            ansi: ansi.into_bytes(),
        };
        self.events
            .try_send(Event::Render(Box::new(render)))
            .map_err(|_| overloaded())?;
        if !pending_images
            && matches!(
                painted,
                LastFrame::Terminal(_) | LastFrame::Commands(_) | LastFrame::Composition
            )
        {
            terminal.dirty = false;
        }
        self.previous = Some(painted);
        self.frame_id = frame_id;
        self.in_flight = Some(Flight {
            generation: self.render_generation,
            frame_id,
            sent: now,
        });
        self.next_frame = now + FRAME_INTERVAL;
        Ok(())
    }

    fn paint_composition(
        &mut self,
        terminal: &mut Running,
        scope: &LaunchScope,
        now: Instant,
    ) -> Result<Option<(String, LastFrame)>> {
        let cache = self.composition.as_mut().expect("composition enabled");
        let display = scope.metadata.display();
        let selected_tab = match self.overlay {
            Some(Overlay::Tabs(id)) => Some(id),
            _ => None,
        };
        let mut view = Composition::new(
            self.viewport.outer,
            &display.layout,
            self.location,
            selected_tab,
            Some(&display),
        );
        let size = view.active_size(self.location);
        let preview = selected_tab
            .filter(|tab| *tab != self.location.tab)
            .and_then(|tab| {
                display
                    .layout
                    .locate(Some(self.location.workspace), Some(tab))
            });
        if let Some(location) = preview {
            view.show_tab(&display.layout, location);
        }
        let layout_changed = cache.layout.as_ref().is_none_or(|old| {
            !Arc::ptr_eq(&old.layout, &display.layout)
                || !Arc::ptr_eq(&old.program_statuses, &display.program_statuses)
                || !Arc::ptr_eq(&old.reported_directories, &display.reported_directories)
                || !Arc::ptr_eq(&old.execution_contexts, &display.execution_contexts)
                || !Arc::ptr_eq(&old.user_vars, &display.user_vars)
                || !Arc::ptr_eq(&old.pending_input_panes, &display.pending_input_panes)
        });
        if cache.size != Some(size) && !terminal.session.paste_pending() && self.paste.is_none() {
            terminal.resize(size)?;
            cache.size = Some(size);
            terminal.dirty = true;
        }
        let shown_tab = preview.map_or(self.location.tab, |location| location.tab);
        let preview_changed = cache.previews(&view, scope, self.location, shown_tab);
        if let Some(editor) = &self.naming {
            self.navigation_dirty |= editor.dirty;
        }
        let header_changed = view.update_header(&mut cache.header_motion, now);
        let picker = self.overlay.as_ref();
        let picker_target =
            picker.and_then(|overlay| overlay.title_target(&display.layout, self.viewport.outer));
        let picker_changed = cache.picker_motion.update(picker_target, now);
        if let Some(history) = &self.history {
            if !self.navigation_dirty
                && !layout_changed
                && matches!(self.previous, Some(LastFrame::History))
            {
                return Ok(None);
            }
            let rect = view
                .panes
                .iter()
                .find(|(pane, _)| *pane == self.location.pane)
                .map(|(_, rect)| view.body(*rect))
                .unwrap_or_else(|| corvid_core::navigation::Rect {
                    x: 0,
                    y: 0,
                    width: self.viewport.outer.cols.get(),
                    height: self.viewport.outer.rows.get(),
                });
            let mut ansi = view.paint(
                self.location,
                None,
                &display,
                &cache.header_motion,
                |pane| {
                    if pane == self.location.pane {
                        cache.active.clone()
                    } else {
                        cache.screens.get(&pane).cloned()
                    }
                },
            );
            ansi.push_str(&history.paint(rect));
            cache.layout = Some(display);
            cache.pending_layout = Some(view);
            self.navigation_dirty = false;
            return Ok(Some((ansi, LastFrame::History)));
        }
        if !terminal.dirty
            && !layout_changed
            && !preview_changed
            && !self.navigation_dirty
            && self.previous.is_some()
        {
            let mut ansi = if header_changed {
                view.repaint_header(&cache.header_motion)
            } else {
                String::new()
            };
            if picker_changed && let Some(overlay) = picker {
                ansi.push_str(&overlay.paint(
                    &display.layout,
                    self.location,
                    self.keymap,
                    self.viewport.outer,
                    &cache.picker_motion,
                ));
            }
            return Ok((!ansi.is_empty()).then_some((ansi, LastFrame::Composition)));
        }
        if terminal.dirty || cache.active.is_none() {
            let (ansi, snapshot) = terminal.session.render(None, size, None)?;
            cache.active = Some(Arc::from(snapshot.unwrap_or_else(|| {
                Box::new(ScreenSnapshot::from_ansi(size, ansi.as_bytes(), None))
            })));
        }
        let selected = match &self.overlay {
            Some(Overlay::Panes(id)) => Some(*id),
            _ => None,
        };
        let mut ansi = view.paint(
            self.location,
            selected,
            &display,
            &cache.header_motion,
            |pane| {
                if pane == self.location.pane {
                    cache.active.clone()
                } else {
                    cache.screens.get(&pane).cloned()
                }
            },
        );
        if let Some(editor) = &mut self.naming {
            ansi.push_str(&editor.paint(self.viewport.outer));
            editor.dirty = false;
        } else if let Some(overlay) = &self.overlay {
            ansi.push_str(&overlay.paint(
                &display.layout,
                self.location,
                self.keymap,
                self.viewport.outer,
                &cache.picker_motion,
            ));
        } else if self.leader.is_some() {
            ansi.push_str(&navigation::paint_lines(
                self.viewport.outer,
                &[corvid_core::navigation::format_hints(
                    corvid_core::navigation::leader_summary_hints(self.keymap.tabs),
                )],
            ));
        } else if let Some(notice) = &self.notice {
            ansi.push_str(&navigation::paint_lines(
                self.viewport.outer,
                std::slice::from_ref(&notice.text),
            ));
        }
        cache.layout = Some(display);
        cache.pending_layout = Some(view);
        cache.active_body = if preview.is_some() {
            None
        } else {
            cache.pending_layout.as_ref().and_then(|layout| {
                layout
                    .panes
                    .iter()
                    .find(|(pane, _)| *pane == self.location.pane)
                    .map(|(_, rect)| layout.body(*rect))
            })
        };
        self.navigation_dirty = false;
        Ok(Some((ansi, LastFrame::Composition)))
    }

    fn paint(
        &mut self,
        terminal: &mut Running,
        scope: &LaunchScope,
        now: Instant,
    ) -> Result<Option<(String, LastFrame)>> {
        if self.composition.is_some() {
            return self.paint_composition(terminal, scope, now);
        }
        let metadata = &scope.metadata;
        if let Some(editor) = &mut self.naming {
            if !editor.dirty && matches!(self.previous, Some(LastFrame::Naming)) {
                return Ok(None);
            }
            let (mut ansi, _) = terminal.session.render(None, self.viewport.outer, None)?;
            ansi.push_str(&editor.paint(self.viewport.outer));
            return Ok(Some((ansi, LastFrame::Naming)));
        }
        if let Some(picker) = &mut self.picker {
            let layout = metadata.display().layout;
            if let Some(workspace) = layout
                .workspaces
                .iter()
                .find(|workspace| workspace.id == self.location.workspace)
            {
                picker.refresh(workspace);
            }
            if !picker.dirty && matches!(self.previous, Some(LastFrame::Picker)) {
                return Ok(None);
            }
            let ansi = picker.paint(self.viewport.outer)?;
            return Ok(Some((ansi, LastFrame::Picker)));
        }

        if let Some(history) = &self.history {
            if !self.navigation_dirty && matches!(self.previous, Some(LastFrame::History)) {
                return Ok(None);
            }
            let content = self.viewport.content();
            let rect = corvid_core::navigation::Rect {
                x: 0,
                y: 0,
                width: content.cols.get(),
                height: content.rows.get(),
            };
            self.navigation_dirty = false;
            return Ok(Some((history.paint(rect), LastFrame::History)));
        }
        self.host_outdated = terminal.session.host_outdated();
        let status_changed = self.refresh_status(metadata);
        if self.leader.is_some() || self.command_help {
            if matches!(self.previous, Some(LastFrame::Commands(expanded)) if expanded == self.command_help)
                && !terminal.dirty
                && !status_changed
            {
                return Ok(None);
            }
            let footer = self
                .viewport
                .status_row()
                .zip(self.status.as_ref())
                .map(|(row, status)| (row, status.ansi.as_str()));
            let (mut ansi, _) = terminal.session.render(None, self.viewport.outer, footer)?;
            ansi.push_str(&commands::paint(
                self.viewport.outer,
                self.keymap,
                self.command_help,
            )?);
            return Ok(Some((ansi, LastFrame::Commands(self.command_help))));
        }
        if let Some(notice) = &self.notice {
            if !terminal.dirty
                && !status_changed
                && !self.navigation_dirty
                && matches!(self.previous, Some(LastFrame::Notice))
            {
                return Ok(None);
            }
            let footer = self
                .viewport
                .status_row()
                .zip(self.status.as_ref())
                .map(|(row, status)| (row, status.ansi.as_str()));
            let (mut ansi, _) = terminal.session.render(None, self.viewport.outer, footer)?;
            ansi.push_str(&navigation::paint_lines(
                self.viewport.content(),
                std::slice::from_ref(&notice.text),
            ));
            self.navigation_dirty = false;
            return Ok(Some((ansi, LastFrame::Notice)));
        }
        let previous = match &self.previous {
            Some(LastFrame::Terminal(screen)) => Some(screen),
            _ => None,
        };
        if !terminal.dirty && !status_changed && previous.is_some() {
            return Ok(None);
        }

        let footer = self
            .viewport
            .status_row()
            .zip(self.status.as_ref())
            .filter(|_| status_changed || previous.is_none())
            .map(|(row, status)| (row, status.ansi.as_str()));
        let (ansi, screen) = terminal
            .session
            .render(previous, self.viewport.outer, footer)?;
        Ok(Some((ansi, LastFrame::Terminal(screen))))
    }
}

type PreviewSnapshotReply = oneshot::Receiver<Reply<(Viewport, Arc<ScreenSnapshot>)>>;

struct WatchedPreview {
    rx: watch::Receiver<u64>,
    seen: Option<u64>,
    last_fetch: Option<Instant>,
}

struct CompositionCache {
    header_motion: HeaderMotion,
    picker_motion: TitleMotion,
    layout: Option<crate::metadata::DisplayLayout>,
    visible: Option<Composition>,
    pending_layout: Option<Composition>,
    active_body: Option<corvid_core::navigation::Rect>,
    size: Option<Viewport>,
    active: Option<Arc<ScreenSnapshot>>,
    screens: HashMap<Uuid, Arc<ScreenSnapshot>>,
    watched: HashMap<Uuid, WatchedPreview>,
    pending: Option<(Uuid, Instant, PreviewSnapshotReply)>,
}

impl CompositionCache {
    fn new() -> Self {
        Self {
            header_motion: HeaderMotion::default(),
            picker_motion: TitleMotion::default(),
            layout: None,
            visible: None,
            pending_layout: None,
            active_body: None,
            size: None,
            active: None,
            screens: HashMap::new(),
            watched: HashMap::new(),
            pending: None,
        }
    }

    fn previews(
        &mut self,
        view: &Composition,
        scope: &LaunchScope,
        location: Location,
        shown_tab: Uuid,
    ) -> bool {
        const PREVIEW_COALESCE: Duration = Duration::from_millis(33);

        let pane_body = |pane| {
            view.panes
                .iter()
                .find(|(id, _)| *id == pane)
                .map(|(_, rect)| view.body(*rect))
        };
        let before = self.screens.len();
        self.screens.retain(|pane, screen| {
            pane_body(*pane).is_some_and(|body| {
                let (rows, cols) = screen.size();
                cols.get() <= body.width && rows.get() <= body.height
            })
        });
        let mut changed = before != self.screens.len();
        if !view.split && shown_tab == location.tab {
            self.pending = None;
            self.watched.clear();
            return changed;
        }
        if let Some((pane, until, mut pending)) = self.pending.take()
            && let Some(body) = pane_body(pane)
        {
            match pending.try_recv() {
                Ok(Ok((viewport, screen))) => {
                    // Each cached preview occupies at most its rendered area.
                    // Reading a wider preview neither resizes nor retains a full copy of that PTY.
                    let cols = viewport.cols.get().min(body.width);
                    let rows = viewport.rows.get().min(body.height);
                    let clip = Viewport::new(cols, rows).expect("composition has a usable body");
                    let screen = if clip != viewport {
                        Arc::new(screen.clipped(clip))
                    } else {
                        screen
                    };
                    if self
                        .screens
                        .get(&pane)
                        .is_none_or(|previous| !screen.matches(previous))
                    {
                        self.screens.insert(pane, screen);
                        changed = true;
                    }
                }
                Err(oneshot::error::TryRecvError::Empty) if Instant::now() < until => {
                    self.pending = Some((pane, until, pending))
                }
                _ => {
                    changed |= self.screens.remove(&pane).is_some();
                }
            }
        }
        if let Some(mut handles) = scope
            .registry
            .request(move |registry| registry.preview_handles(location, shown_tab))
        {
            handles.retain(|(pane, _)| pane_body(*pane).is_some());
            let before = self.screens.len();
            self.screens
                .retain(|pane, _| handles.iter().any(|(id, _)| id == pane));
            changed |= before != self.screens.len();
            self.watched
                .retain(|pane, _| handles.iter().any(|(id, _)| id == pane));
            for (pane, handle) in &handles {
                self.watched.entry(*pane).or_insert_with(|| WatchedPreview {
                    rx: handle.screen_version(),
                    seen: None,
                    last_fetch: None,
                });
            }
            if self.pending.is_none() {
                let now = Instant::now();
                let next = handles.into_iter().find(|(pane, _)| {
                    self.watched.get(pane).is_some_and(|entry| {
                        let current = *entry.rx.borrow();
                        entry.seen != Some(current)
                            && entry
                                .last_fetch
                                .is_none_or(|last| now.duration_since(last) >= PREVIEW_COALESCE)
                    })
                });
                if let Some((pane, handle)) = next {
                    let (send, reply) = oneshot::channel();
                    if handle
                        .commands
                        .try_send(Command::PreviewSnapshot(send))
                        .is_ok()
                    {
                        if let Some(entry) = self.watched.get_mut(&pane) {
                            entry.seen = Some(*entry.rx.borrow());
                            entry.last_fetch = Some(now);
                        }
                        self.pending = Some((pane, now + COMMAND_TIMEOUT, reply));
                    }
                }
            }
        }
        changed
    }
}

fn scale_round(value: u32, numer: u32, denom: u32) -> u32 {
    if denom == 0 {
        return 0;
    }
    ((u64::from(value) * u64::from(numer) + u64::from(denom) / 2) / u64::from(denom)) as u32
}

fn translate_and_clip_placements(
    placements: &mut Vec<corvid_protocol::wire::TerminalImagePlacement>,
    body: corvid_core::navigation::Rect,
    cell_width_px: u32,
    cell_height_px: u32,
) {
    let body_x = i32::from(body.x);
    let body_y = i32::from(body.y);
    let body_right = body_x + i32::from(body.width);
    let body_bottom = body_y + i32::from(body.height);
    placements.retain_mut(|placement| {
        let mut col = placement.viewport_col.saturating_add(body_x);
        let mut row = placement.viewport_row.saturating_add(body_y);

        // Clip left edge.
        if col < body_x {
            let trim_cols = (body_x - col) as u32;
            if trim_cols >= placement.grid_cols {
                return false;
            }
            if placement.pixel_width > 0 && cell_width_px > 0 {
                let trim_px = trim_cols
                    .saturating_mul(cell_width_px)
                    .saturating_sub(placement.cell_offset_x);
                if trim_px >= placement.pixel_width {
                    return false;
                }
                let old_px = placement.pixel_width;
                placement.pixel_width = old_px - trim_px;
                if placement.source_width > 0 {
                    let src_trim = scale_round(placement.source_width, trim_px, old_px)
                        .min(placement.source_width);
                    placement.source_x = placement.source_x.saturating_add(src_trim);
                    placement.source_width -= src_trim;
                    if placement.source_width == 0 {
                        return false;
                    }
                }
                placement.cell_offset_x = 0;
            } else if placement.source_width > 0 {
                let src_trim = scale_round(placement.source_width, trim_cols, placement.grid_cols)
                    .min(placement.source_width);
                placement.source_x = placement.source_x.saturating_add(src_trim);
                placement.source_width -= src_trim;
                if placement.source_width == 0 {
                    return false;
                }
                placement.cell_offset_x = 0;
            }
            placement.grid_cols -= trim_cols;
            col = body_x;
        }

        // Clip top edge.
        if row < body_y {
            let trim_rows = (body_y - row) as u32;
            if trim_rows >= placement.grid_rows {
                return false;
            }
            if placement.pixel_height > 0 && cell_height_px > 0 {
                let trim_px = trim_rows
                    .saturating_mul(cell_height_px)
                    .saturating_sub(placement.cell_offset_y);
                if trim_px >= placement.pixel_height {
                    return false;
                }
                let old_px = placement.pixel_height;
                placement.pixel_height = old_px - trim_px;
                if placement.source_height > 0 {
                    let src_trim = scale_round(placement.source_height, trim_px, old_px)
                        .min(placement.source_height);
                    placement.source_y = placement.source_y.saturating_add(src_trim);
                    placement.source_height -= src_trim;
                    if placement.source_height == 0 {
                        return false;
                    }
                }
                placement.cell_offset_y = 0;
            } else if placement.source_height > 0 {
                let src_trim = scale_round(placement.source_height, trim_rows, placement.grid_rows)
                    .min(placement.source_height);
                placement.source_y = placement.source_y.saturating_add(src_trim);
                placement.source_height -= src_trim;
                if placement.source_height == 0 {
                    return false;
                }
                placement.cell_offset_y = 0;
            }
            placement.grid_rows -= trim_rows;
            row = body_y;
        }

        if col >= body_right || row >= body_bottom {
            return false;
        }
        placement.viewport_col = col;
        placement.viewport_row = row;

        let max_cols = u32::try_from(body_right - col).unwrap_or(0);
        let max_rows = u32::try_from(body_bottom - row).unwrap_or(0);
        if max_cols == 0 || max_rows == 0 {
            return false;
        }

        // Clip right edge.
        if placement.grid_cols > max_cols {
            if placement.pixel_width > 0 && cell_width_px > 0 {
                let max_px = max_cols
                    .saturating_mul(cell_width_px)
                    .saturating_sub(placement.cell_offset_x);
                if max_px == 0 {
                    return false;
                }
                if placement.pixel_width > max_px {
                    let old_px = placement.pixel_width;
                    placement.pixel_width = max_px;
                    if placement.source_width > 0 {
                        placement.source_width =
                            scale_round(placement.source_width, max_px, old_px).max(1);
                    }
                }
            } else if placement.source_width > 0 {
                placement.source_width =
                    scale_round(placement.source_width, max_cols, placement.grid_cols).max(1);
            }
            placement.grid_cols = max_cols;
        }

        // Clip bottom edge.
        if placement.grid_rows > max_rows {
            if placement.pixel_height > 0 && cell_height_px > 0 {
                let max_px = max_rows
                    .saturating_mul(cell_height_px)
                    .saturating_sub(placement.cell_offset_y);
                if max_px == 0 {
                    return false;
                }
                if placement.pixel_height > max_px {
                    let old_px = placement.pixel_height;
                    placement.pixel_height = max_px;
                    if placement.source_height > 0 {
                        placement.source_height =
                            scale_round(placement.source_height, max_px, old_px).max(1);
                    }
                }
            } else if placement.source_height > 0 {
                placement.source_height =
                    scale_round(placement.source_height, max_rows, placement.grid_rows).max(1);
            }
            placement.grid_rows = max_rows;
        }

        true
    });
}

fn bump_version(screen_version: &watch::Sender<u64>) {
    screen_version.send_modify(|version| {
        *version = version.wrapping_add(1);
    });
}

fn encode_mouse_click(
    mouse: Mouse,
    meta: &corvid_protocol::TerminalFrameMeta,
) -> (Vec<u8>, Option<u8>) {
    let x10 = matches!(
        meta.mouse_tracking,
        Some(corvid_protocol::wire::MouseTrackingMode::X10)
    );
    let complete_click = !x10;
    let bytes = mouse.encode(meta.wheel_encoding, complete_click);
    let swallow = (!bytes.is_empty() && complete_click).then_some(mouse.button_code());
    (bytes, swallow)
}

fn route_unfocused_pane_mouse(
    pane: Uuid,
    body: corvid_core::navigation::Rect,
    mouse: Mouse,
) -> Option<KeyCommand> {
    let relative = mouse.relative(body);
    if let Some(relative) = relative
        && mouse.is_button_press()
    {
        return Some(KeyCommand::Click(pane, relative));
    }
    if relative.is_none() && mouse.is_primary() {
        return Some(KeyCommand::Tab(TabCommand::Pane(pane)));
    }
    None
}

fn stale_route() -> ProtocolFault {
    ProtocolFault::new("StaleRoute", "input belongs to a retired terminal route")
}

fn terminal_fault() -> ProtocolFault {
    ProtocolFault::new(
        "TerminalUnavailable",
        "terminal I/O failed or the terminal is no longer live",
    )
}

fn input_busy() -> ProtocolFault {
    let mut fault = ProtocolFault::new("InputBusy", "a paste transaction is in progress");
    fault.retryable = true;
    fault
}

fn spawn_error_message(provider: Option<Provider>, error: &anyhow::Error) -> String {
    let raw = error.to_string();
    let detail: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(160)
        .collect();
    let detail = detail.trim();
    match (provider, detail.is_empty()) {
        (Some(provider), false) => format!("could not start {}: {detail}", provider.label()),
        (Some(provider), true) => format!("could not start {}", provider.label()),
        (None, false) => format!("unable to start the requested terminal: {detail}"),
        (None, true) => "unable to start the requested terminal".into(),
    }
}

#[cfg(test)]
mod kitty_placement_tests {
    use super::*;
    use corvid_core::navigation::Rect;
    use corvid_protocol::wire::TerminalImagePlacement;

    #[test]
    fn composition_translation_offsets_and_clips_placements() {
        let mut placements = vec![
            TerminalImagePlacement {
                image_id: 1,
                viewport_col: 2,
                viewport_row: 3,
                grid_cols: 10,
                grid_rows: 8,
                ..Default::default()
            },
            TerminalImagePlacement {
                image_id: 2,
                viewport_col: 20,
                viewport_row: 1,
                grid_cols: 4,
                grid_rows: 4,
                ..Default::default()
            },
            TerminalImagePlacement {
                image_id: 3,
                viewport_col: -1,
                viewport_row: 1,
                grid_cols: 4,
                grid_rows: 4,
                ..Default::default()
            },
        ];
        let body = Rect {
            x: 10,
            y: 2,
            width: 8,
            height: 6,
        };
        translate_and_clip_placements(&mut placements, body, 0, 0);
        assert_eq!(placements.len(), 2);
        assert_eq!(placements[0].image_id, 1);
        assert_eq!(placements[0].viewport_col, 12);
        assert_eq!(placements[0].viewport_row, 5);
        assert_eq!(placements[0].grid_cols, 6);
        assert_eq!(placements[0].grid_rows, 3);
        assert_eq!(placements[1].image_id, 3);
        assert_eq!(placements[1].viewport_col, 10);
        assert_eq!(placements[1].viewport_row, 3);
        assert_eq!(placements[1].grid_cols, 3);
        assert_eq!(placements[1].grid_rows, 4);
    }

    #[test]
    fn composition_clipping_scales_pixels_and_source_rects_on_all_four_edges() {
        let mut placements = vec![TerminalImagePlacement {
            image_id: 9,
            viewport_col: -1,
            viewport_row: -1,
            grid_cols: 4,
            grid_rows: 4,
            cell_offset_x: 0,
            cell_offset_y: 0,
            pixel_width: 32,
            pixel_height: 64,
            source_x: 0,
            source_y: 0,
            source_width: 64,
            source_height: 128,
            ..Default::default()
        }];
        let body = Rect {
            x: 5,
            y: 3,
            width: 2,
            height: 2,
        };
        translate_and_clip_placements(&mut placements, body, 8, 16);
        assert_eq!(placements.len(), 1);
        let p = &placements[0];
        assert_eq!(p.viewport_col, 5);
        assert_eq!(p.viewport_row, 3);
        assert_eq!(p.grid_cols, 2);
        assert_eq!(p.grid_rows, 2);
        assert_eq!(p.pixel_width, 16);
        assert_eq!(p.pixel_height, 32);
        assert_eq!(p.source_x, 16);
        assert_eq!(p.source_y, 32);
        assert_eq!(p.source_width, 32);
        assert_eq!(p.source_height, 64);
    }

    #[test]
    fn sent_image_cache_evicts_oldest_after_max_entries() {
        let mut cache = SentImageCache::default();
        let tid = Uuid::new_v4();
        for id in 0..(MAX_SENT_IMAGES as u32) {
            cache.insert(tid, id, 1);
        }
        assert!(cache.touch(tid, 0, 1));
        cache.insert(tid, 999, 1);
        assert!(cache.touch(tid, 0, 1));
        assert!(!cache.touch(tid, 1, 1));
    }

    #[test]
    fn pending_image_upload_resumes_from_interrupted_chunk_index() {
        let (tx, mut rx) = mpsc::channel(2);
        let mut upload = PendingImageUpload {
            terminal_id: Uuid::new_v4(),
            pane_id: "p1".into(),
            image_id: 42,
            generation: 1,
            width: 10,
            height: 10,
            png_bytes: vec![0xab; corvid_protocol::TERMINAL_IMAGE_CHUNK_BYTES * 2 + 10],
            next_chunk_idx: 0,
        };
        let route = InputRoute {
            client_id: Uuid::new_v4(),
            connection_generation: 1,
            view_revision: 1,
            terminal_id: upload.terminal_id,
            writer_lease_generation: 1,
        };
        // Capacity 2 reserves 1 slot for Event::Render, so 1 chunk sends per drain.
        assert!(!upload.send_available(route, &tx));
        assert_eq!(upload.next_chunk_idx, 1);
        let _ = rx.try_recv().unwrap();

        assert!(!upload.send_available(route, &tx));
        assert_eq!(upload.next_chunk_idx, 2);
        let _ = rx.try_recv().unwrap();

        assert!(upload.send_available(route, &tx));
        assert_eq!(upload.next_chunk_idx, 3);
        let last = rx.try_recv().unwrap();
        match last {
            Event::TerminalImage { image, .. } => {
                assert_eq!(
                    image.offset as usize,
                    corvid_protocol::TERMINAL_IMAGE_CHUNK_BYTES * 2
                );
                assert_eq!(image.png_chunk.len(), 10);
            }
            _ => panic!("expected TerminalImage"),
        }
    }

    #[test]
    fn encode_mouse_click_respects_x10_and_sets_swallow_release() {
        let mouse = Mouse::parse(b"\x1b[<2;4;3M").unwrap();
        let mut meta = corvid_protocol::TerminalFrameMeta {
            wheel_encoding: corvid_protocol::wire::WheelEncoding::Sgr,
            mouse_tracking: Some(corvid_protocol::wire::MouseTrackingMode::Button),
            ..Default::default()
        };

        let (bytes, swallow) = encode_mouse_click(mouse, &meta);
        assert_eq!(bytes, b"\x1b[<2;4;3M\x1b[<2;4;3m");
        assert_eq!(swallow, Some(2));

        // Verify the swallow code matches the real release and ignores other buttons.
        assert!(
            Mouse::parse(b"\x1b[<2;4;3m")
                .unwrap()
                .is_release_of(swallow.unwrap())
        );
        assert!(
            !Mouse::parse(b"\x1b[<0;4;3m")
                .unwrap()
                .is_release_of(swallow.unwrap())
        );

        // In X10 mode, only Press is sent and no release is swallowed.
        meta.mouse_tracking = Some(corvid_protocol::wire::MouseTrackingMode::X10);
        let (x10_bytes, x10_swallow) = encode_mouse_click(mouse, &meta);
        assert_eq!(x10_bytes, b"\x1b[<2;4;3M");
        assert_eq!(x10_swallow, None);
    }

    #[test]
    fn route_unfocused_pane_mouse_handles_buttons_modifiers_and_header() {
        let pane = Uuid::new_v4();
        // Split pane body starts below the 1-row pane header (header is y=2, body is y=3..12).
        let body = corvid_core::navigation::Rect {
            x: 10,
            y: 3,
            width: 20,
            height: 9,
        };

        // Body clicks: Left, Middle, Right, and Shift/Alt/Ctrl-modified all forward Click.
        for code in [0u8, 1, 2, 4, 8, 16] {
            let mouse = Mouse::parse(format!("\x1b[<{code};15;6M").as_bytes()).unwrap();
            match route_unfocused_pane_mouse(pane, body, mouse) {
                Some(KeyCommand::Click(target, rel)) => {
                    assert_eq!(target, pane);
                    assert_eq!((rel.x, rel.y), (4, 2));
                }
                _ => panic!("expected Click for code {code}"),
            }
        }

        // Wheel on unfocused pane body is ignored.
        let wheel = Mouse::parse(b"\x1b[<64;15;6M").unwrap();
        assert!(route_unfocused_pane_mouse(pane, body, wheel).is_none());

        // Header left click focuses pane without forwarding click; right click on header is ignored.
        let header_left = Mouse::parse(b"\x1b[<0;15;3M").unwrap();
        assert!(matches!(
            route_unfocused_pane_mouse(pane, body, header_left),
            Some(KeyCommand::Tab(TabCommand::Pane(id))) if id == pane
        ));
        let header_right = Mouse::parse(b"\x1b[<2;15;3M").unwrap();
        assert!(route_unfocused_pane_mouse(pane, body, header_right).is_none());
    }
}
