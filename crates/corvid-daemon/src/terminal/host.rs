use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use super::screen::ScreenSnapshot;
use anyhow::{Context, Result, bail, ensure};
use compio::time::{interval, timeout as host_timeout, timeout_at as host_timeout_at};
use corvid_core::Viewport;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use corvid_protocol::unix::{RuntimeDir, SocketRole};
#[cfg(windows)]
use corvid_protocol::windows::{DaemonPipe, StateDirectory};
use corvid_protocol::wire::WheelEncoding;
use corvid_protocol::{COMMAND_TIMEOUT, RENDER_LIMIT};
use portable_pty::{CommandBuilder, ExitStatus};
use prost::{Enumeration, Message};
use std::time::Instant;
use uuid::Uuid;

use super::session::{ReadState, TerminalSession};
use corvid_vt::input::{Kind, WriteFailure};

mod native;
use native::{read_message as receive_host_message, write_message as send_host_message};

pub const COMMAND: &str = "terminal-host";
const TICK: Duration = Duration::from_millis(8);
const VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, Enumeration, PartialEq, Eq)]
#[repr(i32)]
pub(super) enum Operation {
    Hello = 0,
    Poll = 1,
    Resize = 2,
    Keys = 3,
    Paste = 4,
    Fence = 5,
    Preview = 6,
    Render = 7,
    Retain = 8,
    CancelRetain = 9,
    Stop = 10,
    History = 11,
    ShellHistory = 12,
    SetColors = 13,
    SetKittyGraphics = 14,
    GetImage = 15,
    TickAnimations = 16,
}

#[derive(Clone, Message, PartialEq)]
struct Request {
    #[prost(enumeration = "Operation", tag = "1")]
    operation: i32,
    #[prost(uint32, tag = "2")]
    rows: u32,
    #[prost(uint32, tag = "3")]
    cols: u32,
    #[prost(bytes = "vec", tag = "4")]
    bytes: Vec<u8>,
    #[prost(bool, tag = "5")]
    incremental: bool,
    #[prost(uint32, tag = "6")]
    footer_row: u32,
    #[prost(uint32, tag = "7")]
    version: u32,
    #[prost(bool, tag = "8")]
    clipboard_enabled: bool,
    #[prost(bool, tag = "9")]
    clipboard_reset: bool,
    #[prost(message, optional, tag = "10")]
    terminal_colors: Option<corvid_protocol::wire::TerminalColors>,
    #[prost(uint32, tag = "11")]
    cell_width_px: u32,
    #[prost(uint32, tag = "12")]
    cell_height_px: u32,
    #[prost(uint32, tag = "13")]
    image_id: u32,
    #[prost(uint64, tag = "14")]
    now_ms: u64,
    #[prost(bool, tag = "15")]
    allow_file_transfer: bool,
}

