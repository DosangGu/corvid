use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use anyhow::Result;
use corvid_async::{mpsc, oneshot, watch};
use corvid_core::layout::Location;
use corvid_core::{InputRoute, Viewport};
use corvid_protocol::{COMMAND_TIMEOUT, ProtocolFault};
use portable_pty::ExitStatus;
use uuid::Uuid;

use super::launch::{Launch, LaunchScope, RetainedTerminal};
use super::screen::ScreenSnapshot;
use super::ui::keys::{Keymap, TabCommand};
use super::ui::navigation::Mouse;
use super::ui::status::TuiViewport;
use super::wakeup::WorkerWakeup;
use crate::runtime::executor::Task;

pub(super) const COMMAND_CAPACITY: usize = 32;

pub(super) type Reply<T> = Result<T, ProtocolFault>;
pub(super) type PreviewSnapshotReply = oneshot::Receiver<Reply<(Viewport, Arc<ScreenSnapshot>)>>;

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
    pub(crate) palette_shortcut_hint: Option<String>,
    pub(crate) events: mpsc::Sender<Event>,
}

pub(crate) enum Action {
    Input {
        route: InputRoute,
        sequence: u64,
        bytes: Vec<u8>,
    },
    ToggleCommandPalette {
        route: InputRoute,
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
    RenameTab {
        route: InputRoute,
        tab: Option<Uuid>,
        name: String,
    },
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
    InvokePlugin {
        route: InputRoute,
        plugin_id: String,
        action_id: String,
        title: String,
        allow_panes: bool,
    },
    Click(Uuid, Mouse),
    Close(corvid_core::layout::CloseTarget),
    Restart(corvid_core::layout::Location),
    DisconnectOthers,
}

pub(crate) type PreviewFrame = (Viewport, Vec<u8>, Vec<u32>);

pub(crate) struct Render {
    pub(crate) route: InputRoute,
    pub(crate) generation: u64,
    pub(crate) frame_id: u64,
    pub(crate) base_frame_id: Option<u64>,
    pub(crate) meta: corvid_protocol::TerminalFrameMeta,
    pub(crate) wrapped_rows: Vec<u32>,
    pub(crate) ansi: Vec<u8>,
}

pub(super) enum Command {
    Restore(
        Launch,
        Option<(TuiViewport, Keymap)>,
        oneshot::Sender<Reply<Uuid>>,
    ),
    SyncIdleViewport {
        viewport: TuiViewport,
        location: Location,
        keymap: Keymap,
    },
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
    FinishPluginInvoke {
        route: InputRoute,
        notice: String,
    },
    Preview(oneshot::Sender<Reply<PreviewFrame>>),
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
    ExportColdSnapshot {
        include_kitty_images: bool,
        max_compressed_bytes: u64,
        reply: oneshot::Sender<Reply<Option<crate::sync::cold_snapshots::ExportedColdSnapshot>>>,
    },
    Restart(
        Option<std::path::PathBuf>,
        Option<Launch>,
        oneshot::Sender<Reply<(Uuid, Option<InputRoute>)>>,
    ),
}

struct CommandSender {
    tx: mpsc::Sender<Command>,
    wakeup: Arc<WorkerWakeup>,
}

impl CommandSender {
    fn try_send(&self, command: Command) -> Result<(), ()> {
        let result = self.tx.try_send(command);
        if result.is_ok() {
            self.wakeup.signal();
        }
        result.map_err(|_| ())
    }

    async fn send(&self, command: Command) -> Result<(), ()> {
        let result = self.tx.send(command).await;
        if result.is_ok() {
            self.wakeup.signal();
        }
        result.map_err(|_| ())
    }
}

impl Drop for CommandSender {
    fn drop(&mut self) {
        self.wakeup.signal();
    }
}

#[derive(Clone)]
pub(crate) struct TerminalHandle {
    commands: Arc<CommandSender>,
    live: Arc<AtomicBool>,
    viewing: Arc<AtomicBool>,
    screen_version: watch::Sender<u64>,
    phase: Arc<AtomicU8>,
}

pub(crate) fn worker_phase_name(code: u8) -> &'static str {
    super::worker::phase_name(code)
}

impl TerminalHandle {
    pub(crate) async fn restore(
        &self,
        launch: Launch,
        preferred_viewport: Option<(TuiViewport, Keymap)>,
    ) -> Reply<Uuid> {
        let (send, receive) = oneshot::channel();
        self.commands
            .try_send(Command::Restore(launch, preferred_viewport, send))
            .map_err(|_| overloaded())?;
        timeout_reply(receive).await
    }

