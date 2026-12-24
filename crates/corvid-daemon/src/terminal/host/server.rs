use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use compio::time::{interval, timeout as host_timeout, timeout_at as host_timeout_at};
use corvid_core::Viewport;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use corvid_protocol::unix::{RuntimeDir, SocketRole};
#[cfg(windows)]
use corvid_protocol::windows::{DaemonPipe, StateDirectory};
use corvid_protocol::{COMMAND_TIMEOUT, RENDER_LIMIT};
use portable_pty::{CommandBuilder, ExitStatus};
use prost::Message;
use uuid::Uuid;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::scm_rights;
use super::wire::{
    Operation, ProgramResumeEventWire, ProgramStatusTransition, Request, Response,
    host_capabilities, read_message, viewport, write_message,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::wire::{handoff_to_wire, wire_to_handoff};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::{MAX_SNAPSHOT_BYTES, MIGRATE_SOCKET};
use super::{TICK, VERSION};
use crate::terminal::session::{ReadState, TerminalSession};
use corvid_vt::input::{Kind, WriteFailure};

/// Removes `<runtime>/p-<id>` on drop unless disarmed (retained or migrated).
/// Must be declared BEFORE `runtime` / `instance` locks so lockfiles close first.
struct HostDirGuard<'a> {
    path: &'a Path,
    armed: bool,
}

impl<'a> HostDirGuard<'a> {
    fn new(path: &'a Path) -> Self {
        Self { path, armed: false }
    }

    fn arm(&mut self) {
        self.armed = true;
    }

    fn set_armed(&mut self, armed: bool) {
        self.armed = armed;
    }
}

impl Drop for HostDirGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_dir_all(self.path);
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct MigratingGuard<'a> {
    host_dir: &'a Path,
    armed: bool,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl<'a> MigratingGuard<'a> {
    fn new(host_dir: &'a Path) -> Self {
        Self {
            host_dir,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for MigratingGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(self.host_dir.join(MIGRATE_SOCKET));
        }
    }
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
    let cold_seed = load_cold_seed_from_env(&path);
    compio::runtime::Runtime::new()?.block_on(serve(&path, id, command, size, cold_seed))
}

fn load_cold_seed_from_env(
    host_dir: &Path,
) -> Option<crate::sync::cold_snapshots::ColdSnapshotSeed> {
    let name = std::env::var(super::COLD_SEED_ENV).ok()?;
    let root = host_dir.parent()?;
    let allow_kitty = std::env::var(super::COLD_SEED_KITTY_ENV)
        .ok()
        .is_some_and(|val| val == "1");
    let max_uncompressed_bytes = std::env::var(super::COLD_SEED_MAX_BYTES_ENV)
        .ok()
        .and_then(|val| val.parse::<u64>().ok())
        .unwrap_or(16 * 1024 * 1024)
        .min(48 * 1024 * 1024);
    let banner_label = std::env::var(super::COLD_SEED_BANNER_ENV)
        .ok()
        .map(|val| corvid_core::layout::clean_title(&val))
        .unwrap_or_default();

    let dir = crate::runtime::platform::StateDirectory::open(root).ok()?;
    let max_compressed = crate::sync::cold_snapshots::max_compressed_bytes(allow_kitty);
    let payload = dir.read_private_file(&name, max_compressed).ok().flatten();
    let _ = dir.remove_private_file(&name);
    let gzip_payload = payload?;
    let kitty_policy = if allow_kitty {
        corvid_vt::KittyGraphicsPolicy::remote()
    } else {
        corvid_vt::KittyGraphicsPolicy::disabled()
    };
    Some(crate::sync::cold_snapshots::ColdSnapshotSeed {
        gzip_payload,
        max_uncompressed_bytes,
        kitty_policy,
        banner_label,
        viewport: None,
    })
}

