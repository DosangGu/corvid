//! Supervised single-worker `corvid-wasm-host` binary.
//!
//! Connects to `PluginSupervisor` over `LocalRole::WasmHost` using
//! `CORVID_WASM_HOST_AUTH_TOKEN` and shares one `wasmi::Engine` across isolated
//! per-plugin `Store` instances with fuel and memory limits.

use std::path::PathBuf;

use anyhow::{Context, Result};
use base64::Engine as _;
use clap::Parser;
use compio::io::util::Splittable;
use corvid_protocol::local::{LocalRole, connect_runtime};
use corvid_wasm_host::framing::{read_json_frame, write_json_frame};
use corvid_wasm_host::{
    ENV_EXTENSION_RUNTIME_DIR, ENV_WASM_HOST_AUTH_TOKEN, ENV_WASM_HOST_CONTROL_DIR,
    WasmHostCommand, WasmHostEvent, WasmHostHello, WasmHostRuntime, WasmInstanceLimits,
    WasmLoadSpec,
};

#[derive(Parser)]
#[command(name = "corvid-wasm-host", version)]
struct Cli {
    #[arg(long)]
    extension_runtime_dir: Option<PathBuf>,
    #[arg(long)]
    control_dir: Option<PathBuf>,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    install_host_liveness_watcher();

    let extension_runtime_dir = cli
        .extension_runtime_dir
        .or_else(|| std::env::var_os(ENV_EXTENSION_RUNTIME_DIR).map(PathBuf::from))
        .context("missing extension runtime directory")?;
    let control_dir = cli
        .control_dir
        .or_else(|| std::env::var_os(ENV_WASM_HOST_CONTROL_DIR).map(PathBuf::from))
        .context("missing WASM host control directory")?;
    let auth_token =
        std::env::var(ENV_WASM_HOST_AUTH_TOKEN).context("missing WASM host auth token")?;

    compio::runtime::Runtime::new()?.block_on(async move {
        let stream = connect_runtime(&control_dir, LocalRole::WasmHost)
            .await
            .context("connecting to supervisor WASM host control socket")?;
        let (mut reader, mut writer) = stream.split();
        write_json_frame(&mut writer, &WasmHostHello { auth_token }).await?;
        write_json_frame(&mut writer, &WasmHostEvent::Ready).await?;

        let mut runtime = WasmHostRuntime::new(extension_runtime_dir)?;
        let events_rx = runtime.events().clone();

        let (cmd_tx, cmd_rx) = async_channel::bounded::<Option<WasmHostCommand>>(16);
        let reader_task = corvid_async::task::spawn(async move {
            loop {
                match read_json_frame::<_, WasmHostCommand>(&mut reader).await {
                    Ok(Some(cmd)) => {
                        if cmd_tx.send(Some(cmd)).await.is_err() {
                            return;
                        }
                    }
                    _ => {
                        let _ = cmd_tx.send(None).await;
                        return;
                    }
                }
            }
        });

        loop {
            corvid_async::select! {
                ev = events_rx.recv() => {
                    if let Ok(event) = ev
                        && write_json_frame(&mut writer, &event).await.is_err()
                    {
                        break;
                    }
                }
                cmd = cmd_rx.recv() => {
                    let Ok(Some(cmd)) = cmd else {
                        break;
                    };
                    match cmd {
                        WasmHostCommand::LoadPlugin {
                            plugin_id,
                            plugin_version,
                            auth_token,
                            requested_permissions,
                            wasm_bytes_b64,
                            limits,
                        } => {
                            let decoded = base64::engine::general_purpose::STANDARD
                                .decode(wasm_bytes_b64.as_bytes());
                            let response = match decoded {
                                Err(err) => WasmHostEvent::PluginLoadFailed {
                                    plugin_id,
                                    error: format!("invalid base64 WASM payload: {err}"),
                                },
                                Ok(wasm_bytes) => {
                                    let spec = WasmLoadSpec {
                                        plugin_id: plugin_id.clone(),
                                        plugin_version,
                                        auth_token,
                                        requested_permissions,
                                        wasm_bytes,
                                        limits: limits.unwrap_or_else(WasmInstanceLimits::default),
                                    };
                                    match runtime.load_plugin(spec) {
                                        Ok(()) => WasmHostEvent::PluginLoaded { plugin_id },
                                        Err(err) => WasmHostEvent::PluginLoadFailed {
                                            plugin_id,
                                            error: format!("{err:#}"),
                                        },
                                    }
                                }
                            };
                            if write_json_frame(&mut writer, &response).await.is_err() {
                                break;
                            }
                        }
                        WasmHostCommand::UnloadPlugin { plugin_id } => {
                            runtime.unload_plugin(&plugin_id);
                        }
                        WasmHostCommand::Shutdown => {
                            break;
                        }
                    }
                }
            }
        }

        runtime.shutdown_all();
        reader_task.abort();
        let _ = reader_task.await;
        Ok(())
    })
}

fn install_host_liveness_watcher() {
    #[cfg(unix)]
    {
        if std::env::var_os("CORVID_HOST_LIFETIME_STDIN").is_some_and(|v| v == "1") {
            let _ = std::thread::Builder::new()
                .name("corvid-wasm-liveness".into())
                .spawn(|| {
                    use std::io::Read as _;
                    let mut stdin = std::io::stdin();
                    let mut buf = [0u8; 32];
                    loop {
                        match stdin.read(&mut buf) {
                            Ok(0) | Err(_) => std::process::exit(0),
                            Ok(_) => continue,
                        }
                    }
                });
        }
    }
    #[cfg(windows)]
    {
        let Some(host_pid) = std::env::var("CORVID_HOST_PID")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|&pid| pid > 0)
        else {
            return;
        };
        let _ = std::thread::Builder::new()
            .name("corvid-wasm-liveness".into())
            .spawn(move || {
                use windows_sys::Win32::Foundation::CloseHandle;
                use windows_sys::Win32::System::Threading::{
                    INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
                };
                // SAFETY: standard Win32 handle wait and close.
                unsafe {
                    let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, host_pid);
                    if handle.is_null() {
                        std::process::exit(0);
                    }
                    WaitForSingleObject(handle, INFINITE);
                    CloseHandle(handle);
                }
                std::process::exit(0);
            });
    }
}
