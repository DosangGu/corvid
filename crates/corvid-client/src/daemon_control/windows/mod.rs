mod process;

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use corvid_async::time::{sleep, sleep_until, timeout_at};
use corvid_protocol::windows::StateDirectory;
use corvid_protocol::{COMMAND_TIMEOUT, HANDOFF_TIMEOUT};
use uuid::Uuid;
use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;

use self::process::DaemonProcess;
use super::state_path;
use super::upgrade::{
    ManagedUpgradeOps, daemon_needs_upgrade, daemon_ready, run_managed_upgrade,
    validate_staged_binary, verify_replacement,
};
use crate as corvid_client;
use crate::UpgradeTarget;

pub const STARTUP_TIMEOUT: Duration = Duration::from_secs(8);
const STARTUP_POLL: Duration = Duration::from_millis(50);

pub async fn upgrade(
    runtime: &Path,
    desktop: bool,
    resolve: impl FnOnce() -> Result<PathBuf>,
) -> Result<()> {
    let directory = StateDirectory::create_all(runtime)?;
    let _startup = lock_startup(&directory, Instant::now() + COMMAND_TIMEOUT).await?;
    let executable = resolve()?;
    let target = stop_for_upgrade(runtime, &directory, None).await?;
    let state = target.as_ref().map_or_else(
        || state_path(None),
        |target| Ok(target.state_directory.clone()),
    )?;
    let managed = executable.starts_with(state.join("daemon-bin"));
    start_daemon(
        runtime,
        &directory,
        &state,
        false,
        desktop.then_some("desktop-daemon.exe"),
        executable,
        Instant::now() + STARTUP_TIMEOUT,
    )
    .await?;
    verify_replacement(runtime, target.as_ref()).await?;
    if managed {
        let _ = corvid_update::daemon::prune_older_versions(&state, env!("CARGO_PKG_VERSION"));
    }
    Ok(())
}

pub async fn daemon_image(runtime: &Path) -> Result<PathBuf> {
    Ok(DaemonProcess::open(runtime).await?.image_path()?)
}

pub async fn desktop_handoff(
    runtime: &Path,
    host_id: Uuid,
    epoch: Uuid,
    resolve: impl FnOnce() -> Result<PathBuf>,
) -> Result<()> {
    let directory = StateDirectory::open(runtime)?;
    let _startup = lock_startup(&directory, Instant::now() + COMMAND_TIMEOUT).await?;
    let executable = resolve()?;
    let packaged =
        corvid_update::Installation::at(&executable).is_ok_and(|install| install.root.is_some());
    let previous = DaemonProcess::open(runtime).await?;
    let previous_image = previous.image_path()?;
    // Stage in the other slot so the running executable stays available for rollback.
    let alternate = "desktop-daemon-replacement.exe";
    let name = if previous_image.file_name() == Some(std::ffi::OsStr::new(alternate)) {
        "desktop-daemon.exe"
    } else {
        alternate
    };
    let next_image = if packaged {
        executable
    } else {
        directory.replace_private_file(name, &std::fs::read(executable)?)?;
        runtime.join(name)
    };
    let target = corvid_client::prepare_daemon_handoff(runtime, host_id, epoch).await?;
    wait_for_upgrade_shutdown(&directory, &previous).await?;
    let state = &target.state_directory;
    if let Err(error) = start_image(&next_image, runtime, state, false).await {
        start_image(&previous_image, runtime, state, false)
            .await
            .context("restarting the previous daemon after the Desktop update failed")?;
        return Err(error);
    }
    verify_replacement(runtime, Some(&target)).await
}

async fn stop_for_upgrade(
    runtime: &Path,
    directory: &StateDirectory,
    expected_host: Option<Uuid>,
) -> Result<Option<UpgradeTarget>> {
    if !daemon_needs_upgrade(runtime).await? {
        return Ok(None);
    }
    let previous = DaemonProcess::open(runtime).await?;
    let target = corvid_client::prepare_daemon_upgrade(runtime, expected_host).await?;
    wait_for_upgrade_shutdown(directory, &previous).await?;
    Ok(Some(target))
}