    pub(crate) fn sync_idle_viewport(
        &self,
        viewport: TuiViewport,
        location: Location,
        keymap: Keymap,
    ) {
        let _ = self.commands.try_send(Command::SyncIdleViewport {
            viewport,
            location,
            keymap,
        });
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

    pub(crate) fn try_preview_snapshot(&self) -> Option<PreviewSnapshotReply> {
        let (send, reply) = oneshot::channel();
        self.commands
            .try_send(Command::PreviewSnapshot(send))
            .is_ok()
            .then_some(reply)
    }

    fn start_worker(
        scope: LaunchScope,
        recovery: Option<(RetainedTerminal, oneshot::Sender<Result<()>>)>,
    ) -> (Self, crate::runtime::executor::Task) {
        let (tx, receiver) = mpsc::channel(COMMAND_CAPACITY);
        let wakeup = Arc::new(WorkerWakeup::new().expect("create worker wakeup"));
        let worker_wakeup = Arc::clone(&wakeup);
        let commands = Arc::new(CommandSender { tx, wakeup });
        let live = Arc::new(AtomicBool::new(false));
        let viewing = Arc::new(AtomicBool::new(false));
        let (screen_version, _) = watch::channel(0u64);
        let phase = Arc::new(AtomicU8::new(super::worker::PHASE_INIT));
        let worker_live = Arc::clone(&live);
        let worker_viewing = Arc::clone(&viewing);
        let worker_version = screen_version.clone();
        let worker_phase = Arc::clone(&phase);
        let worker = crate::runtime::executor::spawn_worker(move || {
            super::worker::run_worker(
                scope,
                recovery,
                receiver,
                worker_wakeup,
                worker_live,
                worker_viewing,
                worker_version,
                worker_phase,
            );
        });
        (
            Self {
                commands,
                live,
                viewing,
                screen_version,
                phase,
            },
            worker,
        )
    }

    pub(crate) fn worker_phase(&self) -> Arc<AtomicU8> {
        Arc::clone(&self.phase)
    }

    #[cfg(test)]
    pub(crate) fn worker_phase_name(&self) -> &'static str {
        worker_phase_name(self.phase.load(Ordering::Relaxed))
    }
    pub(crate) fn has_live_terminal(&self) -> bool {
        self.live.load(Ordering::Acquire)
    }

    pub(crate) fn has_view(&self) -> bool {
        self.viewing.load(Ordering::Acquire)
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

    pub(crate) fn screen_version_current(&self) -> u64 {
        *self.screen_version.subscribe().borrow()
    }

    pub(crate) async fn export_cold_snapshot(
        &self,
        include_kitty_images: bool,
        max_compressed_bytes: u64,
    ) -> Reply<Option<crate::sync::cold_snapshots::ExportedColdSnapshot>> {
        let (send, receive) = oneshot::channel();
        self.commands
            .try_send(Command::ExportColdSnapshot {
                include_kitty_images,
                max_compressed_bytes,
                reply: send,
            })
            .map_err(|_| overloaded())?;
        timeout_reply(receive).await
    }

    pub(crate) async fn preview(&self) -> Reply<PreviewFrame> {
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
        launch_override: Option<Launch>,
    ) -> Reply<(Uuid, Option<InputRoute>)> {
        let (send, receive) = oneshot::channel();
        self.commands
            .try_send(Command::Restart(cwd, launch_override, send))
            .map_err(|_| overloaded())?;
        let result = timeout_reply(receive).await;
        #[cfg(test)]
        if let Err(ref fault) = result
            && fault.code == "Timeout"
        {
            eprintln!(
                "TerminalHandle::restart timed out at worker phase: {}",
                self.worker_phase_name()
            );
        }
        result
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
        crate::runtime::executor::time::timeout(
            COMMAND_TIMEOUT,
            self.commands.send(Command::Resume(route)),
        )
        .await
        .map_err(|_| overloaded())?
        .map_err(|_| terminal_fault())
    }

    pub(crate) async fn finish_plugin_invoke(
        &self,
        route: InputRoute,
        notice: String,
    ) -> Reply<()> {
        crate::runtime::executor::time::timeout(
            COMMAND_TIMEOUT,
            self.commands
                .send(Command::FinishPluginInvoke { route, notice }),
        )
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
        crate::runtime::executor::time::timeout(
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

pub(super) fn overloaded() -> ProtocolFault {
    ProtocolFault::new("LimitExceeded", "terminal command queue is unavailable")
}

pub(super) async fn timeout_reply<T>(reply: oneshot::Receiver<Reply<T>>) -> Reply<T> {
    crate::runtime::executor::time::timeout(COMMAND_TIMEOUT, reply)
        .await
        .map_err(|_| ProtocolFault::new("Timeout", "terminal transition timed out"))?
        .map_err(|_| terminal_fault())?
}

pub(super) fn stale_route() -> ProtocolFault {
    ProtocolFault::new("StaleRoute", "input belongs to a retired terminal route")
}

pub(super) fn terminal_fault() -> ProtocolFault {
    ProtocolFault::new(
        "TerminalUnavailable",
        "terminal I/O failed or the terminal is no longer live",
    )
}

pub(super) fn input_busy() -> ProtocolFault {
    let mut fault = ProtocolFault::new("InputBusy", "a paste transaction is in progress");
    fault.retryable = true;
    fault
}