#[derive(Message)]
pub(super) struct Response {
    #[prost(bool, tag = "1")]
    pub(super) rejected: bool,
    #[prost(bool, tag = "2")]
    pub(super) changed: bool,
    #[prost(bool, tag = "3")]
    pub(super) paste_pending: bool,
    #[prost(uint32, optional, tag = "4")]
    pub(super) exit_code: Option<u32>,
    #[prost(string, tag = "5")]
    pub(super) signal: String,
    #[prost(uint32, optional, tag = "6")]
    pub(super) pid: Option<u32>,
    #[prost(uint32, tag = "7")]
    rows: u32,
    #[prost(uint32, tag = "8")]
    cols: u32,
    #[prost(bytes = "vec", tag = "9")]
    bytes: Vec<u8>,
    #[prost(uint32, tag = "10")]
    version: u32,
    #[prost(uint32, tag = "11")]
    failure: u32,
    #[prost(bool, tag = "12")]
    partial: bool,
    #[prost(message, optional, tag = "13")]
    history: Option<corvid_protocol::wire::TerminalHistory>,
    #[cfg(windows)]
    #[prost(uint64, optional, tag = "14")]
    process_created: Option<u64>,
    #[prost(string, tag = "15")]
    pub(super) title: String,
    #[prost(enumeration = "WheelEncoding", tag = "16")]
    wheel_encoding: i32,
    #[prost(bool, optional, tag = "17")]
    alternate_screen: Option<bool>,
    #[prost(string, optional, tag = "18")]
    pub(super) clipboard: Option<String>,
    #[prost(message, optional, tag = "19")]
    pub(super) program_status: Option<corvid_protocol::wire::ProgramStatus>,
    #[prost(message, optional, tag = "20")]
    pub(super) reported_directory: Option<corvid_protocol::wire::ReportedDirectory>,
    #[prost(enumeration = "corvid_protocol::wire::MouseTrackingMode", tag = "21")]
    mouse_tracking: i32,
    #[prost(message, repeated, tag = "22")]
    pub(super) notifications: Vec<corvid_protocol::wire::TerminalNotification>,
    #[prost(message, optional, tag = "23")]
    pub(super) execution_context: Option<corvid_protocol::wire::ExecutionContext>,
    #[prost(message, optional, tag = "24")]
    terminal_colors: Option<corvid_protocol::wire::TerminalColors>,
    #[prost(
        enumeration = "corvid_protocol::wire::PointerShape",
        optional,
        tag = "25"
    )]
    pointer_shape: Option<i32>,
    #[prost(message, repeated, tag = "26")]
    pub(super) user_vars: Vec<corvid_protocol::wire::UserVar>,
    #[prost(optional, uint32, tag = "27")]
    kitty_keyboard_flags: Option<u32>,
    #[prost(optional, bool, tag = "28")]
    focus_events: Option<bool>,
    #[prost(message, repeated, tag = "29")]
    image_placements: Vec<corvid_protocol::wire::TerminalImagePlacement>,
    #[prost(uint64, tag = "30")]
    image_generation: u64,
    #[prost(uint32, tag = "31")]
    image_width: u32,
    #[prost(uint32, tag = "32")]
    image_height: u32,
    #[prost(bytes = "vec", tag = "33")]
    image_png: Vec<u8>,
    #[prost(uint64, optional, tag = "34")]
    next_animation_ms: Option<u64>,
    #[prost(string, repeated, tag = "35")]
    dnd_accept_mimes: Vec<String>,
    #[prost(message, repeated, tag = "36")]
    pub(super) dnd_requests: Vec<corvid_protocol::wire::TerminalDndRequest>,
    #[prost(message, repeated, tag = "37")]
    pub(super) program_status_transitions: Vec<ProgramStatusTransition>,
    #[prost(optional, bool, tag = "38")]
    sgr_pixels_mouse: Option<bool>,
    #[prost(string, tag = "39")]
    pub(super) host_version: String,
    #[prost(string, repeated, tag = "40")]
    pub(super) host_capabilities: Vec<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(super) struct ProgramStatusTransition {
    #[prost(message, optional, tag = "1")]
    pub(super) status: Option<corvid_protocol::wire::ProgramStatus>,
}

impl Response {
    pub(super) fn status(&self) -> Option<ExitStatus> {
        self.exit_code.map(|code| {
            if self.signal.is_empty() {
                ExitStatus::with_exit_code(code)
            } else {
                ExitStatus::with_signal(&self.signal)
            }
        })
    }

    pub(super) fn write_failure(&self) -> Option<WriteFailure> {
        let kind = match self.failure {
            1 => Kind::Keys,
            2 => Kind::Paste,
            3 => Kind::Reply,
            _ => return None,
        };
        Some(WriteFailure {
            kind,
            partial: self.partial,
        })
    }
}

pub(super) struct Client {
    connection: native::ClientConnection,
    pub(super) pid: Option<u32>,
    #[cfg(windows)]
    pub(super) process_key: Option<crate::native_process::ProcessKey>,
    pub(super) host_version: Option<String>,
    pub(super) host_capabilities: Vec<String>,
    pub(super) paste_pending: bool,
    pub(super) retained: bool,
    pub(super) rendered_meta: corvid_protocol::TerminalFrameMeta,
}

#[derive(Clone)]
pub(crate) struct HostConfig {
    pub(crate) root: PathBuf,
    executable: PathBuf,
}