async fn wait_for_upgrade_shutdown(
    directory: &StateDirectory,
    previous: &DaemonProcess,
) -> Result<()> {
    corvid_async::time::timeout(HANDOFF_TIMEOUT, async {
        loop {
            if previous.exit_code()?.is_none() {
                sleep(STARTUP_POLL).await;
                continue;
            }
            match directory.lock_instance() {
                Ok(lock) => {
                    drop(lock);
                    return Ok(());
                }
                Err(error) if sharing_violation(&error) => sleep(STARTUP_POLL).await,
                Err(error) => return Err(error),
            }
        }
    })
    .await
    .context("waiting for the previous Windows daemon to stop")?
}

fn sharing_violation(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|error| error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32))
}

async fn lock_startup(directory: &StateDirectory, deadline: Instant) -> Result<std::fs::File> {
    timeout_at(deadline, async {
        loop {
            match directory.lock_startup() {
                Ok(lock) => return Ok(lock),
                Err(error) if sharing_violation(&error) => sleep(STARTUP_POLL).await,
                Err(error) => return Err(error),
            }
        }
    })
    .await
    .context("waiting for exclusive Windows daemon startup")?
}

struct WindowsManagedUpgrade<'a> {
    runtime: &'a Path,
    directory: &'a StateDirectory,
    installation: &'a StateDirectory,
    executable: PathBuf,
    image: Vec<u8>,
    previous: Option<Vec<u8>>,
    previous_running: Option<PathBuf>,
    state: PathBuf,
    ssh: bool,
}

impl ManagedUpgradeOps for WindowsManagedUpgrade<'_> {
    async fn stop_for_upgrade(
        &mut self,
        expected_host: Option<Uuid>,
    ) -> Result<Option<UpgradeTarget>> {
        let target = stop_for_upgrade(self.runtime, self.directory, expected_host).await?;
        if let Some(ref target) = target {
            self.state = target.state_directory.clone();
        }
        Ok(target)
    }

    async fn publish_staged(&mut self) -> Result<()> {
        let _instance = self.directory.lock_instance()?;
        self.installation
            .replace_private_file(corvid_update::daemon::EXECUTABLE, &self.image)
    }

    async fn start_new(&mut self, _target: Option<&UpgradeTarget>) -> Result<()> {
        // The published image is used for the new daemon, while this helper remains staged.
        start_image(&self.executable, self.runtime, &self.state, self.ssh)
            .await
            .context("starting the updated managed Windows daemon")
    }

    async fn rollback(&mut self) -> Result<()> {
        let _instance = self.directory.lock_instance()?;
        if let Some(ref prev_bytes) = self.previous {
            self.installation
                .replace_private_file(corvid_update::daemon::EXECUTABLE, prev_bytes)?;
        } else {
            let _ = std::fs::remove_file(&self.executable);
        }
        Ok(())
    }

    async fn restart_previous(&mut self, target: Option<&UpgradeTarget>) -> Result<()> {
        if target.is_some()
            && let Some(ref prev_exe) = self.previous_running
            && prev_exe.is_file()
        {
            start_image(prev_exe, self.runtime, &self.state, self.ssh)
                .await
                .context("restarting the previous Windows daemon after the update failed")?;
        }
        Ok(())
    }

    async fn verify(&mut self, target: Option<&UpgradeTarget>) -> Result<()> {
        verify_replacement(self.runtime, target).await
    }
}

pub async fn upgrade_managed(
    runtime: &Path,
    previous_version: &str,
    expected_host: Option<Uuid>,
    ssh: bool,
) -> Result<()> {
    let own_version = env!("CARGO_PKG_VERSION");
    let staged = std::env::current_exe()?;
    let state_dir = state_path(None)?;
    let store = state_dir.join("daemon-bin");
    let install_dir = corvid_update::daemon::install_directory(&state_dir, own_version)?;
    validate_staged_binary(&staged, &install_dir, ".corvidd-")?;
    let _store_dir = StateDirectory::open(&store)?;
    let installation = StateDirectory::open(&install_dir)?;
    let directory = StateDirectory::create_all(runtime)?;
    let _startup = lock_startup(&directory, Instant::now() + COMMAND_TIMEOUT).await?;
    super::verify_managed_upgrade(runtime, &state_dir, own_version, previous_version).await?;

    let image = std::fs::read(&staged).context("reading the staged Corvid binary")?;
    let previous =
        installation.read_private_file(corvid_update::daemon::EXECUTABLE, 64 * 1024 * 1024)?;
    let previous_running = match DaemonProcess::open(runtime).await {
        Ok(process) => process.image_path().ok(),
        Err(_) => None,
    };
    let mut ops = WindowsManagedUpgrade {
        runtime,
        directory: &directory,
        installation: &installation,
        executable: install_dir.join(corvid_update::daemon::EXECUTABLE),
        image,
        previous,
        previous_running,
        state: state_path(None)?,
        ssh,
    };
    run_managed_upgrade(&mut ops, expected_host, &state_dir).await?;
    let _ = corvid_update::daemon::prune_older_versions(&state_dir, own_version);
    Ok(())
}

