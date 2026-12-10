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
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod scm_rights;
use native::{read_message as receive_host_message, write_message as send_host_message};

pub const COMMAND: &str = "terminal-host";
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub const ADOPT_COMMAND: &str = "terminal-host-adopt";
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub const LIVE_MIGRATE_CAPABILITY: &str = "live_migrate.v1";
const TICK: Duration = Duration::from_millis(8);
const VERSION: u32 = 1;
#[cfg(any(target_os = "linux", target_os = "macos"))]
const MAX_SNAPSHOT_BYTES: u64 = 64 * 1024 * 1024;
#[cfg(any(target_os = "linux", target_os = "macos"))]
const MIGRATE_SOCKET: &str = "migrate.sock";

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
    ExportHandoff = 17,
    CommitMigrate = 18,
    AbortMigrate = 19,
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
    #[prost(bool, tag = "16")]
    fence: bool,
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
    #[prost(bytes = "vec", tag = "41")]
    handoff_meta: Vec<u8>,
    #[prost(uint32, optional, tag = "42")]
    pub(super) host_pid: Option<u32>,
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
    pub(super) host_id: Uuid,
    pub(super) pid: Option<u32>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) host_pid: Option<u32>,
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
        Self::connect_at(root, id, id, starting)
    }

    pub(super) fn connect_at(
        root: &Path,
        host_id: Uuid,
        terminal_id: Uuid,
        starting: bool,
    ) -> Result<Self> {
        let directory = directory(root, host_id);
        let connection = native::ClientConnection::connect(directory.clone(), starting)?;
        let mut client = Self {
            connection,
            host_id,
            pid: None,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            host_pid: None,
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
            bytes: terminal_id.as_bytes().to_vec(),
            version: VERSION,
            ..Default::default()
        })?;
        ensure!(
            response.version == VERSION && !response.rejected,
            "incompatible terminal host"
        );
        client.pid = response.pid;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            client.host_pid = response.host_pid;
        }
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

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn supports_live_migrate(&self) -> bool {
        self.host_capabilities
            .iter()
            .any(|cap| cap == LIVE_MIGRATE_CAPABILITY)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn migrate_to(&mut self, config: &HostConfig, terminal_id: Uuid) -> Result<Self> {
        use std::io::Write as _;
        use std::os::fd::AsRawFd as _;
        use std::os::unix::net::UnixStream;
        use std::os::unix::process::CommandExt as _;

        let mut token = Vec::with_capacity(32);
        token.extend_from_slice(Uuid::new_v4().as_bytes());
        token.extend_from_slice(Uuid::new_v4().as_bytes());

        let export = self.call(Request {
            operation: Operation::ExportHandoff as i32,
            bytes: token.clone(),
            ..Default::default()
        })?;
        ensure!(
            !export.rejected && !export.handoff_meta.is_empty(),
            "terminal host could not export handoff state"
        );

        let old_dir = directory(&config.root, self.host_id);
        let new_host_id = Uuid::new_v4();
        let new_dir = directory(&config.root, new_host_id);
        let mut child: Option<std::process::Child> = None;

        let migrated = (|| -> Result<Self> {
            let mut migrate_stream = UnixStream::connect(old_dir.join(MIGRATE_SOCKET))
                .context("connecting to terminal host migration socket")?;
            scm_rights::set_stream_timeout(&migrate_stream, COMMAND_TIMEOUT)?;
            migrate_stream.write_all(&token)?;
            migrate_stream.flush()?;
            let (status, fds) = scm_rights::recv_message_with_fds(&migrate_stream)?;
            ensure!(status == b"OK", "terminal host rejected migration transfer");
            ensure!(
                fds.len() >= 2,
                "terminal host returned too few handoff descriptors"
            );

            let (mut daemon_sock, host_sock) = UnixStream::pair()?;
            scm_rights::set_stream_timeout(&daemon_sock, COMMAND_TIMEOUT)?;
            scm_rights::set_stream_timeout(&host_sock, COMMAND_TIMEOUT)?;
            let host_fd = host_sock.as_raw_fd();

            let mut helper = Command::new(&config.executable);
            helper
                .arg(ADOPT_COMMAND)
                .arg(&new_dir)
                .arg(terminal_id.to_string())
                .arg(host_fd.to_string())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            unsafe {
                helper.pre_exec(move || {
                    if nix::libc::setsid() == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    scm_rights::clear_cloexec(std::os::fd::BorrowedFd::borrow_raw(host_fd))
                        .map_err(std::io::Error::other)?;
                    Ok(())
                });
            }
            let spawned = helper.spawn().context("spawning adopted terminal host")?;
            child = Some(spawned);
            drop(host_sock);

            let raw_fds: Vec<_> = fds.iter().map(|fd| fd.as_raw_fd()).collect();
            scm_rights::send_message_with_fds(&daemon_sock, &export.handoff_meta, &raw_fds)?;
            drop(fds);

            let mut ready = [0u8; 5];
            std::io::Read::read_exact(&mut daemon_sock, &mut ready)
                .context("waiting for adopted terminal host readiness")?;
            ensure!(&ready == b"READY", "adopted terminal host failed readiness");

            Self::connect_at(&config.root, new_host_id, terminal_id, true)
        })();

        match migrated {
            Ok(new_client) => {
                if let Some(mut spawned) = child {
                    std::thread::spawn(move || {
                        let _ = spawned.wait();
                    });
                }
                let _ = self.command(Operation::CommitMigrate, Vec::new());
                let _ = std::fs::remove_dir_all(&old_dir);
                Ok(new_client)
            }
            Err(error) => {
                if let Some(mut spawned) = child {
                    let _ = spawned.kill();
                    let _ = spawned.wait();
                }
                let _ = std::fs::remove_dir_all(&new_dir);
                let _ = self.command(Operation::AbortMigrate, Vec::new());
                Err(error)
            }
        }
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
        fence: bool,
    ) -> Result<()> {
        let response = self.call(Request {
            operation: Operation::Resize as i32,
            rows: viewport.rows.get().into(),
            cols: viewport.cols.get().into(),
            cell_width_px,
            cell_height_px,
            fence,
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
pub fn run_adopt_helper(mut args: impl Iterator<Item = OsString>) -> Result<()> {
    use std::io::Write as _;
    use std::os::fd::FromRawFd as _;
    use std::os::unix::net::UnixStream;

    let path = PathBuf::from(args.next().context("missing terminal host directory")?);
    let id: Uuid = numeric_arg(&mut args)?;
    let bootstrap_fd: i32 = numeric_arg(&mut args)?;
    let mut bootstrap = unsafe { UnixStream::from_raw_fd(bootstrap_fd) };
    scm_rights::set_stream_timeout(&bootstrap, COMMAND_TIMEOUT)?;
    let (meta_bytes, mut fds) = scm_rights::recv_message_with_fds(&bootstrap)?;
    ensure!(fds.len() >= 2, "missing adopted handoff descriptors");

    let pty_fd = fds.remove(0);
    let snap_fd = fds.remove(0);
    #[cfg(target_os = "linux")]
    let pidfd = (!fds.is_empty()).then(|| fds.remove(0));

    let (handoff, child_pid, child_birth, _has_pidfd, _snapshot_len) =
        wire_to_handoff(&meta_bytes)?;
    let snap_file = std::fs::File::from(snap_fd);
    let screen = corvid_vt::TerminalScreen::from_handoff(snap_file, handoff)?;
    let pty = super::TerminalPty::adopt(
        pty_fd,
        child_pid,
        child_birth,
        #[cfg(target_os = "linux")]
        pidfd,
    )?;
    let session = TerminalSession::from_adopted(pty, screen);

    let (retain, commit_exit, result) = compio::runtime::Runtime::new()?.block_on(async {
        let mut retain = false;
        let mut commit_exit = false;
        let result: Result<()> = async {
            let runtime = RuntimeDir::create(&path)?;
            let instance = runtime.lock_instance()?;
            let listener = crate::platform::bind(&instance, SocketRole::TerminalHost).await?;
            bootstrap.write_all(b"READY")?;
            bootstrap.flush()?;
            drop(bootstrap);
            let mut host = Host::from_adopted(&path, id, session);
            let result = serve_unix_loop(&listener, &mut host).await;
            retain = host.retain;
            commit_exit = host.commit_exit;
            result
        }
        .await;
        (retain, commit_exit, result)
    });
    if !retain && !commit_exit {
        let _ = std::fs::remove_dir_all(&path);
    }
    result
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn serve(path: &Path, id: Uuid, command: CommandBuilder, size: Viewport) -> Result<()> {
    let (retain, commit_exit, result) = {
        let runtime = RuntimeDir::create(path)?;
        let instance = runtime.lock_instance()?;
        let listener = crate::platform::bind(&instance, SocketRole::TerminalHost).await?;
        let mut host = Host::new(path, id, command, size)?;
        let result = serve_unix_loop(&listener, &mut host).await;
        (host.retain, host.commit_exit, result)
    };
    if !retain && !commit_exit {
        let _ = std::fs::remove_dir_all(path);
    }
    result
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn serve_unix_loop(listener: &crate::platform::Listener<'_>, host: &mut Host) -> Result<()> {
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
    let (retain, commit_exit, result) = {
        let runtime = StateDirectory::create_all(path)?;
        let _instance = runtime.lock_instance()?;
        let listener = crate::platform::Listener::bind(&runtime, DaemonPipe::TerminalHost)?;
        let mut host = Host::new(path, id, command, size)?;
        let result = loop {
            let stream = match host.wait(listener.accept()).await {
                Ok(stream) => stream,
                Err(error) => break Err(error),
            };
            match host.attached(stream).await {
                Ok(true) => {}
                Ok(false) => break Ok(()),
                Err(_) if host.retain => {}
                Err(error) => break Err(error),
            }
        };
        (host.retain, host.commit_exit, result)
    };
    if !retain && !commit_exit {
        let _ = std::fs::remove_dir_all(path);
    }
    result
}

struct Host {
    id: Uuid,
    #[cfg_attr(windows, allow(dead_code))]
    host_dir: PathBuf,
    session: TerminalSession,
    previous: Option<ScreenSnapshot>,
    exit: Option<ExitStatus>,
    failure: Option<WriteFailure>,
    changed: bool,
    retain: bool,
    migrating: bool,
    commit_exit: bool,
    deadline: Instant,
}

impl Host {
    fn new(host_dir: &Path, id: Uuid, command: CommandBuilder, size: Viewport) -> Result<Self> {
        Ok(Self {
            id,
            host_dir: host_dir.to_path_buf(),
            session: TerminalSession::start(command, size)?,
            previous: None,
            exit: None,
            failure: None,
            changed: true,
            retain: false,
            migrating: false,
            commit_exit: false,
            deadline: Instant::now() + COMMAND_TIMEOUT,
        })
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn from_adopted(host_dir: &Path, id: Uuid, session: TerminalSession) -> Self {
        Self {
            id,
            host_dir: host_dir.to_path_buf(),
            session,
            previous: None,
            exit: None,
            failure: None,
            changed: true,
            retain: false,
            migrating: false,
            commit_exit: false,
            deadline: Instant::now() + COMMAND_TIMEOUT,
        }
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
            response.host_pid = Some(std::process::id());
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
            let should_exit = self.commit_exit;
            if !matches!(
                host_timeout(COMMAND_TIMEOUT, send_host_message(&mut stream, response)).await,
                Ok(Ok(()))
            ) || should_exit
            {
                break;
            }
        }
        if self.commit_exit {
            return Ok(false);
        }
        self.session.screen.configure_clipboard(false, true);
        if self.retain {
            self.session.fence_input()?;
        }
        Ok(self.retain)
    }

    fn advance(&mut self) -> Result<()> {
        if self.migrating {
            return Ok(());
        }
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
                if request.fence {
                    self.session.complete_input_write()?;
                }
                self.session.resize_with_cell_size(
                    viewport(request.cols, request.rows)?,
                    request.cell_width_px,
                    request.cell_height_px,
                )?;
                if request.fence {
                    self.session.input.fence();
                }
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
            Operation::ExportHandoff => {
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                {
                    response.handoff_meta = self.export_handoff(&request.bytes)?;
                }
                #[cfg(windows)]
                bail!("live terminal host migration is unsupported on Windows");
            }
            Operation::CommitMigrate => {
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                {
                    self.session.pty_mut().disarm_for_handoff();
                    self.retain = false;
                    self.commit_exit = true;
                }
                #[cfg(windows)]
                bail!("live terminal host migration is unsupported on Windows");
            }
            Operation::AbortMigrate => {
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                {
                    let _ = std::fs::remove_file(self.host_dir.join(MIGRATE_SOCKET));
                    self.migrating = false;
                }
            }
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn export_handoff(&mut self, token: &[u8]) -> Result<Vec<u8>> {
        self.migrating = true;
        match self.export_handoff_inner(token) {
            Ok(meta) => Ok(meta),
            Err(error) => {
                let _ = std::fs::remove_file(self.host_dir.join(MIGRATE_SOCKET));
                self.migrating = false;
                Err(error)
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn export_handoff_inner(&mut self, token: &[u8]) -> Result<Vec<u8>> {
        use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
        use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
        use std::os::fd::AsRawFd as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        use std::os::unix::net::UnixListener;

        ensure!(self.exit.is_none(), "terminal already exited");
        ensure!(!self.session.input.paste_pending(), "paste is pending");
        ensure!(token.len() == 32, "invalid migration token");

        self.session.fence_input()?;

        let snap_path = self
            .host_dir
            .join(format!(".handoff-snap-{}", Uuid::new_v4().simple()));
        let mut snap_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&snap_path)?;
        let _ = std::fs::remove_file(&snap_path);

        let mut writer = LimitWriter {
            inner: &mut snap_file,
            written: 0,
            limit: MAX_SNAPSHOT_BYTES,
        };
        let handoff = self.session.screen.export_handoff(&mut writer)?;
        let snapshot_len = writer.written;
        snap_file.flush()?;
        snap_file.seek(SeekFrom::Start(0))?;

        let pty_fd = self.session.pty().clone_master_fd()?;
        let (child_pid, child_birth) = self
            .session
            .pty()
            .child_identity()
            .context("missing terminal child identity")?;
        #[cfg(target_os = "linux")]
        let pidfd = self.session.pty().open_pidfd();
        #[cfg(target_os = "linux")]
        let has_pidfd = pidfd.is_some();
        #[cfg(not(target_os = "linux"))]
        let has_pidfd = false;

        let meta = handoff_to_wire(&handoff, child_pid, child_birth, has_pidfd, snapshot_len);

        let socket_path = self.host_dir.join(MIGRATE_SOCKET);
        let _ = std::fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path)?;
        let expected_token = token.to_vec();
        let cleanup_path = socket_path.clone();

        std::thread::spawn(move || {
            use std::os::fd::AsFd as _;
            let mut fds = [PollFd::new(listener.as_fd(), PollFlags::POLLIN)];
            let timeout = PollTimeout::try_from(COMMAND_TIMEOUT).unwrap_or(PollTimeout::MAX);
            if poll(&mut fds, timeout).ok().is_some_and(|n| n > 0)
                && let Ok((mut stream, _)) = listener.accept()
            {
                let _ = scm_rights::set_stream_timeout(&stream, COMMAND_TIMEOUT);
                let mut got = vec![0u8; expected_token.len()];
                if stream.read_exact(&mut got).is_ok() && got == expected_token {
                    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
                    let mut raw_fds = vec![pty_fd.as_raw_fd(), snap_file.as_raw_fd()];
                    #[cfg(target_os = "linux")]
                    if let Some(pidfd) = &pidfd {
                        raw_fds.push(pidfd.as_raw_fd());
                    }
                    let _ = scm_rights::send_message_with_fds(&stream, b"OK", &raw_fds);
                }
            }
            let _ = std::fs::remove_file(&cleanup_path);
        });

        Ok(meta)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct LimitWriter<'a, W> {
    inner: &'a mut W,
    written: u64,
    limit: u64,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl<W: std::io::Write> std::io::Write for LimitWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let next = self
            .written
            .checked_add(buf.len() as u64)
            .ok_or_else(|| std::io::Error::other("snapshot size overflow"))?;
        if next > self.limit {
            return Err(std::io::Error::other(
                "terminal snapshot exceeds size limit",
            ));
        }
        let n = self.inner.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Clone, Message)]
struct TerminalHandoffWire {
    #[prost(uint32, tag = "1")]
    cols: u32,
    #[prost(uint32, tag = "2")]
    rows: u32,
    #[prost(uint32, tag = "3")]
    cell_width_px: u32,
    #[prost(uint32, tag = "4")]
    cell_height_px: u32,
    #[prost(bool, tag = "5")]
    kitty_enabled: bool,
    #[prost(bool, tag = "6")]
    kitty_allow_file_transfer: bool,
    #[prost(bool, optional, tag = "7")]
    current_dark_mode: Option<bool>,
    #[prost(string, tag = "8")]
    title: String,
    #[prost(message, optional, tag = "9")]
    reported_directory: Option<corvid_protocol::wire::ReportedDirectory>,
    #[prost(bool, optional, tag = "10")]
    prompt_phase: Option<bool>,
    #[prost(message, optional, tag = "11")]
    program_status: Option<corvid_protocol::wire::ProgramStatus>,
    #[prost(message, optional, tag = "12")]
    execution_context: Option<corvid_protocol::wire::ExecutionContext>,
    #[prost(message, optional, tag = "13")]
    base_colors: Option<corvid_protocol::wire::TerminalColors>,
    #[prost(message, optional, tag = "14")]
    effective_colors: Option<corvid_protocol::wire::TerminalColors>,
    #[prost(
        enumeration = "corvid_protocol::wire::PointerShape",
        optional,
        tag = "15"
    )]
    pointer_shape: Option<i32>,
    #[prost(message, repeated, tag = "16")]
    user_vars: Vec<corvid_protocol::wire::UserVar>,
    #[prost(string, repeated, tag = "17")]
    dnd_accept_mimes: Vec<String>,
    #[prost(uint32, tag = "18")]
    child_pid: u32,
    #[prost(uint64, optional, tag = "19")]
    child_birth: Option<u64>,
    #[prost(bool, tag = "20")]
    has_pidfd: bool,
    #[prost(uint64, tag = "21")]
    snapshot_len: u64,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn handoff_to_wire(
    handoff: &corvid_vt::TerminalHandoff,
    child_pid: u32,
    child_birth: Option<u64>,
    has_pidfd: bool,
    snapshot_len: u64,
) -> Vec<u8> {
    TerminalHandoffWire {
        cols: handoff.engine.viewport.cols.get().into(),
        rows: handoff.engine.viewport.rows.get().into(),
        cell_width_px: handoff.engine.cell_width_px,
        cell_height_px: handoff.engine.cell_height_px,
        kitty_enabled: handoff.engine.kitty_graphics_policy.enabled,
        kitty_allow_file_transfer: handoff.engine.kitty_graphics_policy.allow_file_transfer,
        current_dark_mode: handoff.engine.current_dark_mode,
        title: handoff.engine.title.clone(),
        reported_directory: handoff.engine.reported_directory.clone(),
        prompt_phase: handoff.engine.prompt_phase,
        program_status: handoff.sidecar.program_status.clone(),
        execution_context: handoff.sidecar.execution_context.clone(),
        base_colors: handoff.sidecar.base_colors.clone(),
        effective_colors: handoff.sidecar.effective_colors.clone(),
        pointer_shape: handoff.sidecar.pointer_shape.map(Into::into),
        user_vars: handoff.sidecar.user_vars.clone(),
        dnd_accept_mimes: handoff.sidecar.dnd_accept_mimes.clone(),
        child_pid,
        child_birth,
        has_pidfd,
        snapshot_len,
    }
    .encode_to_vec()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn wire_to_handoff(
    bytes: &[u8],
) -> Result<(corvid_vt::TerminalHandoff, u32, Option<u64>, bool, u64)> {
    let wire = TerminalHandoffWire::decode(bytes)?;
    let size = viewport(wire.cols, wire.rows)?;
    let pointer_shape = wire
        .pointer_shape
        .and_then(|raw| corvid_protocol::wire::PointerShape::try_from(raw).ok());
    let handoff = corvid_vt::TerminalHandoff {
        engine: corvid_vt::GhosttyHandoffMeta {
            viewport: size,
            cell_width_px: wire.cell_width_px,
            cell_height_px: wire.cell_height_px,
            kitty_graphics_policy: corvid_vt::KittyGraphicsPolicy {
                enabled: wire.kitty_enabled,
                allow_file_transfer: wire.kitty_allow_file_transfer,
            },
            current_dark_mode: wire.current_dark_mode,
            title: wire.title,
            reported_directory: wire.reported_directory,
            prompt_phase: wire.prompt_phase,
        },
        sidecar: corvid_vt::NormalizerHandoff {
            program_status: wire.program_status,
            execution_context: wire.execution_context,
            base_colors: wire.base_colors,
            effective_colors: wire.effective_colors,
            pointer_shape,
            user_vars: wire.user_vars,
            dnd_accept_mimes: wire.dnd_accept_mimes,
        },
    };
    Ok((
        handoff,
        wire.child_pid,
        wire.child_birth,
        wire.has_pidfd,
        wire.snapshot_len,
    ))
}

fn host_capabilities() -> Vec<String> {
    #[allow(unused_mut)]
    let mut caps = vec![corvid_protocol::KITTY_GRAPHICS_CAPABILITY.to_owned()];
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    caps.push(LIVE_MIGRATE_CAPABILITY.to_owned());
    caps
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

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn scm_rights_round_trips_payload_and_file_descriptors() {
        use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
        use std::os::fd::AsRawFd as _;
        use std::os::unix::net::UnixStream;

        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("payload.bin");
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&file_path)
            .unwrap();
        file.write_all(b"snapshot-bytes").unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();

        let (tx, rx) = UnixStream::pair().unwrap();
        scm_rights::set_stream_timeout(&tx, COMMAND_TIMEOUT).unwrap();
        scm_rights::set_stream_timeout(&rx, COMMAND_TIMEOUT).unwrap();

        let raw_fds = [file.as_raw_fd()];
        scm_rights::send_message_with_fds(&tx, b"HELLO", &raw_fds).unwrap();
        drop(file);
        drop(tx);

        let (payload, mut fds) = scm_rights::recv_message_with_fds(&rx).unwrap();
        assert_eq!(payload, b"HELLO");
        assert_eq!(fds.len(), 1);
        let mut received_file = std::fs::File::from(fds.remove(0));
        let mut contents = Vec::new();
        received_file.read_to_end(&mut contents).unwrap();
        assert_eq!(contents, b"snapshot-bytes");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn host_export_handoff_adopt_abort_and_chain_migration() {
        use std::io::Write as _;
        use std::os::unix::net::UnixStream;

        let dir = tempfile::tempdir().unwrap();
        let host_dir = dir.path().join("host-1");
        std::fs::create_dir_all(&host_dir).unwrap();
        let id = Uuid::new_v4();
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.args(["-c", "echo BEFORE; exec sleep 30"]);
        let size = Viewport::new(40, 10).unwrap();

        let mut host = Host::new(&host_dir, id, cmd, size).unwrap();
        host.session
            .screen
            .set_kitty_graphics_policy(corvid_vt::KittyGraphicsPolicy::local())
            .unwrap();
        host.session.resize_with_cell_size(size, 8, 16).unwrap();
        host.session
            .screen
            .process(b"\x1b_Gi=9,a=T,f=32,s=1,v=1,c=1,r=1;/wAA/w==\x1b\\")
            .unwrap();

        // Wait for "BEFORE" from the child PTY.
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            host.advance().unwrap();
            if host
                .session
                .screen
                .snapshot()
                .unwrap()
                .contents()
                .contains("BEFORE")
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            host.session
                .screen
                .snapshot()
                .unwrap()
                .contents()
                .contains("BEFORE")
        );

        // First test AbortMigrate rollback: export then abort, verify host resumes.
        let token = vec![7u8; 32];
        let _ = host.export_handoff(&token).unwrap();
        assert!(host.migrating);
        assert!(host_dir.join(MIGRATE_SOCKET).exists());
        let abort_resp = host.handle(Request {
            operation: Operation::AbortMigrate as i32,
            ..Default::default()
        });
        assert!(!abort_resp.rejected);
        assert!(!host.migrating);
        assert!(!host_dir.join(MIGRATE_SOCKET).exists());

        // Now perform full ExportHandoff -> SCM_RIGHTS transfer -> Adopt -> CommitMigrate.
        let meta_bytes = host.export_handoff(&token).unwrap();
        let mut stream = UnixStream::connect(host_dir.join(MIGRATE_SOCKET)).unwrap();
        scm_rights::set_stream_timeout(&stream, COMMAND_TIMEOUT).unwrap();
        stream.write_all(&token).unwrap();
        stream.flush().unwrap();
        let (status, mut fds) = scm_rights::recv_message_with_fds(&stream).unwrap();
        assert_eq!(status, b"OK");
        assert!(fds.len() >= 2);

        let pty_fd = fds.remove(0);
        let snap_fd = fds.remove(0);
        #[cfg(target_os = "linux")]
        let pidfd = (!fds.is_empty()).then(|| fds.remove(0));

        let (handoff, child_pid, child_birth, _has_pidfd, _snapshot_len) =
            wire_to_handoff(&meta_bytes).unwrap();
        let screen =
            corvid_vt::TerminalScreen::from_handoff(std::fs::File::from(snap_fd), handoff).unwrap();
        let pty = super::super::TerminalPty::adopt(
            pty_fd,
            child_pid,
            child_birth,
            #[cfg(target_os = "linux")]
            pidfd,
        )
        .unwrap();
        let adopted_session = TerminalSession::from_adopted(pty, screen);

        let commit_resp = host.handle(Request {
            operation: Operation::CommitMigrate as i32,
            ..Default::default()
        });
        assert!(!commit_resp.rejected);
        assert!(host.commit_exit);
        drop(host);

        // Child must still be alive after old Host dropped!
        let host_dir2 = dir.path().join("host-2");
        std::fs::create_dir_all(&host_dir2).unwrap();
        let mut host2 = Host::from_adopted(&host_dir2, id, adopted_session);
        assert!(
            host2
                .session
                .screen
                .snapshot()
                .unwrap()
                .contents()
                .contains("BEFORE")
        );
        assert_eq!(host2.session.screen.image_placements().unwrap().len(), 1);
        assert!(host2.session.try_wait().unwrap().is_none());

        // Chain a second migration from the already-adopted host2.
        let meta_bytes2 = host2.export_handoff(&token).unwrap();
        let mut stream2 = UnixStream::connect(host_dir2.join(MIGRATE_SOCKET)).unwrap();
        scm_rights::set_stream_timeout(&stream2, COMMAND_TIMEOUT).unwrap();
        stream2.write_all(&token).unwrap();
        stream2.flush().unwrap();
        let (status2, mut fds2) = scm_rights::recv_message_with_fds(&stream2).unwrap();
        assert_eq!(status2, b"OK");
        let pty_fd2 = fds2.remove(0);
        let snap_fd2 = fds2.remove(0);
        #[cfg(target_os = "linux")]
        let pidfd2 = (!fds2.is_empty()).then(|| fds2.remove(0));

        let (handoff2, child_pid2, child_birth2, _, _) = wire_to_handoff(&meta_bytes2).unwrap();
        assert_eq!(child_pid2, child_pid);
        let screen2 =
            corvid_vt::TerminalScreen::from_handoff(std::fs::File::from(snap_fd2), handoff2)
                .unwrap();
        let mut pty2 = super::super::TerminalPty::adopt(
            pty_fd2,
            child_pid2,
            child_birth2,
            #[cfg(target_os = "linux")]
            pidfd2,
        )
        .unwrap();
        let _ = host2.handle(Request {
            operation: Operation::CommitMigrate as i32,
            ..Default::default()
        });
        drop(host2);

        assert!(screen2.snapshot().unwrap().contents().contains("BEFORE"));
        assert!(pty2.stop().is_some());
    }
}
