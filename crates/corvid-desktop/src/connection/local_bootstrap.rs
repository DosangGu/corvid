#[cfg(windows)]
use async_process::windows::CommandExt;
use std::path::Path;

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
    capabilities: Vec<String>,
    explicit: bool,
    expected_host: Option<&str>,
    prompts: &Prompts,
    progress: impl Fn(&str),
) -> Result<(ControlEndpoint, InteractiveConnection)> {
    let runtime = runtime_path(None)?;
    let endpoint = ControlEndpoint::Local(runtime.clone());
    // Serialize automatic handoff and the first handshake among restored windows.
    let connection_guard = LOCAL_CONNECTION.lock().await;
    let connection = match endpoint.interactive(capabilities.clone()).await {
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
            endpoint.interactive(capabilities.clone()).await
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
            let link = endpoint.interactive(capabilities).await?;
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
            let link = match endpoint.interactive(capabilities).await {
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