pub async fn ensure(
    runtime: &Path,
    state: &Path,
    ssh: bool,
    desktop_image: Option<&str>,
    resolve: impl FnOnce() -> Result<PathBuf>,
) -> Result<()> {
    let directory = StateDirectory::create_all(runtime)?;
    let wait_deadline = Instant::now() + STARTUP_TIMEOUT;
    let _startup = lock_startup(&directory, wait_deadline).await?;
    // Separate waiting for a retiring/initializing instance from the new
    // daemon's own startup budget so lock contention cannot starve launch.
    while Instant::now() < wait_deadline {
        match directory.lock_instance() {
            Ok(instance) => {
                drop(instance);
                return start_daemon(
                    runtime,
                    &directory,
                    state,
                    ssh,
                    desktop_image,
                    resolve()?,
                    Instant::now() + STARTUP_TIMEOUT,
                )
                .await;
            }
            Err(error) if sharing_violation(&error) => {}
            Err(error) => return Err(error),
        }
        if probe(runtime, wait_deadline).await? {
            return Ok(());
        }
        sleep_until(wait_deadline.min(Instant::now() + STARTUP_POLL)).await;
    }
    bail!(
        "Windows daemon instance held its lock without answering the control pipe before the startup deadline"
    )
}

async fn start_daemon(
    runtime: &Path,
    directory: &StateDirectory,
    state: &Path,
    ssh: bool,
    desktop_image: Option<&str>,
    mut executable: PathBuf,
    deadline: Instant,
) -> Result<()> {
    if let Some(name) = desktop_image
        && !corvid_update::Installation::at(&executable).is_ok_and(|install| install.root.is_some())
    {
        // Keep the detached daemon from locking the GUI binary across rebuilds.
        let image = std::fs::read(&executable).context("reading the Desktop daemon image")?;
        directory.replace_private_file(name, &image)?;
        executable = runtime.join(name);
    }
    start_image_before(&executable, runtime, state, ssh, deadline).await
}

async fn start_image(executable: &Path, runtime: &Path, state: &Path, ssh: bool) -> Result<()> {
    start_image_before(
        executable,
        runtime,
        state,
        ssh,
        Instant::now() + STARTUP_TIMEOUT,
    )
    .await
}

async fn start_image_before(
    executable: &Path,
    runtime: &Path,
    state: &Path,
    ssh: bool,
    deadline: Instant,
) -> Result<()> {
    ensure!(
        Instant::now() < deadline,
        "Windows daemon startup deadline elapsed before launch"
    );
    let child = DaemonProcess::spawn(executable, runtime, state, ssh)
        .context("starting the Windows Corvid daemon")?;
    let result = wait_for_daemon(runtime, &child, deadline).await;
    if result.is_err() {
        child.terminate();
    }
    result
}

async fn wait_for_daemon(runtime: &Path, child: &DaemonProcess, deadline: Instant) -> Result<()> {
    loop {
        if let Some(exit_code) = child.exit_code()? {
            return Err(super::DaemonStartupExited { exit_code }.into());
        }
        if probe(runtime, deadline).await? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!(
                "the launched Windows daemon did not answer the control pipe before the startup deadline"
            );
        }
        sleep_until(deadline.min(Instant::now() + STARTUP_POLL)).await;
    }
}