impl HostConfig {
    pub(crate) fn new(root: &Path) -> Result<Self> {
        let executable = std::env::current_exe()?;
        #[cfg(windows)]
        let executable = {
            let runtime = StateDirectory::open(root)?;
            retire_host_copies(root)?;
            if corvid_update::Installation::at(&executable)
                .is_ok_and(|install| install.root.is_some())
            {
                executable
            } else {
                // In-place SSH updates and development builds still need a private image.
                let name = format!("pty-host-{}.exe", Uuid::new_v4().simple());
                runtime.replace_private_file(&name, &std::fs::read(&executable)?)?;
                root.join(name)
            }
        };
        Ok(Self {
            root: root.into(),
            executable,
        })
    }
}

#[cfg(windows)]
fn retire_host_copies(root: &Path) -> Result<()> {
    let mut pending = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_type()?.is_file()
            && entry.file_name().to_str().is_some_and(|name| {
                name.strip_prefix("pty-host-")
                    .and_then(|s| s.strip_suffix(".exe"))
                    .is_some_and(|s| s.len() == 32 && Uuid::parse_str(s).is_ok())
            })
            && std::fs::remove_file(entry.path()).is_err()
        {
            pending.push(entry.path());
        }
    }
    if !pending.is_empty() {
        // The daemon instance lock protects enumeration. Retry only these old UUIDs,
        // so newly created host images remain available for future pane creation.
        crate::executor::spawn(async move {
            while !pending.is_empty() {
                crate::executor::time::sleep(std::time::Duration::from_secs(15)).await;
                pending.retain(|path| match std::fs::remove_file(path) {
                    Ok(()) => false,
                    Err(e) => e.kind() != std::io::ErrorKind::NotFound,
                });
            }
        })
        .detach();
    }
    Ok(())
}

impl Client {
    pub(super) fn set_colors(
        &mut self,
        colors: corvid_protocol::wire::TerminalColors,
    ) -> Result<()> {
        let response = self.call(Request {
            operation: Operation::SetColors as i32,
            terminal_colors: Some(colors),
            ..Default::default()
        })?;
        // Older retained hosts may not recognize Operation::SetColors.
        let _ = response;
        Ok(())
    }

