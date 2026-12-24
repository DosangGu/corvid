use std::sync::Arc;
use std::time::Duration;

use corvid_async::time::timeout;
use corvid_async::{mpsc, oneshot};
use corvid_client::{ControlEndpoint, InteractiveConnection};
use corvid_protocol::wire::envelope::Body;

use super::daemon::connect::envelope;
use super::model::Destination;

type ParkedLink = (Destination, ControlEndpoint, InteractiveConnection);

enum ParkedCommand {
    Insert(Box<ParkedLink>),
    Take {
        destination: Destination,
        host: Option<String>,
        epoch: Option<String>,
        reply: oneshot::Sender<Option<ParkedLink>>,
    },
    Clear(oneshot::Sender<()>),
}

#[derive(Clone, Default)]
pub struct ParkedConnections(Arc<std::sync::OnceLock<mpsc::Sender<ParkedCommand>>>);

impl ParkedConnections {
    pub(super) fn start(&self, runtime: &corvid_async::task::SharedWorker) {
        self.0.get_or_init(|| {
            let (sender, mut incoming) = mpsc::channel(8);
            runtime.spawn(async move {
                let mut links: Vec<ParkedLink> = Vec::new();
                while let Some(command) = incoming.recv().await {
                    match command {
                        ParkedCommand::Insert(link) => {
                            links.retain(|(destination, _, _)| *destination != link.0);
                            if links.len() == 8 {
                                links.remove(0);
                            }
                            links.push(*link);
                        }
                        ParkedCommand::Take {
                            destination,
                            host,
                            epoch,
                            reply,
                        } => {
                            let index = links.iter().position(|(key, _, link)| {
                                *key == destination
                                    && host
                                        .as_deref()
                                        .is_none_or(|host| host == link.session().host_id)
                                    && epoch
                                        .as_deref()
                                        .is_none_or(|epoch| epoch == link.session().server_epoch)
                            });
                            let _ = reply.send(index.map(|index| links.remove(index)));
                        }
                        ParkedCommand::Clear(reply) => {
                            links.clear();
                            let _ = reply.send(());
                        }
                    }
                }
            });
            sender
        });
    }

    pub(super) async fn insert(
        &self,
        destination: Destination,
        endpoint: ControlEndpoint,
        link: InteractiveConnection,
    ) {
        if let Some(sender) = self.0.get() {
            let _ = sender
                .send(ParkedCommand::Insert(Box::new((
                    destination,
                    endpoint,
                    link,
                ))))
                .await;
        }
    }

    pub(super) async fn take(
        &self,
        destination: &Destination,
        host: Option<&str>,
        epoch: Option<&str>,
    ) -> Option<(ControlEndpoint, InteractiveConnection)> {
        let (reply, result) = oneshot::channel();
        self.0
            .get()?
            .send(ParkedCommand::Take {
                destination: destination.clone(),
                host: host.map(str::to_owned),
                epoch: epoch.map(str::to_owned),
                reply,
            })
            .await
            .ok()?;
        let (_, endpoint, mut link) = result.await.ok()??;
        let alive = Box::pin(timeout(Duration::from_millis(750), async {
            let id = link
                .send(Body::Ping(corvid_protocol::wire::Ping {}))
                .await?;
            let frame = link.receive().await?;
            let (reply_id, body) = envelope(&link, frame)?;
            Ok::<_, anyhow::Error>(reply_id == Some(id) && matches!(body, Body::Pong(_)))
        }))
        .await;
        matches!(alive, Ok(Ok(true))).then_some((endpoint, link))
    }

    pub fn clear(&self) {
        if let Some(sender) = self.0.get() {
            let (reply, result) = oneshot::channel();
            if sender.send_blocking(ParkedCommand::Clear(reply)).is_ok() {
                let _ = result.blocking_recv();
            }
        }
    }
}
