#[cfg(windows)]
use async_process::windows::CommandExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use async_process::Command;
use corvid_async::Mutex;
use corvid_client::{ControlEndpoint, InteractiveConnection, daemon_missing, runtime_path};
use corvid_protocol::{
    CompatibilityStatus, MIN_COMPATIBLE_DAEMON_VERSION, ProtocolFault, evaluate_compatibility,
};

use crate::connection::daemon_prompt::{Operation, Prompts, client_too_old, needs_upgrade};
use crate::error_format::{format_desktop_error, sanitize_desktop_message};

static LOCAL_CONNECTION: Mutex<()> = Mutex::new(());

pub async fn connect(
    explicit: bool,
    expected_host: Option<&str>,
    prompts: &Prompts,
    progress: impl Fn(&str),
) -> Result<(ControlEndpoint, InteractiveConnection)> {
    let runtime = runtime_path(None)?;
    connect_at(
        &LOCAL_CONNECTION,
        runtime,
        explicit,
        expected_host,
        prompts,
        progress,
    )
    .await
}

async fn connect_at(
    connection_lock: &Mutex<()>,
    runtime: PathBuf,
    explicit: bool,
    expected_host: Option<&str>,
    prompts: &Prompts,
    progress: impl Fn(&str),
) -> Result<(ControlEndpoint, InteractiveConnection)> {
    let endpoint = ControlEndpoint::Local(runtime.clone());
    // Serialize automatic handoff and the first handshake among restored windows.
    let connection_guard = connection_lock.lock().await;
    // Rely on version compatibility (evaluate_compatibility) instead of Hello.required_capabilities
    // so older compatible daemons complete the handshake and optional features stay negotiated.
    let connection = match endpoint.interactive(Vec::new()).await {
        Err(error) if explicit && daemon_missing(&error) => {
            progress("Starting the local Corvid daemon…");
            if let Err(error) = corvid_tui::ensure_local_daemon(&runtime).await {
                if !error.is::<corvid_tui::DaemonExecutableMissing>() {
                    return Err(error.context("starting the local Corvid daemon"));
                }
                install_if_needed(prompts, &progress).await?;
                progress("Starting the local Corvid daemon…");
                corvid_tui::ensure_local_daemon(&runtime).await?;
            }
            endpoint.interactive(Vec::new()).await
        }
        connection => connection,
    };
    let link = match connection {
        Err(error) if explicit && client_too_old(&error) => {
            drop(connection_guard);
            prompts
                .client_upgrade_required("Local", &format_desktop_error(&error))
                .await;
            return Err(error);
        }
        Err(error) if explicit && needs_upgrade(&error) => {
            drop(connection_guard);
            upgrade(&runtime, prompts, &progress).await?;
            let link = endpoint.interactive(Vec::new()).await?;
            verify_host(&link, expected_host)?;
            return Ok((endpoint, link));
        }
        connection => connection?,
    };
    verify_host(&link, expected_host)?;
    match evaluate_compatibility(
        env!("CARGO_PKG_VERSION"),
        MIN_COMPATIBLE_DAEMON_VERSION,
        link.session(),
    ) {
        CompatibilityStatus::CompatibleCurrent
        | CompatibilityStatus::CompatibleUpgradeAvailable { .. } => Ok((endpoint, link)),
        CompatibilityStatus::IncompatibleDaemonTooOld {
            running_version,
            min_compatible_version,
        } => {
            let running = running_version.as_deref().unwrap_or("unknown");
            if !explicit {
                return Err(ProtocolFault::new(
                    "UpgradeRequired",
                    &format!(
                        "local Corvid daemon ({running}) is below the minimum compatible version ({min_compatible_version})"
                    ),
                )
                .into());
            }
            prompts
                .confirm(
                    Operation::Upgrade,
                    "Local",
                    &format!(
                        "The running local Corvid daemon ({running}) is incompatible with this Desktop build (minimum: {min_compatible_version}).\n\nUpgrade the daemon and retain its terminals?"
                    ),
                )
                .await?;
            install_if_needed(prompts, &progress).await?;

            let host = link.session().host_id.clone();
            let epoch = link.session().server_epoch.clone();
            drop(link);
            progress("Upgrading the local Corvid daemon…");
            let handoff = handoff(&runtime, &host, &epoch).await;
            progress("Connecting to Corvid…");
            let link = match endpoint.interactive(Vec::new()).await {
                Ok(link) => link,
                Err(error) => {
                    handoff?;
                    return Err(error);
                }
            };
            verify_host(&link, Some(&host))?;
            Ok((endpoint, link))
        }
        CompatibilityStatus::IncompatibleClientTooOld {
            client_version,
            daemon_version,
            min_compatible_version,
        } => {
            let daemon = daemon_version.as_deref().unwrap_or("newer");
            let detail = format!(
                "The running local Corvid daemon ({daemon}) requires client version {min_compatible_version} or newer (current Desktop: {client_version}). Upgrade Corvid Desktop."
            );
            if explicit {
                prompts.client_upgrade_required("Local", &detail).await;
            }
            Err(ProtocolFault::client_upgrade_required(
                daemon_version.as_deref(),
                &min_compatible_version,
            )
            .into())
        }
    }
}

