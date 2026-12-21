mod common;

use std::path::Path;
use std::time::Duration;

#[cfg(not(windows))]
use anyhow::Context;
use anyhow::{Result, ensure};
use async_process::{Child, Command};
use corvid_async::time::{sleep, timeout};
use corvid_protocol::wire::HostInfo;

const WAIT: Duration = Duration::from_secs(if cfg!(windows) { 20 } else { 10 });

fn command(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_corvid"));
    #[cfg(windows)]
    command.env("LOCALAPPDATA", home);
    #[cfg(not(windows))]
    command
        .env("HOME", home)
        .env("XDG_RUNTIME_DIR", home)
        .env("XDG_STATE_HOME", home.join("state"));
    command.env_remove("CORVID_RUNTIME_DIR").kill_on_drop(true);
    command
}

async fn start_daemon(home: &Path, runtime: &Path) -> Result<(Child, HostInfo)> {
    let mut daemon = command(home).arg("daemon").spawn()?;
    let host = timeout(WAIT, async {
        loop {
            ensure!(
                daemon.try_status()?.is_none(),
                "daemon exited before binding"
            );
            if let Ok(host) = corvid_client::host(runtime).await {
                return Ok::<_, anyhow::Error>(host);
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    Ok((daemon, host))
}

#[compio::test]
async fn daemon_restarts_using_existing_default_locations() -> Result<()> {
    #[cfg(windows)]
    let fixture = tempfile::tempdir()?;
    #[cfg(not(windows))]
    let fixture = tempfile::tempdir_in(std::env::home_dir().context("home directory")?)?;
    let home = fixture.path();
    #[cfg(windows)]
    let runtime = home.join("Corvid").join("runtime");
    #[cfg(target_os = "linux")]
    let runtime = home.join("corvid");
    #[cfg(target_os = "macos")]
    let runtime = {
        let boot = corvid_protocol::macos::boot_session()?;
        home.join(".corvid").join(format!("r-{}", &boot[..16]))
    };

    let (mut daemon, first) = start_daemon(home, &runtime).await?;
    let host = first;
    common::stop_daemon(&mut daemon, &runtime).await;
    let (mut second, next) = start_daemon(home, &runtime).await?;
    assert_eq!(host.host_id, next.host_id);
    assert_ne!(host.server_epoch, next.server_epoch);
    common::stop_daemon(&mut second, &runtime).await;
    Ok(())
}