    pub(super) fn history(
        &mut self,
        shell_only: bool,
    ) -> Result<corvid_protocol::wire::TerminalHistory> {
        let operation = if shell_only {
            Operation::ShellHistory
        } else {
            Operation::History
        };
        let response = self.command(operation, Vec::new())?;
        ensure!(!response.rejected, "terminal host could not read history");
        response
            .history
            .context("terminal host did not return history")
    }
    pub(super) fn start(
        config: &HostConfig,
        id: Uuid,
        command: CommandBuilder,
        size: Viewport,
    ) -> Result<Self> {
        let directory = directory(&config.root, id);
        let mut helper = Command::new(&config.executable);
        helper
            .arg(COMMAND)
            .arg(&directory)
            .arg(id.to_string())
            .arg(size.cols.to_string())
            .arg(size.rows.to_string())
            .arg(command.get_cwd().map_or_else(OsString::new, Clone::clone))
            .args(command.get_argv())
            .env_clear()
            .envs(helper_environment(&command))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            use std::os::unix::process::CommandExt;

            // The host keeps its own PTY and can outlive a planned daemon shutdown.
            unsafe {
                helper.pre_exec(|| {
                    if nix::libc::setsid() == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
            helper.creation_flags(0x0000_0008 | 0x0000_0200);
        }
        let mut child = helper.spawn().context("starting terminal host")?;
        let result = Self::connect(&config.root, id, true);
        if result.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        } else {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        result
    }

    pub(super) fn connect(root: &Path, id: Uuid, starting: bool) -> Result<Self> {
        let directory = directory(root, id);
        let connection = native::ClientConnection::connect(directory.clone(), starting)?;
        let mut client = Self {
            connection,
            pid: None,
            #[cfg(windows)]
            process_key: None,
            host_version: None,
            host_capabilities: Vec::new(),
            paste_pending: false,
            retained: false,
            rendered_meta: corvid_protocol::TerminalFrameMeta::default(),
        };
        let response = client.call(Request {
            operation: Operation::Hello as i32,
            bytes: id.as_bytes().to_vec(),
            version: VERSION,
            ..Default::default()
        })?;
        ensure!(
            response.version == VERSION && !response.rejected,
            "incompatible terminal host"
        );
        client.pid = response.pid;
        #[cfg(windows)]
        if let Some((pid, created)) = response.pid.zip(response.process_created) {
            client.process_key = Some(crate::native_process::ProcessKey { pid, created });
        }
        client.host_version = (!response.host_version.is_empty()).then_some(response.host_version);
        client.host_capabilities = response.host_capabilities;
        Ok(client)
    }

    pub(super) fn host_outdated(&self) -> bool {
        self.host_version.as_deref() != Some(env!("CARGO_PKG_VERSION"))
    }

    pub(super) fn command(&mut self, operation: Operation, bytes: Vec<u8>) -> Result<Response> {
        let response = self.call(Request {
            operation: operation as i32,
            bytes,
            ..Default::default()
        })?;
        if !response.rejected {
            match operation {
                Operation::Retain => self.retained = true,
                Operation::CancelRetain => self.retained = false,
                _ => {}
            }
        }
        Ok(response)
    }

    pub(super) fn poll(
        &mut self,
        clipboard_enabled: bool,
        clipboard_reset: bool,
    ) -> Result<Response> {
        self.call(Request {
            operation: Operation::Poll as i32,
            clipboard_enabled,
            clipboard_reset,
            ..Default::default()
        })
    }

    pub(super) fn resize_with_cell_size(
        &mut self,
        viewport: Viewport,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> Result<()> {
        let response = self.call(Request {
            operation: Operation::Resize as i32,
            rows: viewport.rows.get().into(),
            cols: viewport.cols.get().into(),
            cell_width_px,
            cell_height_px,
            ..Default::default()
        })?;
        ensure!(!response.rejected, "terminal host could not resize the PTY");
        Ok(())
    }

    pub(super) fn set_kitty_graphics_policy(
        &mut self,
        policy: corvid_vt::KittyGraphicsPolicy,
    ) -> Result<()> {
        let response = self.call(Request {
            operation: Operation::SetKittyGraphics as i32,
            incremental: policy.enabled,
            allow_file_transfer: policy.allow_file_transfer,
            ..Default::default()
        })?;
        ensure!(
            !response.rejected,
            "terminal host rejected kitty graphics setting"
        );
        Ok(())
    }

    pub(super) fn encode_image_png(
        &mut self,
        image_id: u32,
    ) -> Result<Option<corvid_vt::EncodedTerminalImage>> {
        let response = self.call(Request {
            operation: Operation::GetImage as i32,
            image_id,
            ..Default::default()
        })?;
        if response.rejected || response.image_png.is_empty() {
            return Ok(None);
        }
        Ok(Some(corvid_vt::EncodedTerminalImage {
            generation: response.image_generation,
            width: response.image_width,
            height: response.image_height,
            png_bytes: response.image_png,
        }))
    }

    pub(super) fn tick_kitty_animations(&mut self, now_ms: u64) -> Result<Option<u64>> {
        let response = self.call(Request {
            operation: Operation::TickAnimations as i32,
            now_ms,
            ..Default::default()
        })?;
        ensure!(!response.rejected, "terminal host rejected animation tick");
        Ok(response.next_animation_ms)
    }

    pub(super) fn render(
        &mut self,
        previous: bool,
        outer: Viewport,
        footer: Option<(u16, &str)>,
    ) -> Result<String> {
        let response = self.call(Request {
            operation: Operation::Render as i32,
            rows: outer.rows.get().into(),
            cols: outer.cols.get().into(),
            incremental: previous,
            footer_row: footer.map_or(0, |(row, _)| row.into()),
            bytes: footer.map_or_else(Vec::new, |(_, ansi)| ansi.as_bytes().to_vec()),
            ..Default::default()
        })?;
        ensure!(!response.rejected, "terminal host could not render");
        let wheel_encoding = response.wheel_encoding();
        let mouse_tracking = response.mouse_tracking();
        let pointer_shape = response
            .pointer_shape
            .and_then(|raw| corvid_protocol::wire::PointerShape::try_from(raw).ok());
        self.rendered_meta = corvid_protocol::TerminalFrameMeta {
            wheel_encoding,
            mouse_tracking: Some(mouse_tracking),
            alternate_screen: response.alternate_screen,
            terminal_colors: response.terminal_colors,
            pointer_shape,
            kitty_keyboard_flags: response.kitty_keyboard_flags.unwrap_or(0),
            focus_events: response.focus_events.unwrap_or(false),
            sgr_pixels_mouse: response.sgr_pixels_mouse.unwrap_or(false),
            image_placements: response.image_placements,
            dnd_accept_mimes: response.dnd_accept_mimes,
        };
        Ok(String::from_utf8(response.bytes)?)
    }

    pub(super) fn preview(&mut self) -> Result<(Viewport, Vec<u8>)> {
        let response = self.command(Operation::Preview, Vec::new())?;
        ensure!(
            !response.rejected,
            "terminal host could not render a preview"
        );
        Ok((viewport(response.cols, response.rows)?, response.bytes))
    }

    fn call(&mut self, request: Request) -> Result<Response> {
        let response = self.connection.call(request)?;
        self.paste_pending = response.paste_pending;
        Ok(response)
    }
}

fn helper_environment(command: &CommandBuilder) -> Vec<(OsString, OsString)> {
    let mut keys: std::collections::BTreeSet<OsString> =
        std::env::vars_os().map(|(key, _)| key).collect();
    keys.extend(command.iter_extra_env_as_str().map(|(key, _)| key.into()));
    keys.extend(
        [
            "TERM",
            "COLORTERM",
            "TERM_PROGRAM",
            "TERM_PROGRAM_VERSION",
            "PATH",
            "CORVID_SHELL_COMMANDS",
            "CORVID_ORIGINAL_ZDOTDIR",
            "ZDOTDIR",
        ]
        .into_iter()
        .map(OsString::from),
    );
    keys.into_iter()
        .filter_map(|key| {
            command
                .get_env(&key)
                .map(|value| (key.clone(), value.to_owned()))
        })
        .collect()
}

fn directory(root: &Path, id: Uuid) -> PathBuf {
    root.join(format!("p-{:012x}", id.as_u128() >> 80))
}

pub fn run_helper(mut args: impl Iterator<Item = OsString>) -> Result<()> {
    let path = PathBuf::from(args.next().context("missing terminal host directory")?);
    let id: Uuid = numeric_arg(&mut args)?;
    let cols = numeric_arg(&mut args)?;
    let rows = numeric_arg(&mut args)?;
    let size = viewport(cols, rows)?;
    let cwd = args.next().context("missing terminal working directory")?;
    let mut command = if let Some(program) = args.next() {
        let mut command = CommandBuilder::new(program);
        command.args(args);
        command
    } else {
        CommandBuilder::new_default_prog()
    };
    if !cwd.is_empty() {
        command.cwd(cwd);
    }
    compio::runtime::Runtime::new()?.block_on(serve(&path, id, command, size))
}

fn numeric_arg<T: std::str::FromStr>(args: &mut impl Iterator<Item = OsString>) -> Result<T> {
    args.next()
        .and_then(|arg| arg.to_str()?.parse().ok())
        .context("invalid terminal host argument")
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn serve(path: &Path, id: Uuid, command: CommandBuilder, size: Viewport) -> Result<()> {
    let runtime = RuntimeDir::create(path)?;
    let instance = runtime.lock_instance()?;
    let listener = crate::platform::bind(&instance, SocketRole::TerminalHost).await?;
    let mut host = Host::new(id, command, size)?;
    loop {
        let stream = host
            .wait(async {
                loop {
                    if let Some(stream) = listener.accept().await? {
                        return Ok(stream);
                    }
                }
            })
            .await?;
        match host.attached(stream).await {
            Ok(true) => {}
            Ok(false) => break,
            Err(_) if host.retain => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(windows)]
async fn serve(path: &Path, id: Uuid, command: CommandBuilder, size: Viewport) -> Result<()> {
    let runtime = StateDirectory::create_all(path)?;
    let _instance = runtime.lock_instance()?;
    let listener = crate::platform::Listener::bind(&runtime, DaemonPipe::TerminalHost)?;
    let mut host = Host::new(id, command, size)?;
    loop {
        let stream = host.wait(listener.accept()).await?;
        match host.attached(stream).await {
            Ok(true) => {}
            Ok(false) => break,
            Err(_) if host.retain => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

struct Host {
    id: Uuid,
    session: TerminalSession,
    previous: Option<ScreenSnapshot>,
    exit: Option<ExitStatus>,
    failure: Option<WriteFailure>,
    changed: bool,
    retain: bool,
    deadline: Instant,
}

impl Host {
    fn new(id: Uuid, command: CommandBuilder, size: Viewport) -> Result<Self> {
        Ok(Self {
            id,
            session: TerminalSession::start(command, size)?,
            previous: None,
            exit: None,
            failure: None,
            changed: true,
            retain: false,
            deadline: Instant::now() + COMMAND_TIMEOUT,
        })
    }

    async fn wait<S>(&mut self, accept: impl Future<Output = Result<S>>) -> Result<S> {
        let mut interval = interval(TICK);
        let deadline = if self.retain {
            None
        } else {
            Some(self.deadline)
        };
        let accept = async {
            match deadline {
                Some(deadline) => host_timeout_at(deadline, accept).await?,
                None => accept.await,
            }
        };
        corvid_async::pin!(accept);
        loop {
            corvid_async::select! {
                result = &mut accept => return result,
                _ = interval.tick() => {
                    self.advance()?;
                    ensure!(self.exit.is_none(), "terminal exited during handoff");
                }
            }
        }
    }

    async fn attached(&mut self, mut stream: crate::platform::Stream) -> Result<bool> {
        let greeting: Request =
            host_timeout(COMMAND_TIMEOUT, receive_host_message(&mut stream)).await??;
        if !(greeting.operation == Operation::Hello as i32
            && greeting.version == VERSION
            && greeting.bytes == self.id.as_bytes())
        {
            let rejection = Response {
                rejected: true,
                version: VERSION,
                ..Default::default()
            };
            host_timeout(COMMAND_TIMEOUT, send_host_message(&mut stream, rejection)).await??;
            bail!("terminal host identity or version mismatch");
        }
        self.previous = None;
        self.retain = false;
        let mut response = self.response();
        response.version = VERSION;
        response.host_version = env!("CARGO_PKG_VERSION").to_owned();
        response.host_capabilities = host_capabilities();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            response.pid = self.session.pid();
        }
        #[cfg(windows)]
        if let Some(process) = self.session.process_key() {
            response.pid = Some(process.pid);
            response.process_created = Some(process.created);
        }
        host_timeout(COMMAND_TIMEOUT, send_host_message(&mut stream, response)).await??;
        let mut interval = interval(TICK);
        loop {
            let request = {
                let read = receive_host_message(&mut stream);
                corvid_async::pin!(read);
                loop {
                    corvid_async::select! {
                        result = &mut read => break result,
                        _ = interval.tick() => self.advance()?,
                    }
                }
            };
            let Ok(request) = request else { break };
            let response = self.handle(request);
            if !matches!(
                host_timeout(COMMAND_TIMEOUT, send_host_message(&mut stream, response)).await,
                Ok(Ok(()))
            ) {
                break;
            }
        }
        self.session.screen.configure_clipboard(false, true);
        if self.retain {
            self.session.fence_input()?;
        }
        Ok(self.retain)
    }

    fn advance(&mut self) -> Result<()> {
        if self.exit.is_none() {
            let (state, output) = self.session.read_output()?;
            self.changed |= output;
            if !matches!(state, ReadState::BudgetUsed) {
                self.exit = self.session.try_wait()?;
                if self.exit.is_some() {
                    self.session.screen.expire_program_status();
                }
            }
            if self.failure.is_none() {
                self.failure = if self.exit.is_some() {
                    self.session.input.interrupted_paste()
                } else if matches!(state, ReadState::Eof) {
                    None
                } else {
                    self.session.flush_input().err()
                };
            }
        }
        Ok(())
    }

    fn response(&self) -> Response {
        Response {
            title: self.session.screen.title().to_owned(),
            paste_pending: self.session.input.paste_pending(),
            exit_code: self.exit.as_ref().map(ExitStatus::exit_code),
            signal: self
                .exit
                .as_ref()
                .and_then(ExitStatus::signal)
                .unwrap_or_default()
                .into(),
            ..Default::default()
        }
    }

    fn handle(&mut self, request: Request) -> Response {
        let mut response = self.response();
        response.rejected = self.apply(request, &mut response).is_err();
        response.paste_pending = self.session.input.paste_pending();
        if response.encoded_len() > RENDER_LIMIT {
            response.bytes.clear();
            response.rejected = true;
        }
        response
    }

    fn apply(&mut self, request: Request, response: &mut Response) -> Result<()> {
        match Operation::try_from(request.operation)? {
            Operation::Hello => bail!("terminal host is already connected"),
            Operation::Poll => {
                self.session
                    .screen
                    .configure_clipboard(request.clipboard_enabled, request.clipboard_reset);
                response.clipboard = self.session.screen.take_clipboard();
                for event in self.session.screen.take_vt_events() {
                    match event {
                        corvid_vt::VtEvent::ProgramStatusChanged(status) => {
                            response
                                .program_status_transitions
                                .push(ProgramStatusTransition { status });
                        }
                        corvid_vt::VtEvent::Notification(notification) => {
                            response.notifications.push(notification);
                        }
                    }
                }
                response.dnd_requests = self.session.screen.take_dnd_requests();
                response.program_status = self.session.screen.program_status();
                response.reported_directory = self.session.screen.reported_directory();
                response.execution_context = self.session.screen.execution_context();
                response.user_vars = self.session.screen.user_vars();
                if self
                    .session
                    .screen
                    .is_render_held(std::time::Instant::now())
                {
                    response.changed = false;
                } else {
                    response.changed = std::mem::take(&mut self.changed);
                }
                if let Some(failure) = self.failure.take() {
                    response.failure = match failure.kind {
                        Kind::Keys => 1,
                        Kind::Paste => 2,
                        Kind::Reply => 3,
                    };
                    response.partial = failure.partial;
                    self.session.fence_input()?;
                }
            }
            Operation::Resize => {
                ensure!(!self.session.input.paste_pending(), "paste is pending");
                self.session.complete_input_write()?;
                self.session.resize_with_cell_size(
                    viewport(request.cols, request.rows)?,
                    request.cell_width_px,
                    request.cell_height_px,
                )?;
                self.session.input.fence();
            }
            Operation::Keys => ensure!(
                self.session.input.user(request.bytes),
                "terminal input queue is full"
            ),
            Operation::Paste => ensure!(
                self.session
                    .input
                    .paste(request.bytes, self.session.screen.bracketed_paste()),
                "terminal paste queue is full"
            ),
            Operation::Fence => self.session.fence_input()?,
            Operation::Preview => {
                let size = self.session.screen.viewport();
                response.cols = size.cols.get().into();
                response.rows = size.rows.get().into();
                response.bytes = self.session.screen.redraw(size)?.into_bytes();
            }
            operation @ (Operation::History | Operation::ShellHistory) => {
                response.history =
                    Some(self.session.history(operation == Operation::ShellHistory)?);
            }
            Operation::Render => {
                let size = viewport(request.cols, request.rows)?;
                let footer = if request.footer_row == 0 {
                    None
                } else {
                    Some((
                        request.footer_row.try_into()?,
                        std::str::from_utf8(&request.bytes)?,
                    ))
                };
                let previous = self.previous.as_ref().filter(|_| request.incremental);
                response.bytes = self
                    .session
                    .screen
                    .render(previous, size, footer)?
                    .into_bytes();
                response.wheel_encoding = self.session.screen.wheel_encoding().into();
                response.mouse_tracking = self.session.screen.mouse_tracking().into();
                response.alternate_screen = Some(self.session.screen.alternate_screen());
                response.terminal_colors = self.session.screen.effective_colors();
                response.pointer_shape = self.session.screen.pointer_shape().map(Into::into);
                response.kitty_keyboard_flags = Some(self.session.screen.kitty_keyboard_flags());
                response.focus_events = Some(self.session.screen.focus_events());
                response.sgr_pixels_mouse = Some(self.session.screen.sgr_pixels_mouse());
                response.image_placements = self.session.screen.image_placements()?;
                response.dnd_accept_mimes = self.session.screen.dnd_accept_mimes();
                self.previous = Some(self.session.screen.snapshot()?);
            }
            Operation::SetKittyGraphics => {
                self.session
                    .screen
                    .set_kitty_graphics_policy(corvid_vt::KittyGraphicsPolicy {
                        enabled: request.incremental,
                        allow_file_transfer: request.allow_file_transfer,
                    })?;
            }
            Operation::GetImage => {
                if let Some(image) = self.session.screen.encode_image_png(request.image_id)? {
                    response.image_generation = image.generation;
                    response.image_width = image.width;
                    response.image_height = image.height;
                    response.image_png = image.png_bytes;
                }
            }
            Operation::TickAnimations => {
                response.next_animation_ms =
                    self.session.screen.tick_kitty_animations(request.now_ms)?;
            }
            Operation::Retain => {
                ensure!(!self.session.input.paste_pending(), "paste is pending");
                self.session.fence_input()?;
                self.retain = true;
            }
            Operation::CancelRetain => self.retain = false,
            Operation::Stop => {
                self.exit = self.session.stop();
                *response = self.response();
            }
            Operation::SetColors => {
                let colors = request
                    .terminal_colors
                    .as_ref()
                    .filter(|colors| corvid_protocol::valid_terminal_colors(colors))
                    .context("invalid terminal colors")?;
                let replies = self.session.screen.set_colors(colors)?;
                self.session.input.reply(replies)?;
            }
        }
        Ok(())
    }
}

fn host_capabilities() -> Vec<String> {
    vec![corvid_protocol::KITTY_GRAPHICS_CAPABILITY.to_owned()]
}

fn viewport(cols: u32, rows: u32) -> Result<Viewport> {
    Viewport::new(cols.try_into()?, rows.try_into()?).context("invalid terminal host viewport")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[compio::test]
    async fn rejects_oversized_frames_before_reading_the_payload() {
        let size = ((RENDER_LIMIT + 1) as u32).to_be_bytes();
        let result = native::read_message::<Request>(&mut size.as_slice()).await;
        assert!(result.unwrap_err().to_string().contains("exceeds limit"));
    }

    #[compio::test]
    async fn round_trips_the_versioned_terminal_host_request() {
        let mut bytes = [0; 256];
        let mut writer = bytes.as_mut_slice();
        let request = Request {
            operation: Operation::Hello as i32,
            bytes: Uuid::new_v4().as_bytes().to_vec(),
            version: VERSION,
            ..Default::default()
        };
        native::write_message(&mut writer, request.clone())
            .await
            .unwrap();
        let decoded: Request = native::read_message(&mut bytes.as_slice()).await.unwrap();
        assert_eq!(decoded, request);
    }

    #[compio::test]
    async fn round_trips_program_status_transitions_including_clear() {
        use corvid_protocol::wire::{ProgramPhase, ProgramStatus};

        let mut bytes = [0; 512];
        let mut writer = bytes.as_mut_slice();
        let response = Response {
            program_status_transitions: vec![
                ProgramStatusTransition {
                    status: Some(ProgramStatus {
                        phase: ProgramPhase::Working as i32,
                        app: "claude".to_owned(),
                        osc_7501: true,
                        ..Default::default()
                    }),
                },
                ProgramStatusTransition {
                    status: Some(ProgramStatus {
                        phase: ProgramPhase::Done as i32,
                        app: "claude".to_owned(),
                        osc_7501: true,
                        ..Default::default()
                    }),
                },
                ProgramStatusTransition { status: None },
            ],
            ..Default::default()
        };
        let expected = response.program_status_transitions.clone();
        native::write_message(&mut writer, response).await.unwrap();
        let decoded: Response = native::read_message(&mut bytes.as_slice()).await.unwrap();
        assert_eq!(decoded.program_status_transitions, expected);
    }

    #[test]
    fn hello_response_carries_host_version_and_capabilities() {
        let mut response = Response {
            version: VERSION,
            host_version: env!("CARGO_PKG_VERSION").to_owned(),
            host_capabilities: host_capabilities(),
            ..Default::default()
        };
        let encoded = response.encode_to_vec();
        let decoded = Response::decode(encoded.as_slice()).unwrap();
        assert_eq!(decoded.host_version, env!("CARGO_PKG_VERSION"));
        assert!(
            decoded
                .host_capabilities
                .iter()
                .any(|cap| cap == corvid_protocol::KITTY_GRAPHICS_CAPABILITY)
        );

        // Legacy pre-version hosts omit host_version (empty string).
        response.host_version.clear();
        let legacy_decoded = Response::decode(response.encode_to_vec().as_slice()).unwrap();
        let legacy_version =
            (!legacy_decoded.host_version.is_empty()).then_some(legacy_decoded.host_version);
        assert!(legacy_version.is_none());
        assert_ne!(legacy_version.as_deref(), Some(env!("CARGO_PKG_VERSION")));
    }
}
