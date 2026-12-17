use std::path::Path;

use anyhow::Result;
use compio::runtime::{CancelToken, FutureExt as _};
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
    cancel: &CancelToken,
    mut on_accept: impl FnMut(ServerStream),
) -> Result<()> {
    loop {
        if cancel.is_cancelled() {
            return Ok(());
        }
        match listener.accept().with_cancel(cancel.clone()).await {
            Ok(stream) => on_accept(stream),
            Err(_) if cancel.is_cancelled() => return Ok(()),
            Err(error) => return Err(error),
        }
    }
}
