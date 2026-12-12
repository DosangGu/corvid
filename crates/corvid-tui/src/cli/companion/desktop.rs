use std::env;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use async_process::Command;
use corvid_companion::launch::{DesktopStartup, prepare_desktop};

pub(crate) async fn open(instance: &str, state: &Path, alias: Option<String>) -> Result<()> {
    let cli = env::current_exe()?;
    let desktop = corvid_update::layout::for_executable(&cli)?.desktop();
    let mut command = if desktop.is_file() {
        let mut command = Command::new(desktop);
        // Desktop opens a local terminal by default and accepts an explicit SSH alias.
        command.arg("--state-dir").arg(state);
        if let Some(alias) = alias {
            command.arg("--ssh-alias").arg(alias);
        }
        command
    } else {
        match prepare_desktop(instance, state, alias.as_deref()).await? {
            DesktopStartup::NeedsHost => {
                bail!("first use requires an OpenSSH alias: corvid companion open work-host")
            }
            DesktopStartup::Reuse(_) | DesktopStartup::Start(_) => {}
        }
        let deck = corvid_update::layout::agent_deck_executable(&cli)?;
        ensure!(
            deck.is_file(),
            "Corvid Desktop and Agent Deck executables were not found alongside corvid"
        );
        let mut command = Command::new(deck);
        command.arg("--state-dir").arg(state);
        command
    };
    command.args(["--pipe-instance", instance]);
    corvid_async::select! {
        result = show(command) => result,
        result = super::native_shutdown_signal() => result.map_err(Into::into),
    }
}

async fn show(mut command: Command) -> Result<()> {
    let mut app = command
        .kill_on_drop(true)
        .spawn()
        .context("opening Corvid Desktop")?;
    let status = app.status().await.context("waiting for Corvid Desktop")?;
    ensure!(status.success(), "Corvid Desktop exited with {status}");
    Ok(())
}
