use std::future::Future;
use std::thread;
use std::time::Duration;

use anyhow::Result;
use compio::runtime::{Runtime, spawn};
use compio::time::{sleep, timeout};
use corvid_async::{mpsc, oneshot, watch};
use corvid_client::ControlEndpoint;
use corvid_protocol::COMMAND_TIMEOUT;
use corvid_protocol::wire::PresentationChanged;
use corvid_protocol::wire::envelope::Body;
use futures_util::stream::{FuturesUnordered, StreamExt};

use super::{Call, IDLE_TIMEOUT, MAX_PEERS, PresentationAddress, Store};

pub(super) async fn run(
    runtime: &PresentationAddress,
    store: Store,
    endpoint: ControlEndpoint,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    let runtime = runtime.to_owned();
    let (stop, stopped) = oneshot::channel::<()>();
    let (send_result, mut worker) = oneshot::channel();
    thread::Builder::new()
        .name("corvid-companion".into())
        .spawn(move || {
            let result = Runtime::new()
                .map_err(anyhow::Error::from)
                .and_then(|executor| {
                    executor.block_on(super::serve_runtime(
                        &runtime,
                        store,
                        endpoint,
                        async move {
                            let _ = stopped.await;
                        },
                    ))
                });
            let _ = send_result.send(result);
        })?;
    corvid_async::select! {
        result = &mut worker => result?,
        () = shutdown => {
            drop(stop);
            worker.await?
        }
    }
}

type Listener = corvid_protocol::local::LocalListener;
type Stream = corvid_protocol::local::LocalServerStream;

pub(super) async fn accept(
    listener: &Listener,
    calls: mpsc::Sender<Call>,
    changes: watch::Receiver<u64>,
    host: &str,
    epoch: &str,
) -> Result<()> {
    let mut peers = FuturesUnordered::new();
    let mut incoming = std::pin::pin!(listener.accept());
    loop {
        corvid_async::select! {
            result = &mut incoming => {
                incoming.set(listener.accept());
                match result {
                    Ok(stream) if peers.len() < MAX_PEERS => {
                        peers.push(spawn(serve(stream, calls.clone(), changes.clone(), host.to_owned(), epoch.to_owned())));
                    }
                    Ok(_) => {}
                    Err(_) => sleep(Duration::from_millis(25)).await,
                }
            }
            result = peers.next() if !peers.is_empty() => {
                if matches!(result, Some(Ok(Ok(true)))) {
                    return Ok(());
                }
            }
        }
    }
}

async fn serve(
    stream: Stream,
    calls: mpsc::Sender<Call>,
    mut changes: watch::Receiver<u64>,
    host: String,
    epoch: String,
) -> Result<bool> {
    let mut options = corvid_protocol::local::AcceptOptions::new(
        corvid_protocol::PeerRole::Presentation,
        &host,
        &epoch,
        super::CAPABILITIES,
    );
    options.daemon_version = Some(env!("CARGO_PKG_VERSION"));
    let accepted = corvid_protocol::local::accept_session(stream, options).await?;
    let session = accepted.session;
    let mut reader = accepted.reader;
    let mut writer = accepted.writer;
    while let Some(mut request) = timeout(IDLE_TIMEOUT, reader.next_envelope()).await?? {
        let (body, stop) = match session.validate_request(&request) {
            Ok(Body::WaitPresentationChange(wait)) => {
                let after = wait.after_revision;
                let current = *changes.borrow_and_update();
                let revision = if current > after {
                    current
                } else {
                    let _ = timeout(
                        super::WATCH_WAIT_TIMEOUT,
                        changes.wait_for(|revision| *revision > after),
                    )
                    .await;
                    *changes.borrow_and_update()
                };
                (
                    Body::PresentationChanged(PresentationChanged { revision }),
                    false,
                )
            }
            _ => super::reply(&session, &calls, &mut request).await,
        };
        let reply = session.envelope(request.request_id, body);
        timeout(COMMAND_TIMEOUT, writer.envelope(&reply)).await??;
        if stop {
            return Ok(true);
        }
    }
    Ok(false)
}