pub async fn probe(runtime: &Path, deadline: Instant) -> Result<bool> {
    let limit = deadline.min(Instant::now() + STARTUP_POLL * 4);
    match timeout_at(limit, daemon_ready(runtime)).await {
        Ok(Err(error)) if error.is::<compio::time::Elapsed>() => Ok(false),
        Ok(result) => result,
        Err(_) => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        PROCESS_TERMINATE,
    };

    use super::*;

    #[compio::test]
    async fn windows_managed_upgrade_publish_and_rollback_restore_or_remove_binary() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("runtime");
        let install = dir.path().join("install");
        let state = dir.path().join("state");
        let directory = StateDirectory::create_all(&runtime).unwrap();
        let installation = StateDirectory::create_all(&install).unwrap();
        let exe_path = install.join(corvid_update::daemon::EXECUTABLE);

        // Case 1: previous binary exists -> publish overwrites, rollback restores previous bytes.
        let mut ops_restore = WindowsManagedUpgrade {
            runtime: &runtime,
            directory: &directory,
            installation: &installation,
            executable: exe_path.clone(),
            image: b"new-daemon-image".to_vec(),
            previous: Some(b"old-daemon-image".to_vec()),
            previous_running: None,
            state: state.clone(),
            ssh: false,
        };
        ops_restore.publish_staged().await.unwrap();
        assert_eq!(std::fs::read(&exe_path).unwrap(), b"new-daemon-image");
        ops_restore.rollback().await.unwrap();
        assert_eq!(std::fs::read(&exe_path).unwrap(), b"old-daemon-image");

        // Case 2: previous is None -> rollback removes executable.
        let mut ops_remove = WindowsManagedUpgrade {
            runtime: &runtime,
            directory: &directory,
            installation: &installation,
            executable: exe_path.clone(),
            image: b"staged-only".to_vec(),
            previous: None,
            previous_running: None,
            state: state.clone(),
            ssh: false,
        };
        ops_remove.publish_staged().await.unwrap();
        assert!(exe_path.is_file());
        ops_remove.rollback().await.unwrap();
        assert!(!exe_path.exists());

        // restart_previous is a no-op when target is None.
        ops_remove.restart_previous(None).await.unwrap();

        // restart_previous reports context when target is Some and previous exe exits immediately.
        let cmd_exe = std::env::var_os("COMSPEC")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32\cmd.exe"));
        ops_remove.previous_running = Some(cmd_exe);
        let target = UpgradeTarget {
            state_directory: state,
            host_id: Uuid::new_v4().to_string(),
            server_epoch: Uuid::new_v4().to_string(),
        };
        let err = ops_remove
            .restart_previous(Some(&target))
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("restarting the previous Windows daemon"),
            "unexpected restart_previous error: {err:#}"
        );
    }

    #[compio::test]
    async fn start_image_before_and_wait_for_daemon_enforce_deadline_and_terminate_unresponsive_process()
     {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("runtime");
        let state = dir.path().join("state");
        StateDirectory::create_all(&runtime).unwrap();

        let cmd_exe = std::env::var_os("COMSPEC")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32\cmd.exe"));

        // Past deadline fails before launch.
        let past = Instant::now() - Duration::from_secs(1);
        let err = start_image_before(&cmd_exe, &runtime, &state, false, past)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("deadline elapsed"),
            "unexpected past deadline error: {err}"
        );

        // Immediate exit fails with exit status context.
        let err = start_image_before(
            &cmd_exe,
            &runtime,
            &state,
            false,
            Instant::now() + Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("exited during startup"),
            "unexpected immediate exit error: {err}"
        );

        // Unresponsive running process times out and terminate() kills it cleanly.
        let child = Command::new("ping.exe")
            .args(["-n", "30", "127.0.0.1"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn ping");
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE,
                0,
                child.id(),
            )
        };
        assert!(!handle.is_null());
        drop(child);
        let proc = DaemonProcess(unsafe { OwnedHandle::from_raw_handle(handle) });
        let err = wait_for_daemon(&runtime, &proc, Instant::now() + Duration::from_millis(250))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("did not answer the control pipe"),
            "unexpected wait_for_daemon error: {err}"
        );
        proc.terminate();
        assert_eq!(proc.exit_code().unwrap(), Some(1));
    }
}