pub async fn upgrade_connected(
    host: &str,
    epoch: &str,
    prompts: &Prompts,
    progress: impl Fn(&str),
) -> Result<()> {
    let runtime = runtime_path(None)?;
    prompts
        .confirm(
            Operation::Upgrade,
            "Local",
            "Upgrade the local Corvid daemon and retain its terminals?",
        )
        .await?;
    install_if_needed(prompts, &progress).await?;
    progress("Upgrading the local Corvid daemon…");
    handoff(&runtime, host, epoch).await
}

fn verify_host(link: &InteractiveConnection, expected_host: Option<&str>) -> Result<()> {
    ensure!(
        expected_host.is_none_or(|host| host == link.session().host_id),
        ProtocolFault::new(
            "HostMismatch",
            "the connection points to a different Corvid host"
        )
    );
    Ok(())
}

async fn handoff(runtime: &Path, host: &str, epoch: &str) -> Result<()> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args([
            "desktop-handoff",
            "--host",
            host,
            "--epoch",
            epoch,
            "--runtime-dir",
        ])
        .arg(runtime);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

    // Let the helper finish even if the window closes after the old daemon accepts.
    let output = command
        .output()
        .await
        .context("starting the daemon handoff helper")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = sanitize_desktop_message(&stderr);
        if detail.is_empty() {
            anyhow::bail!("Could not upgrade the local Corvid daemon.");
        }
        anyhow::bail!("Could not upgrade the local Corvid daemon. {detail}");
    }
    Ok(())
}

async fn install_if_needed(prompts: &Prompts, progress: &impl Fn(&str)) -> Result<()> {
    if !corvid_tui::daemon_is_installed()? {
        let detail = format!(
            "Download Corvid daemon v{} from GitHub Releases and install it for this user.",
            env!("CARGO_PKG_VERSION")
        );
        prompts
            .confirm(Operation::Install, "Local", &detail)
            .await?;
        progress("Downloading the local Corvid daemon…");
        corvid_tui::install_local_daemon().await?;
    }
    Ok(())
}

