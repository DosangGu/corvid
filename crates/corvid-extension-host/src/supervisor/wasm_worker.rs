//! Lazy single-worker `corvid-wasm-host` process management for `PluginSupervisor`.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use compio::BufResult;
use compio::io::util::Splittable;
use compio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use corvid_protocol::local::{LocalListener, LocalRole, ensure_runtime_dir};
use corvid_sandbox::{
    SandboxFallback, SandboxPolicy, SandboxProfile, SandboxedChild, spawn_sandboxed,
};
use corvid_wasm_abi::control::{
    ENV_EXTENSION_RUNTIME_DIR, ENV_WASM_HOST_AUTH_TOKEN, ENV_WASM_HOST_CONTROL_DIR,
    MAX_CONTROL_FRAME_BYTES, MAX_WASM_MODULE_BYTES, WasmHostCommand, WasmHostEvent, WasmHostHello,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use uuid::Uuid;

const WORKER_START_TIMEOUT: Duration = Duration::from_secs(10);
const WORKER_CMD_TIMEOUT: Duration = Duration::from_secs(15);
const GRACE_POLL_INTERVAL: Duration = Duration::from_millis(20);

pub(super) struct WasmWorkerHandle {
    child: SandboxedChild,
    cmd_tx: async_channel::Sender<WasmHostCommand>,
    reply_rx: async_channel::Receiver<WasmHostEvent>,
    exited_rx: async_channel::Receiver<(String, String, bool)>,
    dead: Arc<AtomicBool>,
    io_thread: Option<std::thread::JoinHandle<()>>,
}

impl WasmWorkerHandle {
    pub(super) fn start(binary_path: &Path, extension_runtime_dir: &Path) -> Result<Self> {
        let control_dir = extension_runtime_dir.join("wasm-host");
        ensure_runtime_dir(&control_dir).with_context(|| {
            format!(
                "creating WASM host control directory '{}'",
                control_dir.display()
            )
        })?;
        let auth_token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());

        let (cmd_tx, cmd_rx) = async_channel::bounded::<WasmHostCommand>(16);
        let (reply_tx, reply_rx) = async_channel::bounded::<WasmHostEvent>(16);
        let (exited_tx, exited_rx) = async_channel::bounded::<(String, String, bool)>(64);
        let (bound_tx, bound_rx) = async_channel::bounded::<Result<()>>(1);
        let dead = Arc::new(AtomicBool::new(false));
        let dead_for_io = Arc::clone(&dead);
        let control_dir_for_io = control_dir.clone();
        let expected_token = auth_token.clone();

        let io_thread = std::thread::Builder::new()
            .name("corvid-wasm-ctrl".into())
            .spawn(move || {
                let res = compio::runtime::Runtime::new()
                    .map_err(anyhow::Error::from)
                    .and_then(|rt| {
                        rt.block_on(run_control_loop(
                            control_dir_for_io,
                            expected_token,
                            bound_tx.clone(),
                            cmd_rx,
                            reply_tx,
                            exited_tx,
                        ))
                    });
                if let Err(err) = res {
                    let _ = bound_tx.try_send(Err(err));
                }
                dead_for_io.store(true, Ordering::Release);
            })
            .context("spawning WASM host control thread")?;

        bound_rx
            .recv_blocking()
            .context("WASM host control listener exited before binding")??;

        let plugin_data_dir = extension_runtime_dir
            .parent()
            .unwrap_or(extension_runtime_dir)
            .join("plugin-data")
            .join("corvid-wasm-host");
        std::fs::create_dir_all(&plugin_data_dir).with_context(|| {
            format!(
                "creating WASM host data directory '{}'",
                plugin_data_dir.display()
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                std::fs::set_permissions(&plugin_data_dir, std::fs::Permissions::from_mode(0o700));
        }

        let install_dir = binary_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let env = vec![
            (
                ENV_EXTENSION_RUNTIME_DIR.to_owned(),
                extension_runtime_dir.to_string_lossy().into_owned(),
            ),
            (
                ENV_WASM_HOST_CONTROL_DIR.to_owned(),
                control_dir.to_string_lossy().into_owned(),
            ),
            (ENV_WASM_HOST_AUTH_TOKEN.to_owned(), auth_token),
        ];
        let policy = SandboxPolicy {
            plugin_id: "corvid-wasm-host".to_owned(),
            profile: SandboxProfile::Strict,
            fallback: SandboxFallback::EnforceOrDegrade,
            executable_path: binary_path.to_path_buf(),
            args: Vec::new(),
            current_dir: None,
            install_dir,
            runtime_dir: extension_runtime_dir.to_path_buf(),
            plugin_data_dir,
            extra_ro_dirs: vec![control_dir],
            env,
        };
        let mut child =
            spawn_sandboxed(&policy).context("spawning corvid-wasm-host worker process")?;

        let deadline = Instant::now() + WORKER_START_TIMEOUT;
        loop {
            match reply_rx.try_recv() {
                Ok(WasmHostEvent::Ready) => {
                    return Ok(Self {
                        child,
                        cmd_tx,
                        reply_rx,
                        exited_rx,
                        dead,
                        io_thread: Some(io_thread),
                    });
                }
                Ok(other) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    bail!("unexpected event waiting for WASM host Ready: {other:?}");
                }
                Err(async_channel::TryRecvError::Closed) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    bail!("WASM host control connection closed before Ready");
                }
                Err(async_channel::TryRecvError::Empty) => {}
            }
            if let Ok(Some(status)) = child.try_wait() {
                bail!("corvid-wasm-host exited prematurely with status {status}");
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                bail!("timed out waiting for corvid-wasm-host Ready");
            }
            std::thread::sleep(GRACE_POLL_INTERVAL);
        }
    }

    pub(super) fn worker_pid(&self) -> u32 {
        self.child.id()
    }

    pub(super) fn load_plugin(
        &mut self,
        plugin_id: &str,
        plugin_version: &str,
        auth_token: Option<String>,
        requested_permissions: Vec<String>,
        wasm_path: &Path,
    ) -> Result<()> {
        let wasm_bytes = read_bounded_wasm_file(wasm_path)?;
        let wasm_bytes_b64 = base64::engine::general_purpose::STANDARD.encode(wasm_bytes);
        self.cmd_tx
            .send_blocking(WasmHostCommand::LoadPlugin {
                plugin_id: plugin_id.to_owned(),
                plugin_version: plugin_version.to_owned(),
                auth_token,
                requested_permissions,
                wasm_bytes_b64,
                limits: None,
            })
            .context("sending LoadPlugin to corvid-wasm-host")?;

        let deadline = Instant::now() + WORKER_CMD_TIMEOUT;
        loop {
            match self.reply_rx.try_recv() {
                Ok(WasmHostEvent::PluginLoaded { plugin_id: loaded }) if loaded == plugin_id => {
                    return Ok(());
                }
                Ok(WasmHostEvent::PluginLoadFailed {
                    plugin_id: failed,
                    error,
                }) if failed == plugin_id => {
                    bail!("WASM plugin '{plugin_id}' failed to load: {error}");
                }
                Ok(_) => continue,
                Err(async_channel::TryRecvError::Closed) => {
                    bail!("corvid-wasm-host disconnected while loading '{plugin_id}'");
                }
                Err(async_channel::TryRecvError::Empty) => {}
            }
            if Instant::now() >= deadline {
                bail!("timed out waiting for WASM plugin '{plugin_id}' to load");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub(super) fn unload_plugin(&self, plugin_id: &str) {
        let _ = self.cmd_tx.try_send(WasmHostCommand::UnloadPlugin {
            plugin_id: plugin_id.to_owned(),
        });
    }

    pub(super) fn drain_exited(&self) -> Vec<(String, String, bool)> {
        let mut out = Vec::new();
        while let Ok(item) = self.exited_rx.try_recv() {
            out.push(item);
        }
        out
    }

    pub(super) fn is_dead(&mut self) -> bool {
        if self.dead.load(Ordering::Acquire) {
            return true;
        }
        matches!(self.child.try_wait(), Ok(Some(_)) | Err(_))
    }

    pub(super) fn shutdown(mut self, grace: Duration) {
        let _ = self.cmd_tx.try_send(WasmHostCommand::Shutdown);
        if !grace.is_zero() {
            let deadline = Instant::now() + grace;
            while Instant::now() < deadline {
                if matches!(self.child.try_wait(), Ok(Some(_))) {
                    break;
                }
                std::thread::sleep(GRACE_POLL_INTERVAL);
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(thread) = self.io_thread.take() {
            let _ = thread.join();
        }
    }
}

pub(super) fn discover_wasm_host_binary(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return path.is_file().then(|| path.to_path_buf());
    }
    let exe_name = if cfg!(windows) {
        "corvid-wasm-host.exe"
    } else {
        "corvid-wasm-host"
    };
    let current_exe = std::env::current_exe().ok()?;
    let exe_dir = current_exe.parent()?;
    let sibling = exe_dir.join(exe_name);
    if sibling.is_file() {
        return Some(sibling);
    }
    // Dev/test executables live under `target/debug/deps/`.
    if exe_dir.file_name().is_some_and(|n| n == "deps")
        && let Some(profile_dir) = exe_dir.parent()
    {
        let candidate = profile_dir.join(exe_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn read_bounded_wasm_file(path: &Path) -> Result<Vec<u8>> {
    let link_meta = std::fs::symlink_metadata(path)
        .with_context(|| format!("stating WASM module '{}'", path.display()))?;
    ensure!(
        !link_meta.file_type().is_symlink() && link_meta.file_type().is_file(),
        "WASM module '{}' must be a regular non-symlink file",
        path.display()
    );
    let file = std::fs::File::open(path)
        .with_context(|| format!("opening WASM module '{}'", path.display()))?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= MAX_WASM_MODULE_BYTES as u64,
        "WASM module '{}' exceeds {} bytes",
        path.display(),
        MAX_WASM_MODULE_BYTES
    );
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_WASM_MODULE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_WASM_MODULE_BYTES,
        "WASM module '{}' exceeds {} bytes",
        path.display(),
        MAX_WASM_MODULE_BYTES
    );
    Ok(bytes)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn run_control_loop(
    control_dir: PathBuf,
    expected_token: String,
    bound_tx: async_channel::Sender<Result<()>>,
    cmd_rx: async_channel::Receiver<WasmHostCommand>,
    reply_tx: async_channel::Sender<WasmHostEvent>,
    exited_tx: async_channel::Sender<(String, String, bool)>,
) -> Result<()> {
    let listener = LocalListener::bind_runtime(&control_dir, LocalRole::WasmHost)
        .await
        .context("binding WASM host control listener")?;
    let _ = bound_tx.try_send(Ok(()));

    let stream = compio::time::timeout(WORKER_START_TIMEOUT, listener.accept())
        .await
        .context("timed out waiting for corvid-wasm-host connection")??;
    let (mut reader, mut writer) = stream.split();

    let hello: WasmHostHello =
        compio::time::timeout(WORKER_START_TIMEOUT, read_json_frame(&mut reader))
            .await
            .context("timed out waiting for WASM host hello")??
            .context("missing WASM host hello")?;
    ensure!(
        constant_time_eq(hello.auth_token.as_bytes(), expected_token.as_bytes()),
        "WASM host hello auth token mismatch"
    );

    let (ev_tx, ev_rx) = async_channel::bounded::<Option<WasmHostEvent>>(64);
    let reader_task = corvid_async::task::spawn(async move {
        loop {
            match read_json_frame::<_, WasmHostEvent>(&mut reader).await {
                Ok(Some(ev)) => {
                    if ev_tx.send(Some(ev)).await.is_err() {
                        return;
                    }
                }
                _ => {
                    let _ = ev_tx.send(None).await;
                    return;
                }
            }
        }
    });

    loop {
        corvid_async::select! {
            incoming = ev_rx.recv() => {
                match incoming {
                    Ok(Some(WasmHostEvent::PluginExited { plugin_id, reason, clean })) => {
                        let _ = exited_tx.try_send((plugin_id, reason, clean));
                    }
                    Ok(Some(other)) => {
                        let _ = reply_tx.try_send(other);
                    }
                    _ => break,
                }
            }
            outbound = cmd_rx.recv() => {
                let Ok(cmd) = outbound else {
                    break;
                };
                let is_shutdown = matches!(cmd, WasmHostCommand::Shutdown);
                if write_json_frame(&mut writer, &cmd).await.is_err() || is_shutdown {
                    break;
                }
            }
        }
    }

    reader_task.abort();
    let _ = reader_task.await;
    Ok(())
}

async fn write_json_frame<W: AsyncWrite, T: Serialize>(writer: &mut W, value: &T) -> Result<()> {
    let payload = serde_json::to_vec(value).context("serializing WASM control frame")?;
    ensure!(
        !payload.is_empty() && payload.len() <= MAX_CONTROL_FRAME_BYTES,
        "WASM control frame size {} exceeds limit {}",
        payload.len(),
        MAX_CONTROL_FRAME_BYTES
    );
    let len_bytes = u32::try_from(payload.len())?.to_be_bytes();
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&len_bytes);
    frame.extend_from_slice(&payload);
    let BufResult(res, _) = writer.write_all(frame).await;
    res.context("writing WASM control frame")?;
    writer
        .flush()
        .await
        .context("flushing WASM control frame")?;
    Ok(())
}

async fn read_json_frame<R: AsyncRead, T: DeserializeOwned>(reader: &mut R) -> Result<Option<T>> {
    let mut header = [0u8; 4];
    let mut read_so_far = 0usize;
    while read_so_far < 4 {
        let BufResult(res, buf) = reader.read(vec![0u8; 4 - read_so_far]).await;
        let n = res.context("reading WASM control frame header")?;
        if n == 0 {
            if read_so_far == 0 {
                return Ok(None);
            }
            bail!("truncated WASM control frame header");
        }
        header[read_so_far..read_so_far + n].copy_from_slice(&buf[..n]);
        read_so_far += n;
    }
    let len = u32::from_be_bytes(header) as usize;
    ensure!(
        len > 0 && len <= MAX_CONTROL_FRAME_BYTES,
        "invalid WASM control frame length {len}"
    );
    let BufResult(res, payload) = reader.read_exact(vec![0u8; len]).await;
    res.context("reading WASM control frame payload")?;
    Ok(Some(serde_json::from_slice(&payload)?))
}
