use std::path::Path;

use anyhow::Result;
use corvid_protocol::local::{
    LocalClientStream, LocalListener, LocalRole, LocalServerStream, connect_runtime,
};

pub type ServerStream = LocalServerStream;
pub type ClientStream = LocalClientStream;

pub async fn connect(runtime_dir: &Path) -> Result<ClientStream> {
    connect_runtime(runtime_dir, LocalRole::Hub).await
}

pub async fn bind(runtime_dir: &Path) -> Result<LocalListener> {
    LocalListener::bind_runtime(runtime_dir, LocalRole::Hub).await
}

pub async fn accept_loop(
    listener: &LocalListener,
    stop: async_channel::Receiver<()>,
    ready: Option<async_channel::Sender<()>>,
    mut on_accept: impl FnMut(ServerStream),
) -> Result<()> {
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