async fn upgrade(
    runtime: &std::path::Path,
    prompts: &Prompts,
    progress: impl Fn(&str),
) -> Result<()> {
    prompts
        .confirm(
            Operation::Upgrade,
            "Local",
            "Replace the local Corvid daemon.\n\nHosted shells keep running.\nClients reconnect after the upgrade.",
        )
        .await?;
    install_if_needed(prompts, &progress).await?;
    progress("Upgrading the local Corvid daemon…");
    corvid_tui::upgrade_local_daemon(runtime).await
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use corvid_async::mpsc;
    use corvid_protocol::unix::{RuntimeDir, SocketRole};
    use corvid_protocol::wire::Envelope;
    use corvid_protocol::wire::envelope::Body;
    use corvid_protocol::{
        CompioFrameReader, CompioFrameWriter, FrameRole, PROTOCOL_MAJOR, PROTOCOL_MINOR, PeerRole,
        accept_hello_with_compatibility,
    };

    async fn run_connect_with_mock(
        daemon_version: &'static str,
        min_compatible_client: &'static str,
        server_caps: &'static [&'static str],
    ) -> (
        Result<(ControlEndpoint, InteractiveConnection)>,
        Vec<(&'static str, String, Option<&'static str>)>,
    ) {
        let parent = tempfile::tempdir_in(std::env::home_dir().unwrap()).unwrap();
        let runtime_dir = parent.path().join("rt");
        let (ready_tx, ready_rx) = corvid_async::oneshot::channel();
        let server_dir = runtime_dir.clone();
        let server = corvid_async::task::spawn(async move {
            let runtime = RuntimeDir::create(&server_dir).unwrap();
            let instance = runtime.lock_instance().unwrap();
            let listener = instance.bind(SocketRole::Client).await.unwrap();
            let _ = ready_tx.send(());
            if let Ok(Some(stream)) = listener.accept().await {
                let (read, write) = compio::io::util::Splittable::split(stream);
                let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
                    .await
                    .unwrap();
                let mut writer = CompioFrameWriter::start(write, FrameRole::TuiOutput)
                    .await
                    .unwrap();
                let request = reader.next_envelope().await.unwrap().unwrap();
                let reply = match accept_hello_with_compatibility(
                    &request,
                    PeerRole::Tui,
                    "host-test",
                    "epoch-test",
                    server_caps,
                    Some(daemon_version),
                    Some(min_compatible_client),
                ) {
                    Ok((_, reply)) => reply,
                    Err(fault) => Envelope {
                        protocol_major: PROTOCOL_MAJOR,
                        protocol_minor: PROTOCOL_MINOR,
                        request_id: request.request_id,
                        body: Some(Body::Error(fault.into_wire())),
                        ..Default::default()
                    },
                };
                writer.envelope(&reply).await.unwrap();
            }
        });
        let _ = ready_rx.await;

        let (sender, mut receiver) = mpsc::unbounded_channel();
        let prompts = Prompts(sender);
        let lock = Mutex::new(());
        let connect = connect_at(&lock, runtime_dir, true, None, &prompts, |_| {});
        corvid_async::pin!(connect);
        let mut observed = Vec::new();
        let result = loop {
            corvid_async::select! {
                result = &mut connect => break result,
                Some(prompt) = receiver.recv() => {
                    observed.push((prompt.title, prompt.message, prompt.action));
                    let _ = prompt.decision.send(false);
                }
            }
        };
        let _ = server.await;
        (result, observed)
    }

    #[compio::test]
    async fn compatible_v0_23_daemon_without_plugin_panes_connects_without_prompt() {
        let (result, prompts) = run_connect_with_mock("0.23.0", "0.23.0", &["attach.v1"]).await;
        let (_, link) = result.expect("v0.23.0 daemon should connect without plugin_panes.v1");
        assert!(prompts.is_empty());
        assert_eq!(link.session().daemon_version.as_deref(), Some("0.23.0"));
    }

    #[compio::test]
    async fn daemon_below_min_compatible_version_prompts_daemon_upgrade() {
        let (result, prompts) = run_connect_with_mock("0.22.0", "0.22.0", &["attach.v1"]).await;
        let err = result.err().expect("expected upgrade cancellation error");
        assert!(err.to_string().contains("canceled"));
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].0, "Upgrade Corvid daemon?");
        assert_eq!(prompts[0].2, Some("Upgrade"));
        assert!(prompts[0].1.contains("0.22.0"));
        assert!(prompts[0].1.contains(MIN_COMPATIBLE_DAEMON_VERSION));
    }

    #[compio::test]
    async fn daemon_requiring_newer_client_prompts_client_upgrade() {
        let (result, prompts) = run_connect_with_mock("99.0.0", "99.0.0", &["attach.v1"]).await;
        let err = result
            .err()
            .expect("expected client upgrade required error");
        assert!(client_too_old(&err));
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].0, "Corvid Desktop update required");
        assert_eq!(prompts[0].2, None);
        assert!(prompts[0].1.contains("will not be downgraded"));
    }
}
