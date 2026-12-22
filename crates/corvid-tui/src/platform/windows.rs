use std::path::{Path, PathBuf};

use anyhow::Result;
use corvid_client::{AttachOptions, check_tty};
use uuid::Uuid;

use corvid_client::daemon_control::{state_path, windows as daemon};
pub(crate) use daemon::daemon_image;

pub(crate) async fn start(runtime: Option<PathBuf>) -> Result<u32> {
    start_attach(
        corvid_client::tui_runtime(runtime).await?,
        AttachOptions {
            launch_if_empty: true,
            ..AttachOptions::default()
        },
    )
    .await
}

pub(crate) async fn start_attach(runtime: PathBuf, mut options: AttachOptions) -> Result<u32> {
    options.remember_view = true;
    check_tty()?;
    let state = state_path(None)?;
    crate::daemon::bootstrap::ensure_with_install(|| ensure_daemon(&runtime, &state, false, None))
        .await?;
    corvid_client::attach(&runtime, options).await
}

pub(crate) async fn ensure_local_daemon(runtime: &Path) -> Result<()> {
    ensure_daemon(
        runtime,
        &state_path(None)?,
        false,
        Some("desktop-daemon.exe"),
    )
    .await
}

pub(crate) async fn upgrade_local_daemon(runtime: &Path, desktop: bool) -> Result<()> {
    daemon::upgrade(runtime, desktop, crate::local_daemon_executable_for_upgrade).await
}

pub(crate) async fn upgrade_managed(
    runtime: &Path,
    previous_version: &str,
    expected_host: Option<Uuid>,
    ssh: bool,
) -> Result<()> {
    daemon::upgrade_managed(runtime, previous_version, expected_host, ssh).await
}

pub(crate) async fn desktop_handoff(runtime: &Path, host_id: Uuid, epoch: Uuid) -> Result<()> {
    daemon::desktop_handoff(
        runtime,
        host_id,
        epoch,
        crate::local_daemon_executable_for_upgrade,
    )
    .await
}

pub(crate) async fn ensure_daemon(
    runtime: &Path,
    state: &Path,
    ssh: bool,
    desktop_image: Option<&str>,
) -> Result<()> {
    daemon::ensure(
        runtime,
        state,
        ssh,
        desktop_image,
        crate::local_daemon_executable,
    )
    .await
}