fn numeric_arg<T: std::str::FromStr>(args: &mut impl Iterator<Item = OsString>) -> Result<T> {
    args.next()
        .and_then(|arg| arg.to_str()?.parse().ok())
        .context("invalid terminal host argument")
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn run_adopt_helper(mut args: impl Iterator<Item = OsString>) -> Result<()> {
    use std::io::{Read as _, Write as _};
    use std::os::fd::{BorrowedFd, FromRawFd as _};
    use std::os::unix::net::UnixStream;

    let path = PathBuf::from(args.next().context("missing terminal host directory")?);
    let id: Uuid = numeric_arg(&mut args)?;
    let bootstrap_fd: i32 = numeric_arg(&mut args)?;
    ensure!(bootstrap_fd > 2, "invalid bootstrap descriptor");
    let stat = nix::sys::stat::fstat(unsafe { BorrowedFd::borrow_raw(bootstrap_fd) })
        .context("inspecting bootstrap descriptor")?;
    ensure!(
        nix::sys::stat::SFlag::from_bits_truncate(stat.st_mode)
            .contains(nix::sys::stat::SFlag::S_IFSOCK),
        "bootstrap descriptor is not a socket"
    );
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
    let screen =
        corvid_vt::TerminalScreen::from_handoff(snap_file.take(MAX_SNAPSHOT_BYTES), handoff)?;
    let pty = super::super::TerminalPty::adopt(
        pty_fd,
        child_pid,
        child_birth,
        #[cfg(target_os = "linux")]
        pidfd,
    )?;
    let session = TerminalSession::from_adopted(pty, screen);

    let mut dir_guard = HostDirGuard::new(&path);
    compio::runtime::Runtime::new()?.block_on(async {
        let runtime = RuntimeDir::create(&path)?;
        let instance = runtime.lock_instance()?;
        dir_guard.arm();
        let listener = crate::runtime::platform::bind(&instance, SocketRole::TerminalHost).await?;
        bootstrap.write_all(b"READY")?;
        bootstrap.flush()?;
        drop(bootstrap);
        let mut host = Host::from_adopted(&path, id, session);
        let result = serve_unix_loop(&listener, &mut host).await;
        dir_guard.set_armed(!host.retain && !host.commit_exit);
        result
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn serve(
    path: &Path,
    id: Uuid,
    command: CommandBuilder,
    size: Viewport,
    cold_seed: Option<crate::sync::cold_snapshots::ColdSnapshotSeed>,
) -> Result<()> {
    let mut dir_guard = HostDirGuard::new(path);
    let runtime = RuntimeDir::create(path)?;
    let instance = runtime.lock_instance()?;
    dir_guard.arm();
    let listener = crate::runtime::platform::bind(&instance, SocketRole::TerminalHost).await?;
    let mut host = Host::new(path, id, command, size, cold_seed)?;
    let result = serve_unix_loop(&listener, &mut host).await;
    dir_guard.set_armed(!host.retain && !host.commit_exit);
    result
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn serve_unix_loop(
    listener: &crate::runtime::platform::Listener<'_>,
    host: &mut Host,
) -> Result<()> {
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
async fn serve(
    path: &Path,
    id: Uuid,
    command: CommandBuilder,
    size: Viewport,
    cold_seed: Option<crate::sync::cold_snapshots::ColdSnapshotSeed>,
) -> Result<()> {
    let mut dir_guard = HostDirGuard::new(path);
    let runtime = StateDirectory::create_all(path)?;
    let _instance = runtime.lock_instance()?;
    dir_guard.arm();
    let listener = crate::runtime::platform::Listener::bind(&runtime, DaemonPipe::TerminalHost)?;
    let mut host = Host::new(path, id, command, size, cold_seed)?;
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
    dir_guard.set_armed(!host.retain && !host.commit_exit);
    result
}

struct Host {
    id: Uuid,
    #[cfg_attr(windows, allow(dead_code))]
    host_dir: PathBuf,
    session: TerminalSession,
    previous: Option<super::super::screen::ScreenSnapshot>,
    exit: Option<ExitStatus>,
    failure: Option<WriteFailure>,
    changed: bool,
    retain: bool,
    migrating: bool,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    migrate_generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    migrate_abort: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    commit_exit: bool,
    deadline: Instant,
}

impl Host {
    fn new(
        host_dir: &Path,
        id: Uuid,
        command: CommandBuilder,
        size: Viewport,
        cold_seed: Option<crate::sync::cold_snapshots::ColdSnapshotSeed>,
    ) -> Result<Self> {
        Ok(Self {
            id,
            host_dir: host_dir.to_path_buf(),
            session: TerminalSession::start_with_cold_snapshot(command, size, cold_seed)?,
            previous: None,
            exit: None,
            failure: None,
            changed: true,
            retain: false,
            migrating: false,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            migrate_generation: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            migrate_abort: None,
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
            migrate_generation: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            migrate_abort: None,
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

    async fn attached(&mut self, mut stream: crate::runtime::platform::Stream) -> Result<bool> {
        let greeting: Request = host_timeout(COMMAND_TIMEOUT, read_message(&mut stream)).await??;
        if !(greeting.operation == Operation::Hello as i32
            && greeting.version == VERSION
            && greeting.bytes == self.id.as_bytes())
        {
            let rejection = Response {
                rejected: true,
                version: VERSION,
                ..Default::default()
            };
            host_timeout(COMMAND_TIMEOUT, write_message(&mut stream, rejection)).await??;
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
        host_timeout(COMMAND_TIMEOUT, write_message(&mut stream, response)).await??;
        let mut interval = interval(TICK);
        loop {
            let request = {
                let read = read_message(&mut stream);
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
                host_timeout(COMMAND_TIMEOUT, write_message(&mut stream, response)).await,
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
            let mut minimal = self.response();
            minimal.rejected = true;
            minimal.paste_pending = self.session.input.paste_pending();
            response = minimal;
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
                        corvid_vt::VtEvent::ProgramResume(resume) => {
                            response
                                .program_resume_events
                                .push(ProgramResumeEventWire::from_vt(resume));
                        }
                    }
                }
                response.dnd_requests = self.session.screen.take_dnd_requests();
                response.program_status = self.session.screen.program_status();
                response.reported_directory = self.session.screen.reported_directory();
                response.execution_context = self.session.screen.execution_context();
                response.user_vars = self.session.screen.user_vars();
                if self.session.screen.is_render_held(Instant::now()) {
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
                let fence_input = self.exit.is_none() && request.fence;
                if fence_input {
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
            Operation::Keys => {
                if self.exit.is_none() {
                    ensure!(
                        self.session.input.user(request.bytes),
                        "terminal input queue is full"
                    );
                }
            }
            Operation::Paste => {
                if self.exit.is_none() {
                    ensure!(
                        self.session
                            .input
                            .paste(request.bytes, self.session.screen.bracketed_paste()),
                        "terminal paste queue is full"
                    );
                }
            }
            Operation::Fence => self.session.fence_input()?,
            Operation::Preview => {
                let size = self.session.screen.viewport();
                response.cols = size.cols.get().into();
                response.rows = size.rows.get().into();
                let snapshot = self.session.screen.snapshot()?;
                response.wrapped_rows = snapshot.wrapped_rows();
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
                let snapshot = self.session.screen.snapshot()?;
                response.wrapped_rows = snapshot.wrapped_rows();
                self.previous = Some(snapshot);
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
                self.session.set_colors(colors)?;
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
                    if let Some(abort) = self.migrate_abort.take() {
                        abort.store(true, std::sync::atomic::Ordering::Release);
                    }
                    self.migrate_generation
                        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    let _ = std::fs::remove_file(self.host_dir.join(MIGRATE_SOCKET));
                    self.migrating = false;
                }
            }
            Operation::ExportColdSnapshot => {
                let exported = crate::sync::cold_snapshots::compress_cold_snapshot(
                    &self.session.screen,
                    request.include_kitty_images,
                    request.max_snapshot_bytes,
                )?;
                let dir = crate::runtime::platform::StateDirectory::open(&self.host_dir)?;
                dir.replace_private_file(super::COLD_EXPORT_FILE, &exported.gzip_payload)?;
                response.cols = exported.cols.into();
                response.rows = exported.rows.into();
                response.snapshot_uncompressed_bytes = exported.uncompressed_bytes;
                response.snapshot_includes_kitty = exported.includes_kitty_images;
            }
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn export_handoff(&mut self, token: &[u8]) -> Result<Vec<u8>> {
        self.migrating = true;
        let host_dir = self.host_dir.clone();
        let mut guard = MigratingGuard::new(&host_dir);
        match self.export_handoff_inner(token) {
            Ok(meta) => {
                guard.disarm();
                Ok(meta)
            }
            Err(error) => {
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

        if let Some(prev_abort) = self.migrate_abort.take() {
            prev_abort.store(true, std::sync::atomic::Ordering::Release);
        }
        let my_gen = self
            .migrate_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            + 1;
        let abort = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.migrate_abort = Some(std::sync::Arc::clone(&abort));
        let gen_counter = std::sync::Arc::clone(&self.migrate_generation);

        let socket_path = self.host_dir.join(MIGRATE_SOCKET);
        let _ = std::fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path)?;
        let expected_token = token.to_vec();
        let cleanup_path = socket_path.clone();

        std::thread::spawn(move || {
            use std::os::fd::AsFd as _;
            use std::sync::atomic::Ordering;
            let deadline = std::time::Instant::now() + COMMAND_TIMEOUT;
            let mut fds = [PollFd::new(listener.as_fd(), PollFlags::POLLIN)];
            while !abort.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
                let remaining = deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .min(std::time::Duration::from_millis(100));
                let timeout = PollTimeout::try_from(remaining).unwrap_or(PollTimeout::MAX);
                if poll(&mut fds, timeout).ok().is_some_and(|n| n > 0) {
                    if let Ok((mut stream, _)) = listener.accept() {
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
                    break;
                }
            }
            if gen_counter.load(Ordering::Acquire) == my_gen {
                let _ = std::fs::remove_file(&cleanup_path);
            }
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

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use std::time::Duration;

    use super::*;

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

        let mut host = Host::new(&host_dir, id, cmd, size, None).unwrap();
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
        let pty = super::super::super::TerminalPty::adopt(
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
        let mut pty2 = super::super::super::TerminalPty::adopt(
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

    #[cfg(unix)]
    #[test]
    fn host_exports_and_restores_cold_snapshot() {
        let root = tempfile::tempdir_in(std::env::home_dir().unwrap()).unwrap();
        let host_dir = root.path().join("host-1");
        let dir = crate::runtime::platform::StateDirectory::create_all(&host_dir).unwrap();
        let id = Uuid::new_v4();
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.args(["-c", "echo HOST_BEFORE_REBOOT; exec sleep 10"]);
        let size = Viewport::new(80, 10).unwrap();

        let mut host = Host::new(&host_dir, id, cmd, size, None).unwrap();
        host.session
            .screen
            .set_kitty_graphics_policy(corvid_vt::KittyGraphicsPolicy::local())
            .unwrap();
        host.session.resize_with_cell_size(size, 8, 16).unwrap();
        host.session
            .screen
            .process(b"\x1b_Gi=9,a=T,f=32,s=1,v=1,c=1,r=1;/wAA/w==\x1b\\")
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            host.advance().unwrap();
            if host
                .session
                .screen
                .snapshot()
                .unwrap()
                .contents()
                .contains("HOST_BEFORE_REBOOT")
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
                .contains("HOST_BEFORE_REBOOT")
        );

        let stripped_resp = host.handle(Request {
            operation: Operation::ExportColdSnapshot as i32,
            include_kitty_images: false,
            max_snapshot_bytes: 4 * 1024 * 1024,
            ..Default::default()
        });
        assert!(!stripped_resp.rejected);
        assert!(!stripped_resp.snapshot_includes_kitty);
        let stripped_gzip = dir
            .read_private_file(super::super::COLD_EXPORT_FILE, 4 * 1024 * 1024)
            .unwrap()
            .expect("stripped cold export payload");
        let _ = dir.remove_private_file(super::super::COLD_EXPORT_FILE);

        let raw_stripped =
            crate::sync::cold_snapshots::decompress_cold_snapshot(&stripped_gzip, 16 * 1024 * 1024)
                .unwrap();
        let screen_stripped = corvid_vt::TerminalScreen::from_cold_snapshot(
            std::io::Cursor::new(raw_stripped),
            size,
            corvid_vt::KittyGraphicsPolicy::local(),
            None,
        )
        .unwrap();
        assert!(screen_stripped.image_placements().unwrap().is_empty());

        let kitty_resp = host.handle(Request {
            operation: Operation::ExportColdSnapshot as i32,
            include_kitty_images: true,
            max_snapshot_bytes: 4 * 1024 * 1024,
            ..Default::default()
        });
        assert!(!kitty_resp.rejected);
        assert!(kitty_resp.snapshot_includes_kitty);
        let kitty_gzip = dir
            .read_private_file(super::super::COLD_EXPORT_FILE, 8 * 1024 * 1024)
            .unwrap()
            .expect("kitty cold export payload");
        let _ = dir.remove_private_file(super::super::COLD_EXPORT_FILE);

        let raw_kitty =
            crate::sync::cold_snapshots::decompress_cold_snapshot(&kitty_gzip, 48 * 1024 * 1024)
                .unwrap();
        let screen_kitty = corvid_vt::TerminalScreen::from_cold_snapshot(
            std::io::Cursor::new(raw_kitty),
            size,
            corvid_vt::KittyGraphicsPolicy::local(),
            None,
        )
        .unwrap();
        assert_eq!(screen_kitty.image_placements().unwrap().len(), 1);
        drop(host);

        let seed = crate::sync::cold_snapshots::ColdSnapshotSeed {
            gzip_payload: stripped_gzip,
            max_uncompressed_bytes: 16 * 1024 * 1024,
            kitty_policy: corvid_vt::KittyGraphicsPolicy::disabled(),
            banner_label: "2026-12-18 09:00 UTC".to_owned(),
            viewport: None,
        };
        let host_dir2 = root.path().join("host-2");
        let _dir2 = crate::runtime::platform::StateDirectory::create_all(&host_dir2).unwrap();
        let id2 = Uuid::new_v4();
        let mut cmd2 = CommandBuilder::new("/bin/sh");
        cmd2.args(["-c", "echo HOST_AFTER_REBOOT; exec sleep 10"]);

        let mut host2 = Host::new(&host_dir2, id2, cmd2, size, Some(seed)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            host2.advance().unwrap();
            if host2
                .session
                .screen
                .snapshot()
                .unwrap()
                .contents()
                .contains("HOST_AFTER_REBOOT")
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let history = host2.session.screen.history().unwrap().lines.join("\n");
        assert!(history.contains("HOST_BEFORE_REBOOT"), "history: {history}");
        assert!(
            history.contains("Restored scrollback"),
            "history: {history}"
        );
        assert!(history.contains("HOST_AFTER_REBOOT"), "history: {history}");
    }
}
