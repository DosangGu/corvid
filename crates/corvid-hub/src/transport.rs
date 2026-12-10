use std::path::Path;

use anyhow::Result;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub type ServerStream = compio::net::UnixStream;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub type ClientStream = compio::net::UnixStream;

#[cfg(windows)]
pub type ServerStream = compio::runtime::fd::AsyncFd<std::os::windows::io::OwnedHandle>;
#[cfg(windows)]
pub type ClientStream = compio::fs::named_pipe::NamedPipeClient;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub struct HubRuntime(corvid_protocol::unix::RuntimeDir);

#[cfg(windows)]
pub struct HubRuntime(corvid_protocol::windows::StateDirectory);

impl HubRuntime {
    pub fn create_all(path: &Path) -> Result<Self> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            Ok(Self(corvid_protocol::unix::RuntimeDir::create_all(path)?))
        }
        #[cfg(windows)]
        {
            Ok(Self(corvid_protocol::windows::StateDirectory::create_all(
                path,
            )?))
        }
    }
}

pub async fn connect(runtime_dir: &Path) -> Result<ClientStream> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        corvid_protocol::unix::RuntimeDir::open(runtime_dir)?
            .connect_compio(corvid_protocol::unix::SocketRole::Hub)
            .await
    }
    #[cfg(windows)]
    {
        corvid_protocol::windows::DaemonPipe::Hub
            .connect_compio(runtime_dir)
            .await
    }
}

pub async fn accept_loop(
    runtime: &HubRuntime,
    stop: async_channel::Receiver<()>,
    ready: Option<async_channel::Sender<()>>,
    mut on_accept: impl FnMut(ServerStream),
) -> Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let instance = runtime.0.lock_instance()?;
        let listener = instance
            .bind_compio(corvid_protocol::unix::SocketRole::Hub)
            .await?;
        if let Some(tx) = ready {
            let _ = tx.try_send(());
        }
        loop {
            let stream = corvid_async::select! {
                _ = stop.recv() => break,
                accepted = listener.accept() => accepted?,
            };
            let Some(stream) = stream else {
                continue;
            };
            on_accept(stream);
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        let _instance = runtime.0.lock_instance()?;
        let mut listener = corvid_protocol::windows::DaemonPipe::Hub.bind_compio(&runtime.0)?;
        if let Some(tx) = ready {
            let _ = tx.try_send(());
        }
        loop {
            let stream = corvid_async::select! {
                _ = stop.recv() => break,
                accepted = listener.accept() => accepted?,
            };
            on_accept(stream);
        }
        Ok(())
    }
}
