use std::path::Path;
#[cfg(unix)]
use std::process::Stdio;
use std::time::Duration;

#[cfg(unix)]
use anyhow::Context as _;
use async_process::{Child, Command};
use compio::runtime::fd::AsyncFd;
use corvid_async::time::{sleep, timeout};
#[cfg(unix)]
use corvid_protocol::unix::{RuntimeDir, SocketRole};
use corvid_protocol::{CompioFrameReader, CompioFrameWriter, FrameRole};

#[allow(dead_code)]
const BINARY: &str = env!("CARGO_BIN_EXE_corvid");
#[cfg(windows)]
pub const WAIT: Duration = Duration::from_secs(45);
#[cfg(not(windows))]
pub const WAIT: Duration = Duration::from_secs(8);

pub fn routing_diagnostics() -> bool {
    std::env::var_os("CORVID_TEST_ROUTING_DIAGNOSTICS").is_some_and(|value| value == "1")
}

// TODO: Remove temporary Linux routing SIGABRT diagnostics after upgrading to compio 0.20.0
// `compio-executor 0.1.4` aborts the process in `Remote::schedule` when a task is woken while a thread is already unwinding (fixed upstream in compio-rs/compio#1089 and compio-rs/compio#1095 for `compio 0.20.0`).
// Once the workspace upgrades to `compio 0.20.0` or later, remove `install_routing_panic_hook`, `write_raw_stderr`, `CORVID_TEST_ROUTING_DIAGNOSTICS`, `.github/scripts/linux-routing-backtrace.sh`, and the diagnostic overrides in `.github/workflows/checks-tui.yml` and `.github/workflows/native.yml`, then close #345.
#[allow(dead_code)]
pub fn install_routing_panic_hook() {
    static HOOK: std::sync::Once = std::sync::Once::new();

    if !routing_diagnostics() {
        return;
    }

    HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let thread = std::thread::current();
            let name = thread.name().unwrap_or("<unnamed>");
            let location = info.location().map_or_else(
                || "<unknown>".to_string(),
                |loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()),
            );
            let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = info.payload().downcast_ref::<String>() {
                s.clone()
            } else {
                "<non-string panic payload>".to_string()
            };
            let backtrace = std::backtrace::Backtrace::capture();
            let message = format!(
                "[routing panic] thread={name} location={location}: {payload}\n{backtrace}\n"
            );
            write_raw_stderr(message.as_bytes());
            previous(info);
        }));
    });
}

#[allow(dead_code)]
#[cfg(unix)]
fn write_raw_stderr(mut bytes: &[u8]) {
    while !bytes.is_empty() {
        // SAFETY: `STDERR_FILENO` is a valid file descriptor and `bytes` is a valid
        // initialized byte slice for the duration of the syscall.
        let written = unsafe {
            nix::libc::write(nix::libc::STDERR_FILENO, bytes.as_ptr().cast(), bytes.len())
        };
        if written > 0 {
            bytes = &bytes[written as usize..];
        } else if written == -1
            && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
        {
            continue;
        } else {
            break;
        }
    }
}

#[allow(dead_code)]
#[cfg(not(unix))]
fn write_raw_stderr(bytes: &[u8]) {
    eprint!("{}", String::from_utf8_lossy(bytes));
}

#[allow(dead_code)]
pub fn command(runtime: &Path) -> Command {
    let mut command = Command::new(BINARY);
    command.arg("--runtime-dir").arg(runtime).kill_on_drop(true);
    command.env("CORVID_VIEW_STATE_DIR", runtime.join("client-views"));
    command
}

#[allow(dead_code)]
pub async fn daemon(runtime: &Path, state: &Path) -> Child {
    start_daemon(command(runtime), runtime, state).await
}

#[allow(dead_code)]
pub async fn start_daemon(mut command: Command, runtime: &Path, state: &Path) -> Child {
    command.arg("daemon").arg("--state-dir").arg(state);
    wait_for_daemon(command.spawn().unwrap(), runtime).await
}

