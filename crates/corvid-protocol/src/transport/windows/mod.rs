#[cfg(feature = "compio")]
mod pipe;
pub mod security;
mod storage;

#[cfg(feature = "compio")]
use std::path::Path;
#[cfg(feature = "compio")]
use std::time::Duration;

#[cfg(feature = "compio")]
use anyhow::Result;

#[cfg(feature = "compio")]
use crate::COMMAND_TIMEOUT;

#[cfg(feature = "compio")]
pub use pipe::{CompioPipeListener, child_stdio_pipe, open_compio_pipe, open_scoped};
pub use storage::{StateDirectory, check_component, require_local_acl_volume};

#[derive(Clone, Copy)]
pub enum DaemonPipe {
    Client,
    Control,
    Upgrade,
    TerminalHost,
    Hub,
    Extension,
}

impl DaemonPipe {
    #[cfg(feature = "compio")]
    fn prefix(self) -> &'static str {
        match self {
            Self::Client => "corvid-daemon-v1-client",
            Self::Control => "corvid-daemon-v1-control",
            Self::Upgrade => "corvid-daemon-v1-upgrade",
            Self::TerminalHost => "corvid-terminal-host-v1",
            Self::Hub => "corvid-hub-v1",
            Self::Extension => "corvid-extension-host-v1",
        }
    }

    #[cfg(feature = "compio")]
    fn lock_file(self) -> &'static str {
        match self {
            Self::Client => "client.pipe.lock",
            Self::Control => "control.pipe.lock",
            Self::Upgrade => "upgrade.pipe.lock",
            Self::TerminalHost => "terminal-host.pipe.lock",
            Self::Hub => "hub.pipe.lock",
            Self::Extension => "extension.pipe.lock",
        }
    }

    #[cfg(feature = "compio")]
    fn endpoint_file(self) -> &'static str {
        match self {
            Self::Client => "client.pipe",
            Self::Control => "control.pipe",
            Self::Upgrade => "upgrade.pipe",
            Self::TerminalHost => "terminal-host.pipe",
            Self::Hub => "hub.pipe",
            Self::Extension => "extension.pipe",
        }
    }

    #[cfg(feature = "compio")]
    fn bind_compio_inner(
        self,
        runtime: &StateDirectory,
        lock_timeout: Option<Duration>,
    ) -> Result<CompioPipeListener> {
        let role_lock = runtime.lock_role(self.lock_file(), lock_timeout)?;
        let instance = uuid::Uuid::new_v4().simple().to_string();
        let listener =
            CompioPipeListener::bind_scoped_with_lock(self.prefix(), &instance, role_lock)?;
        runtime.replace_private_file(self.endpoint_file(), instance.as_bytes())?;
        Ok(listener)
    }

    #[cfg(feature = "compio")]
    pub fn bind_compio(self, runtime: &StateDirectory) -> Result<CompioPipeListener> {
        self.bind_compio_inner(runtime, None)
    }

    #[cfg(feature = "compio")]
    pub fn bind_compio_with_timeout(
        self,
        runtime: &StateDirectory,
        timeout: Duration,
    ) -> Result<CompioPipeListener> {
        self.bind_compio_inner(runtime, Some(timeout))
    }

    #[cfg(feature = "compio")]
    pub async fn connect_compio(
        self,
        path: &Path,
    ) -> Result<compio::fs::named_pipe::NamedPipeClient> {
        let runtime = StateDirectory::open(path)?;
        if let Some(bytes) = runtime.read_private_file(self.endpoint_file(), 64)?
            && let Ok(raw) = std::str::from_utf8(&bytes)
        {
            let instance = raw.trim();
            if (1..=32).contains(&instance.len())
                && instance
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            {
                match compio::time::timeout(
                    COMMAND_TIMEOUT,
                    pipe::open_scoped(self.prefix(), instance),
                )
                .await?
                {
                    Ok(pipe) => return Ok(pipe),
                    Err(error)
                        if error.chain().any(|cause| {
                            cause
                                .downcast_ref::<std::io::Error>()
                                .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
                        }) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        let legacy = runtime.file_id()?;
        compio::time::timeout(COMMAND_TIMEOUT, pipe::open_scoped(self.prefix(), &legacy)).await?
    }
}

pub fn system_directory() -> anyhow::Result<std::path::PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

    let mut directory = [0u16; 1024];
    let len =
        unsafe { GetSystemDirectoryW(directory.as_mut_ptr(), directory.len() as u32) } as usize;
    anyhow::ensure!(
        (1..directory.len()).contains(&len),
        "Windows system directory is unavailable"
    );
    Ok(std::path::PathBuf::from(OsString::from_wide(
        &directory[..len],
    )))
}

#[cfg(all(test, feature = "compio"))]
mod tests {
    use super::*;
    use compio::BufResult;
    use compio::io::{AsyncReadExt, AsyncWriteExt};

    #[compio::test]
    async fn connects_to_legacy_fixed_pipe_when_endpoint_file_is_absent_or_stale() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("runtime");
        let runtime = StateDirectory::create_all(&path)?;
        let legacy_id = runtime.file_id()?;
        let mut legacy_listener =
            CompioPipeListener::bind_scoped(DaemonPipe::Control.prefix(), &legacy_id)?;

        // Case 1: control.pipe is absent -> falls back to legacy fixed pipe.
        let accept_task = compio::runtime::spawn(async move {
            for expected in [b"leg1", b"leg2"] {
                let mut server = legacy_listener.accept().await?;
                let BufResult(res, msg) = server.read_exact(vec![0u8; 4]).await;
                res?;
                assert_eq!(&msg, expected);
                let BufResult(wres, _) = server.write_all(b"okay").await;
                wres?;
            }
            Ok::<_, anyhow::Error>(legacy_listener)
        });

        let mut client1 = DaemonPipe::Control.connect_compio(&path).await?;
        let BufResult(res, _) = client1.write_all(b"leg1").await;
        res?;
        let BufResult(res, reply) = client1.read_exact(vec![0u8; 4]).await;
        res?;
        assert_eq!(&reply, b"okay");
        drop(client1);

        // Case 2: control.pipe points to a dead generation -> falls back on NotFound.
        let dead_generation = uuid::Uuid::new_v4().simple().to_string();
        runtime.replace_private_file(
            DaemonPipe::Control.endpoint_file(),
            dead_generation.as_bytes(),
        )?;
        let mut client2 = DaemonPipe::Control.connect_compio(&path).await?;
        let BufResult(res, _) = client2.write_all(b"leg2").await;
        res?;
        let BufResult(res, reply) = client2.read_exact(vec![0u8; 4]).await;
        res?;
        assert_eq!(&reply, b"okay");
        drop(client2);

        let _legacy_listener = accept_task.await.expect("legacy accept task")?;
        Ok(())
    }
}
