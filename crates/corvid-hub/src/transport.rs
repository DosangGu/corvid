use std::path::Path;

use anyhow::Result;
use compio::runtime::CancelToken;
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
    #[cfg(windows)]
    {
        use compio::runtime::FutureExt as _;

        loop {
            if cancel.is_cancelled() {
                return Ok(());
            }
            let mut accept = std::pin::pin!(listener.accept().with_cancel(cancel.clone()));
            corvid_async::select! {
                _ = cancel.clone().wait() => {
                    // Allow the cancelled IOCP ConnectNamedPipe op to settle so
                    // the underlying pipe handle is released before returning.
                    let _ = compio::time::timeout(
                        std::time::Duration::from_millis(500),
                        &mut accept,
                    )
                    .await;
                    return Ok(());
                }
                accepted = &mut accept => match accepted {
                    Ok(stream) => on_accept(stream),
                    Err(_) if cancel.is_cancelled() => return Ok(()),
                    Err(error) => return Err(error),
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        loop {
            if cancel.is_cancelled() {
                return Ok(());
            }
            let stream = corvid_async::select! {
                _ = cancel.clone().wait() => return Ok(()),
                accepted = listener.accept() => accepted?,
            };
            on_accept(stream);
        }
    }
}