#[allow(dead_code)]
pub async fn wait_for_daemon(mut daemon: Child, runtime: &Path) -> Child {
    let pid = daemon.id();
    if routing_diagnostics() {
        eprintln!("daemon pid={pid} starting, runtime={}", runtime.display());
    }
    timeout(WAIT, async {
        loop {
            if let Some(status) = daemon.try_status().unwrap() {
                panic!("daemon pid={pid} exited during startup: {status}");
            }
            #[cfg(unix)]
            if let Ok(directory) = RuntimeDir::open(runtime)
                && corvid_client::ping(runtime).await.is_ok()
                && directory.connect(SocketRole::Client).await.is_ok()
            {
                break;
            }
            #[cfg(windows)]
            if corvid_client::ping(runtime).await.is_ok()
                && corvid_protocol::windows::DaemonPipe::Client
                    .connect_compio(runtime)
                    .await
                    .is_ok()
            {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|error| panic!("daemon pid={pid} did not become ready: {error}"));
    if routing_diagnostics() {
        eprintln!("daemon pid={pid} ready");
    }
    daemon
}

#[allow(dead_code)]
pub async fn stop_daemon(daemon: &mut Child, runtime: &Path) {
    let _ = daemon.kill();
    let _ = daemon.status().await;
    #[cfg(windows)]
    {
        let _ = timeout(WAIT, async {
            loop {
                match corvid_protocol::windows::StateDirectory::open(runtime) {
                    Ok(dir) => match dir.lock_instance() {
                        Ok(lock) => {
                            drop(lock);
                            break;
                        }
                        Err(error)
                            if error.downcast_ref::<std::io::Error>().is_some_and(|io| {
                                io.raw_os_error()
                                    == Some(
                                        windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION
                                            as i32,
                                    )
                            }) => {}
                        Err(_) => break,
                    },
                    Err(error)
                        if error
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
                    {
                        break;
                    }
                    Err(_) => break,
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
    }
    #[cfg(not(windows))]
    let _ = runtime;
}

#[cfg(unix)]
pub type RelayPipe = AsyncFd<std::os::fd::OwnedFd>;
#[cfg(windows)]
pub type RelayPipe = AsyncFd<std::os::windows::io::OwnedHandle>;

#[allow(dead_code)]
pub fn temp_fixture_dir() -> anyhow::Result<tempfile::TempDir> {
    #[cfg(unix)]
    {
        let home = std::env::home_dir().context("fixture needs a private home directory")?;
        Ok(tempfile::tempdir_in(home)?)
    }
    #[cfg(windows)]
    {
        Ok(tempfile::tempdir()?)
    }
}

#[allow(dead_code)]
pub async fn spawn_relay(
    mut cmd: Command,
    write_role: FrameRole,
    read_role: FrameRole,
) -> anyhow::Result<(
    Child,
    CompioFrameWriter<RelayPipe>,
    CompioFrameReader<RelayPipe>,
)> {
    #[cfg(unix)]
    {
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
        let stdin = AsyncFd::new(std::os::fd::OwnedFd::try_from(child.stdin.take().unwrap())?)?;
        let stdout = AsyncFd::new(std::os::fd::OwnedFd::try_from(
            child.stdout.take().unwrap(),
        )?)?;
        let writer = CompioFrameWriter::start(stdin, write_role).await?;
        let reader = CompioFrameReader::start(stdout, read_role).await?;
        Ok((child, writer, reader))
    }
    #[cfg(windows)]
    {
        let (stdin, child_stdin) = corvid_protocol::windows::child_stdio_pipe(true).await?;
        let (stdout, child_stdout) = corvid_protocol::windows::child_stdio_pipe(false).await?;
        let child = cmd.stdin(child_stdin).stdout(child_stdout).spawn()?;
        let writer = CompioFrameWriter::start(stdin, write_role).await?;
        let reader = CompioFrameReader::start(stdout, read_role).await?;
        Ok((child, writer, reader))
    }
}
