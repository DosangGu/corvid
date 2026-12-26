use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use anyhow::{Context, Result, ensure};
use corvid_core::Viewport;
#[cfg(windows)]
use corvid_protocol::windows::StateDirectory;
use portable_pty::CommandBuilder;
use uuid::Uuid;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::scm_rights;
use super::wire::{Operation, Request, Response, viewport};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::{
    ADOPT_COMMAND, EVENT_NOTIFY_CAPABILITY, LIVE_MIGRATE_CAPABILITY, MIGRATE_SOCKET, NOTIFY_SOCKET,
};
use super::{COMMAND, VERSION, directory, native};

pub(in crate::terminal) struct Client {
    connection: native::ClientConnection,
    pub(in crate::terminal) host_id: Uuid,
    pub(in crate::terminal) pid: Option<u32>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(in crate::terminal) host_pid: Option<u32>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    notify_stream: Option<std::os::unix::net::UnixStream>,
    pub(in crate::terminal) host_version: String,
    #[cfg_attr(windows, allow(dead_code))]
    host_capabilities: Vec<String>,
    pub(in crate::terminal) paste_pending: bool,
    pub(in crate::terminal) retained: bool,
    pub(in crate::terminal) rendered_meta: corvid_protocol::TerminalFrameMeta,
    pub(in crate::terminal) rendered_wrapped_rows: Vec<u32>,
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
        crate::runtime::executor::spawn(async move {
            while !pending.is_empty() {
                crate::runtime::executor::time::sleep(std::time::Duration::from_secs(15)).await;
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

/// Kills an unaccepted `terminal-host` child process and removes its
/// `<runtime>/p-<id>` directory on rollback/drop unless disarmed.
struct SpawnedHostGuard {
    child: Option<Child>,
    directory: PathBuf,
    seed_cleanup: Option<(PathBuf, String)>,
    armed: bool,
}

impl SpawnedHostGuard {
    fn new(child: Child, directory: PathBuf, seed_cleanup: Option<(PathBuf, String)>) -> Self {
        Self {
            child: Some(child),
            directory,
            seed_cleanup,
            armed: true,
        }
    }

    fn disarm(&mut self) -> Option<Child> {
        self.armed = false;
        self.seed_cleanup = None;
        self.child.take()
    }
}

impl Drop for SpawnedHostGuard {
    fn drop(&mut self) {
        if let Some((root, seed_name)) = self.seed_cleanup.take()
            && let Ok(dir) = crate::runtime::platform::StateDirectory::open(&root)
        {
            let _ = dir.remove_private_file(&seed_name);
        }
        if !self.armed {
            return;
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

impl Client {
    pub(in crate::terminal) fn set_colors(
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

    pub(in crate::terminal) fn history(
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

    pub(in crate::terminal) fn start(
        config: &HostConfig,
        id: Uuid,
        command: CommandBuilder,
        size: Viewport,
        cold_seed: Option<&crate::sync::cold_snapshots::ColdSnapshotSeed>,
    ) -> Result<Self> {
        struct SeedFileCleanup(Option<(PathBuf, String)>);
        impl Drop for SeedFileCleanup {
            fn drop(&mut self) {
                if let Some((root, seed_name)) = self.0.take()
                    && let Ok(root_dir) = crate::runtime::platform::StateDirectory::open(&root)
                {
                    let _ = root_dir.remove_private_file(&seed_name);
                }
            }
        }

        let directory = directory(&config.root, id);
        let mut seed_cleanup = SeedFileCleanup(None);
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
        if let Some(seed) = cold_seed {
            let seed_name = super::cold_seed_file_name(id);
            if let Ok(root_dir) = crate::runtime::platform::StateDirectory::open(&config.root)
                && root_dir
                    .replace_private_file(&seed_name, &seed.gzip_payload)
                    .is_ok()
            {
                helper.env(super::COLD_SEED_ENV, &seed_name);
                helper.env(super::COLD_SEED_BANNER_ENV, &seed.banner_label);
                helper.env(
                    super::COLD_SEED_MAX_BYTES_ENV,
                    seed.max_uncompressed_bytes.to_string(),
                );
                helper.env(
                    super::COLD_SEED_KITTY_ENV,
                    if seed.kitty_policy.enabled { "1" } else { "0" },
                );
                seed_cleanup.0 = Some((config.root.clone(), seed_name));
            }
        }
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
        let child = helper.spawn().context("starting terminal host")?;
        let handed_cleanup = seed_cleanup.0.take();
        let mut guard = SpawnedHostGuard::new(child, directory, handed_cleanup.clone());
        let client = Self::connect(&config.root, id, true)?;
        if let Some((root, seed_name)) = handed_cleanup
            && let Ok(root_dir) = crate::runtime::platform::StateDirectory::open(&root)
        {
            let _ = root_dir.remove_private_file(&seed_name);
        }
        if let Some(mut child) = guard.disarm() {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Ok(client)
    }

    fn connect(root: &Path, id: Uuid, starting: bool) -> Result<Self> {
        Self::connect_at(root, id, id, starting)
    }

    pub(in crate::terminal) fn connect_at(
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
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            notify_stream: None,
            host_version: String::new(),
            host_capabilities: Vec::new(),
            paste_pending: false,
            retained: false,
            rendered_meta: corvid_protocol::TerminalFrameMeta::default(),
            rendered_wrapped_rows: Vec::new(),
        };
        let response = client.call(Request {
            operation: Operation::Hello as i32,
            bytes: terminal_id.as_bytes().to_vec(),
            version: VERSION,
            ..Default::default()
        })?;
        ensure!(
            response.version == VERSION && !response.rejected && !response.host_version.is_empty(),
            "incompatible terminal host"
        );
        client.pid = response.pid;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            client.host_pid = response.host_pid;
        }
        client.host_version = response.host_version;
        client.host_capabilities = response.host_capabilities;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if client.supports_event_notify() {
            // TODO: Remove legacy terminal-host polling fallback once pre-event_notify hosts are retired
            // Context: Older running terminal-host processes from before event_notify.v1 do not expose
            // notify.sock during hot upgrades, so the daemon temporarily falls back to adaptive polling.
            // Next step: Drop the EVENT_NOTIFY_CAPABILITY check once those hosts are no longer supported
            // (keep adaptive backoff for Windows).
            if let Ok(stream) =
                std::os::unix::net::UnixStream::connect(directory.join(NOTIFY_SOCKET))
                && stream.set_nonblocking(true).is_ok()
            {
                client.notify_stream = Some(stream);
            }
        }
        Ok(client)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(in crate::terminal) fn supports_event_notify(&self) -> bool {
        self.host_capabilities
            .iter()
            .any(|cap| cap == EVENT_NOTIFY_CAPABILITY)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(in crate::terminal) fn notify_raw_fd(&self) -> Option<std::os::fd::RawFd> {
        use std::os::fd::AsRawFd;

        self.notify_stream.as_ref().map(AsRawFd::as_raw_fd)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(in crate::terminal) fn drain_notify(&mut self) -> bool {
        use std::io::Read as _;

        let Some(stream) = self.notify_stream.as_mut() else {
            return true;
        };
        let mut buf = [0u8; 64];
        loop {
            match stream.read(&mut buf) {
                Ok(0) => {
                    self.notify_stream = None;
                    return true;
                }
                Ok(_) => continue,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return true,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    self.notify_stream = None;
                    return true;
                }
            }
        }
    }

    pub(in crate::terminal) fn host_outdated(&self) -> bool {
        self.host_version != env!("CARGO_PKG_VERSION")
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(in crate::terminal) fn supports_live_migrate(&self) -> bool {
        self.host_capabilities
            .iter()
            .any(|cap| cap == LIVE_MIGRATE_CAPABILITY)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(in crate::terminal) fn migrate_to(
        &mut self,
        config: &HostConfig,
        terminal_id: Uuid,
    ) -> Result<Self> {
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
        let mut guard: Option<SpawnedHostGuard> = None;

        let migrated = (|| -> Result<Self> {
            let mut migrate_stream = UnixStream::connect(old_dir.join(MIGRATE_SOCKET))
                .context("connecting to terminal host migration socket")?;
            scm_rights::set_stream_timeout(&migrate_stream, corvid_protocol::COMMAND_TIMEOUT)?;
            migrate_stream.write_all(&token)?;
            migrate_stream.flush()?;
            let (status, fds) = scm_rights::recv_message_with_fds(&migrate_stream)?;
            ensure!(status == b"OK", "terminal host rejected migration transfer");
            ensure!(
                fds.len() >= 2,
                "terminal host returned too few handoff descriptors"
            );

            let (mut daemon_sock, host_sock) = UnixStream::pair()?;
            scm_rights::set_stream_timeout(&daemon_sock, corvid_protocol::COMMAND_TIMEOUT)?;
            scm_rights::set_stream_timeout(&host_sock, corvid_protocol::COMMAND_TIMEOUT)?;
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
                    let flags = nix::libc::fcntl(host_fd, nix::libc::F_GETFD);
                    if flags == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if nix::libc::fcntl(host_fd, nix::libc::F_SETFD, flags & !nix::libc::FD_CLOEXEC)
                        == -1
                    {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let spawned = helper.spawn().context("spawning adopted terminal host")?;
            guard = Some(SpawnedHostGuard::new(spawned, new_dir.clone(), None));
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
                if let Some(mut guard) = guard.take()
                    && let Some(mut spawned) = guard.disarm()
                {
                    std::thread::spawn(move || {
                        let _ = spawned.wait();
                    });
                }
                let _ = self.command(Operation::CommitMigrate, Vec::new());
                let _ = std::fs::remove_dir_all(&old_dir);
                Ok(new_client)
            }
            Err(error) => {
                drop(guard);
                let _ = self.command(Operation::AbortMigrate, Vec::new());
                Err(error)
            }
        }
    }

    pub(in crate::terminal) fn command(
        &mut self,
        operation: Operation,
        bytes: Vec<u8>,
    ) -> Result<Response> {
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

    pub(in crate::terminal) fn poll(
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

    pub(in crate::terminal) fn resize_with_cell_size(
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

    pub(in crate::terminal) fn set_kitty_graphics_policy(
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

    pub(in crate::terminal) fn encode_image_png(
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

    pub(in crate::terminal) fn tick_kitty_animations(
        &mut self,
        now_ms: u64,
    ) -> Result<Option<u64>> {
        let response = self.call(Request {
            operation: Operation::TickAnimations as i32,
            now_ms,
            ..Default::default()
        })?;
        ensure!(!response.rejected, "terminal host rejected animation tick");
        Ok(response.next_animation_ms)
    }

    pub(in crate::terminal) fn render(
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
            tui_overlay_active: false,
        };
        self.rendered_wrapped_rows = response.wrapped_rows;
        Ok(String::from_utf8(response.bytes)?)
    }

    pub(in crate::terminal) fn preview(&mut self) -> Result<(Viewport, Vec<u8>, Vec<u32>)> {
        let response = self.command(Operation::Preview, Vec::new())?;
        ensure!(
            !response.rejected,
            "terminal host could not render a preview"
        );
        Ok((
            viewport(response.cols, response.rows)?,
            response.bytes,
            response.wrapped_rows,
        ))
    }

    pub(in crate::terminal) fn export_cold_snapshot(
        &mut self,
        host_root: &Path,
        include_kitty_images: bool,
        max_compressed_bytes: u64,
    ) -> Result<crate::sync::cold_snapshots::ExportedColdSnapshot> {
        let host_dir = directory(host_root, self.host_id);
        let dir = crate::runtime::platform::StateDirectory::open(&host_dir)?;
        struct ExportCleanup<'a> {
            dir: &'a crate::runtime::platform::StateDirectory,
        }
        impl Drop for ExportCleanup<'_> {
            fn drop(&mut self) {
                let _ = self.dir.remove_private_file(super::COLD_EXPORT_FILE);
            }
        }
        let _cleanup = ExportCleanup { dir: &dir };
        let response = self.call(Request {
            operation: Operation::ExportColdSnapshot as i32,
            include_kitty_images,
            max_snapshot_bytes: max_compressed_bytes,
            ..Default::default()
        })?;
        ensure!(
            !response.rejected,
            "terminal host rejected cold snapshot export"
        );
        let gzip_payload = dir
            .read_private_file(super::COLD_EXPORT_FILE, max_compressed_bytes)?
            .context("missing cold snapshot export payload")?;
        Ok(crate::sync::cold_snapshots::ExportedColdSnapshot {
            gzip_payload,
            cols: u16::try_from(response.cols)?,
            rows: u16::try_from(response.rows)?,
            uncompressed_bytes: response.snapshot_uncompressed_bytes,
            includes_kitty_images: response.snapshot_includes_kitty,
        })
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
            "CORVID_HOST_ID",
            "CORVID_WORKSPACE_ID",
            "CORVID_PANE_ID",
            "CORVID_RUNTIME_DIR",
            "CORVID_SHELL_COMMANDS",
            "CORVID_ORIGINAL_ZDOTDIR",
            "ZDOTDIR",
        ]
        .into_iter()
        .map(OsString::from),
    );
    keys.into_iter()
        .filter(|key| {
            key != corvid_vt::PROGRAM_RESUME_TOKEN_ENV
                && key != super::COLD_SEED_ENV
                && key != super::COLD_SEED_BANNER_ENV
                && key != super::COLD_SEED_MAX_BYTES_ENV
                && key != super::COLD_SEED_KITTY_ENV
        })
        .filter_map(|key| {
            command
                .get_env(&key)
                .map(|value| (key.clone(), value.to_owned()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pty_context_env_is_forwarded_while_internal_tokens_are_scrubbed() {
        let ws = Uuid::new_v4().to_string();
        let pane = Uuid::new_v4().to_string();
        let host_id = Uuid::new_v4().to_string();
        let rt_dir = PathBuf::from("/tmp/corvid-custom-rt");

        let mut command = CommandBuilder::new("sh");
        command.env("CORVID_WORKSPACE_ID", &ws);
        command.env("CORVID_PANE_ID", &pane);
        command.env("CORVID_HOST_ID", &host_id);
        command.env("CORVID_RUNTIME_DIR", rt_dir.as_os_str());
        command.env(corvid_vt::PROGRAM_RESUME_TOKEN_ENV, "secret-token");
        command.env(super::super::COLD_SEED_ENV, "seed");
        command.env(super::super::COLD_SEED_BANNER_ENV, "banner");

        let env: std::collections::HashMap<_, _> =
            helper_environment(&command).into_iter().collect();
        assert_eq!(
            env.get(&OsString::from("CORVID_WORKSPACE_ID")),
            Some(&OsString::from(ws))
        );
        assert_eq!(
            env.get(&OsString::from("CORVID_PANE_ID")),
            Some(&OsString::from(pane))
        );
        assert_eq!(
            env.get(&OsString::from("CORVID_HOST_ID")),
            Some(&OsString::from(host_id))
        );
        assert_eq!(
            env.get(&OsString::from("CORVID_RUNTIME_DIR")),
            Some(&rt_dir.into_os_string())
        );
        assert!(!env.contains_key(&OsString::from(corvid_vt::PROGRAM_RESUME_TOKEN_ENV)));
        assert!(!env.contains_key(&OsString::from(super::super::COLD_SEED_ENV)));
        assert!(!env.contains_key(&OsString::from(super::super::COLD_SEED_BANNER_ENV)));
    }
}
