use std::sync::{Arc, Mutex};

use crate::app::signal::UiSignal;
use anyhow::{Context, Result, ensure};
use corvid_agent_deck_ui::standalone::connection::{self, CAPABILITY, LIFECYCLE_CAPABILITY, Peer};
use corvid_async::mpsc;
use corvid_async::time::{Instant, timeout};
use corvid_presentation::ipc::Completion;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    AgentDeckOpened, FocusDesktopAgent, PluginRetired, PluginSurfaceOpened, PresentedRunKey,
};
use corvid_protocol::{
    COMMAND_TIMEOUT, EXTENSION_HOST_CAPABILITY, PeerRole, ProtocolFault, accept_hello_with_profiles,
};
use uuid::Uuid;

#[derive(Clone)]
struct Target {
    generation: Uuid,
    pid: u32,
    requests: mpsc::Sender<(Uuid, PresentedRunKey)>,
}

#[derive(Clone, Default)]
pub(crate) struct DesktopLink(Arc<Mutex<Option<Target>>>);

#[derive(Clone)]
pub(crate) struct Scope {
    pub host: Uuid,
    pub controller: Uuid,
    pub epoch: Uuid,
    pub completed: mpsc::Sender<Completion>,
    pub ctx: UiSignal,
}

struct Exchange {
    scope: Scope,
    generation: Uuid,
    pending: Option<(Uuid, Instant)>,
}

impl DesktopLink {
    pub fn connected(&self) -> bool {
        self.0
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|target| !target.requests.is_closed())
    }

    pub fn focus(&self, id: Uuid, run: PresentedRunKey) -> bool {
        let target = self.0.lock().unwrap().clone();
        let Some(target) = target else {
            return false;
        };
        #[cfg(windows)]
        if target.pid != 0 {
            // The private pipe supplies the peer PID; labels cannot redirect it.
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(target.pid);
            }
        }
        #[cfg(not(windows))]
        let _ = target.pid;
        target.requests.try_send((id, run)).is_ok()
    }

    pub async fn serve(&self, peer: Peer, scope: Scope) -> Result<()> {
        let mut exchange = Exchange {
            scope,
            generation: Uuid::new_v4(),
            pending: None,
        };
        let result = self.exchange(peer, &mut exchange).await;
        let mut target = self.0.lock().unwrap();
        if target
            .as_ref()
            .is_some_and(|target| target.generation == exchange.generation)
        {
            *target = None;
        }
        if let Some((id, _)) = exchange.pending {
            let _ = exchange.scope.completed.try_send(Completion {
                id,
                message: "Desktop disconnected before focus was confirmed.".into(),
                failed: true,
                paired: None,
            });
        }
        exchange.scope.ctx.notify();
        result
    }

    async fn exchange(&self, peer: Peer, exchange: &mut Exchange) -> Result<()> {
        let Scope {
            host,
            controller,
            epoch,
            completed,
            ctx,
        } = &exchange.scope;
        let generation = exchange.generation;
        let pending = &mut exchange.pending;
        let (mut reader, mut writer) =
            timeout(COMMAND_TIMEOUT, connection::frames(peer.stream)).await??;
        let hello = timeout(COMMAND_TIMEOUT, reader.next_envelope())
            .await??
            .context("missing plugin Hello")?;
        let (session, reply) = accept_hello_with_profiles(
            &hello,
            PeerRole::Presentation,
            &host.to_string(),
            &epoch.to_string(),
            &[CAPABILITY, LIFECYCLE_CAPABILITY, EXTENSION_HOST_CAPABILITY],
            &[],
            Some(env!("CARGO_PKG_VERSION")),
        )?;
        timeout(COMMAND_TIMEOUT, writer.envelope(&reply)).await??;
        let (requests, mut incoming) = mpsc::channel(1);
        let mut registered = false;
        loop {
            corvid_async::select! {
                request = reader.next_envelope() => {
                    let Some(request) = request? else {
                        break;
                    };
                    session.validate_scope(&request)?;
                    let id = connection::request_id(&request)?;
                    match request.body {
                        Some(Body::RetireAgentDeck(retire)) => {
                            ensure!(
                                !registered && retire.controller_id == controller.to_string(),
                                "unexpected Agent Deck retirement scope"
                            );
                            let reply = session.envelope(
                                Some(id.to_string()),
                                Body::AgentDeckRetired(corvid_protocol::wire::AgentDeckRetired {}),
                            );
                            timeout(COMMAND_TIMEOUT, writer.envelope(&reply)).await??;
                            ctx.quit();
                            break;
                        }
                        Some(Body::OpenAgentDeck(open)) => {
                            ensure!(
                                open.host_id == host.to_string() && open.controller_id == controller.to_string(),
                                "unexpected Agent Deck identity"
                            );
                            if open.register_desktop {
                                ensure!(!registered, "Desktop already registered");
                                *self.0.lock().unwrap() = Some(Target {
                                    generation,
                                    pid: peer.pid,
                                    requests: requests.clone(),
                                });
                                registered = true;
                            }
                            show(ctx);
                            let reply = session.envelope(
                                Some(id.to_string()),
                                Body::AgentDeckOpened(AgentDeckOpened {}),
                            );
                            timeout(COMMAND_TIMEOUT, writer.envelope(&reply)).await??;
                        }
                        Some(Body::RetirePlugin(retire)) => {
                            ensure!(
                                !registered
                                    && retire.plugin_id == "corvid.agent-deck"
                                    && retire.controller_id.as_deref()
                                        == Some(controller.to_string().as_str()),
                                "unexpected plugin retirement scope"
                            );
                            let reply = session.envelope(
                                Some(id.to_string()),
                                Body::PluginRetired(PluginRetired {}),
                            );
                            timeout(COMMAND_TIMEOUT, writer.envelope(&reply)).await??;
                            ctx.quit();
                            break;
                        }
                        Some(Body::OpenPluginSurface(open)) => {
                            ensure!(
                                open.plugin_id == "corvid.agent-deck"
                                    && open.host_id.as_deref() == Some(host.to_string().as_str())
                                    && open.controller_id.as_deref()
                                        == Some(controller.to_string().as_str()),
                                "unexpected plugin surface identity"
                            );
                            if open.register_desktop {
                                ensure!(!registered, "Desktop already registered");
                                *self.0.lock().unwrap() = Some(Target {
                                    generation,
                                    pid: peer.pid,
                                    requests: requests.clone(),
                                });
                                registered = true;
                            }
                            show(ctx);
                            let reply = session.envelope(
                                Some(id.to_string()),
                                Body::PluginSurfaceOpened(PluginSurfaceOpened {}),
                            );
                            timeout(COMMAND_TIMEOUT, writer.envelope(&reply)).await??;
                        }
                        Some(body) if registered && pending.is_some_and(|pending| pending.0 == id) => {
                            let (message, failed) = match body {
                                Body::DesktopAgentFocused(_) => ("Focused in Corvid Desktop.".into(), false),
                                Body::Error(error) => (ProtocolFault::from_wire(&error).to_string(), true),
                                _ => anyhow::bail!("unexpected Desktop focus result"),
                            };
                            *pending = None;
                            let _ = completed.try_send(Completion { id, message, failed, paired: None });
                            ctx.notify();
                        }
                        _ => anyhow::bail!("unsupported plugin message"),
                    }
                }
                request = incoming.recv() if registered && pending.is_none() => {
                    let Some((id, run)) = request else {
                        break;
                    };
                    let registered = self.0.lock().unwrap().as_ref()
                        .is_some_and(|target| target.generation == generation);
                    ensure!(registered, "Desktop registration superseded");
                    ensure!(run.host_id == host.to_string(), "wrong focus host");
                    *pending = Some((id, Instant::now() + COMMAND_TIMEOUT));
                    let request = session.envelope(
                        Some(id.to_string()),
                        Body::FocusDesktopAgent(FocusDesktopAgent { run: Some(run) }),
                    );
                    timeout(COMMAND_TIMEOUT, writer.envelope(&request)).await??;
                }
                _ = corvid_async::time::sleep_until(pending.map_or_else(|| Instant::now() + COMMAND_TIMEOUT, |pending| pending.1)) => {
                    if pending.is_some() || !registered {
                        break;
                    }
                    if self.0.lock().unwrap().as_ref().is_none_or(|target| target.generation != generation) {
                        break;
                    }
                }
            }
        }
        Ok(())
    }
}

pub(crate) fn show(ctx: &UiSignal) {
    ctx.open();
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvid_agent_deck_ui::standalone::connection::{Reader, Writer};
    use corvid_protocol::wire::{DesktopAgentFocused, OpenAgentDeck};
    use corvid_protocol::{Session, check_hello_result, hello};

    async fn register(
        link: &DesktopLink,
        scope: &Scope,
        desktop: bool,
    ) -> (
        Reader,
        Writer,
        Session,
        corvid_async::task::JoinHandle<Result<()>>,
    ) {
        let (client, server) = corvid_async::io::fixture_pair().unwrap();
        let server_link = link.clone();
        let server_scope = scope.clone();
        let task = corvid_async::task::spawn(async move {
            server_link
                .serve(
                    Peer {
                        stream: Box::new(server),
                        pid: 0,
                    },
                    server_scope,
                )
                .await
        });
        let (mut reader, mut writer) = connection::frames(Box::new(client)).await.unwrap();
        let greeting = hello(Uuid::new_v4().to_string(), None, vec![CAPABILITY.into()]);
        writer.envelope(&greeting).await.unwrap();
        let reply = reader.next_envelope().await.unwrap().unwrap();
        let session = check_hello_result(&greeting, &reply, PeerRole::Presentation).unwrap();
        writer
            .envelope(&session.envelope(
                Some(Uuid::new_v4().to_string()),
                Body::OpenAgentDeck(OpenAgentDeck {
                    host_id: scope.host.to_string(),
                    controller_id: scope.controller.to_string(),
                    register_desktop: desktop,
                }),
            ))
            .await
            .unwrap();
        assert!(matches!(
            reader.next_envelope().await.unwrap().unwrap().body,
            Some(Body::AgentDeckOpened(_))
        ));
        (reader, writer, session, task)
    }

    fn scope() -> (Scope, mpsc::Receiver<Completion>) {
        let (completed, result) = mpsc::channel(8);
        (
            Scope {
                host: Uuid::new_v4(),
                controller: Uuid::new_v4(),
                epoch: Uuid::new_v4(),
                completed,
                ctx: UiSignal::default(),
            },
            result,
        )
    }

    #[compio::test]
    async fn retirement_requires_the_exact_controller_and_acknowledges_before_quitting() {
        timeout(COMMAND_TIMEOUT, async {
            let link = DesktopLink::default();
            let (scope, _) = scope();
            let (reader, mut writer, session, wrong) = register(&link, &scope, false).await;
            let retire = |controller: Uuid| {
                Body::RetireAgentDeck(corvid_protocol::wire::RetireAgentDeck {
                    controller_id: controller.to_string(),
                })
            };
            writer
                .envelope(
                    &session.envelope(Some(Uuid::new_v4().to_string()), retire(Uuid::new_v4())),
                )
                .await
                .unwrap();
            assert!(wrong.await.unwrap().is_err());
            assert!(!scope.ctx.quitting());
            drop((reader, writer));

            let (mut reader, mut writer, session, current) = register(&link, &scope, false).await;
            let id = Uuid::new_v4().to_string();
            writer
                .envelope(&session.envelope(Some(id.clone()), retire(scope.controller)))
                .await
                .unwrap();
            let reply = reader.next_envelope().await.unwrap().unwrap();
            assert_eq!(reply.request_id, Some(id));
            assert!(matches!(reply.body, Some(Body::AgentDeckRetired(_))));
            current.await.unwrap().unwrap();
            assert!(scope.ctx.quitting());
        })
        .await
        .unwrap();
    }

    #[compio::test]
    async fn activation_keeps_the_registered_desktop_and_focus_keeps_exact_run() {
        timeout(COMMAND_TIMEOUT, async {
            let link = DesktopLink::default();
            let (scope, mut completed) = scope();
            let (mut reader, mut writer, session, registration) =
                register(&link, &scope, true).await;
            let (activation_reader, activation_writer, _, activation) =
                register(&link, &scope, false).await;
            drop((activation_reader, activation_writer));
            activation.await.unwrap().unwrap();
            assert!(link.connected());
            let id = Uuid::new_v4();
            let run = PresentedRunKey {
                host_id: scope.host.to_string(),
                remote_epoch: Uuid::new_v4().to_string(),
                agent_run_id: Uuid::new_v4().to_string(),
            };
            assert!(link.focus(id, run.clone()));
            let request = reader.next_envelope().await.unwrap().unwrap();
            assert_eq!(request.request_id, Some(id.to_string()));
            assert_eq!(
                request.body,
                Some(Body::FocusDesktopAgent(FocusDesktopAgent {
                    run: Some(run)
                }))
            );
            writer
                .envelope(&session.envelope(
                    Some(id.to_string()),
                    Body::DesktopAgentFocused(DesktopAgentFocused {}),
                ))
                .await
                .unwrap();
            assert!(!completed.recv().await.unwrap().failed);
            drop((reader, writer));
            registration.await.unwrap().unwrap();
            assert!(!link.connected());
        })
        .await
        .unwrap();
    }

    #[compio::test]
    async fn old_disconnect_cannot_unregister_the_reopened_desktop() {
        timeout(COMMAND_TIMEOUT, async {
            let link = DesktopLink::default();
            let (scope, mut completed) = scope();
            let (old_reader, old_writer, _, old) = register(&link, &scope, true).await;
            let (mut reader, writer, _, current) = register(&link, &scope, true).await;
            drop((old_reader, old_writer));
            old.await.unwrap().unwrap();
            assert!(link.connected());
            let id = Uuid::new_v4();
            assert!(link.focus(
                id,
                PresentedRunKey {
                    host_id: scope.host.to_string(),
                    remote_epoch: Uuid::new_v4().to_string(),
                    agent_run_id: Uuid::new_v4().to_string()
                }
            ));
            reader.next_envelope().await.unwrap().unwrap();
            drop((reader, writer));
            current.await.unwrap().unwrap();
            let failure = completed.recv().await.unwrap();
            assert_eq!(failure.id, id);
            assert!(failure.failed);
            assert!(!link.connected());
        })
        .await
        .unwrap();
    }

    #[compio::test]
    async fn extension_host_open_and_retire_plugin_surface_round_trip() {
        use corvid_protocol::wire::{OpenPluginSurface, RetirePlugin};

        timeout(COMMAND_TIMEOUT, async {
            let link = DesktopLink::default();
            let (scope, _) = scope();

            let (client, server) = corvid_async::io::fixture_pair().unwrap();
            let server_link = link.clone();
            let server_scope = scope.clone();
            let task = corvid_async::task::spawn(async move {
                server_link
                    .serve(
                        Peer {
                            stream: Box::new(server),
                            pid: 0,
                        },
                        server_scope,
                    )
                    .await
            });
            let (mut reader, mut writer) = connection::frames(Box::new(client)).await.unwrap();
            let greeting = hello(
                Uuid::new_v4().to_string(),
                None,
                vec![EXTENSION_HOST_CAPABILITY.into()],
            );
            writer.envelope(&greeting).await.unwrap();
            let reply = reader.next_envelope().await.unwrap().unwrap();
            let session = check_hello_result(&greeting, &reply, PeerRole::Presentation).unwrap();

            // Wrong plugin_id is rejected.
            writer
                .envelope(&session.envelope(
                    Some(Uuid::new_v4().to_string()),
                    Body::OpenPluginSurface(OpenPluginSurface {
                        plugin_id: "other.plugin".into(),
                        host_id: Some(scope.host.to_string()),
                        controller_id: Some(scope.controller.to_string()),
                        register_desktop: false,
                    }),
                ))
                .await
                .unwrap();
            assert!(task.await.unwrap().is_err());
            drop((reader, writer));

            // Valid OpenPluginSurface + RetirePlugin succeeds and quits.
            let (client, server) = corvid_async::io::fixture_pair().unwrap();
            let server_link = link.clone();
            let server_scope = scope.clone();
            let task = corvid_async::task::spawn(async move {
                server_link
                    .serve(
                        Peer {
                            stream: Box::new(server),
                            pid: 0,
                        },
                        server_scope,
                    )
                    .await
            });
            let (mut reader, mut writer) = connection::frames(Box::new(client)).await.unwrap();
            let greeting = hello(
                Uuid::new_v4().to_string(),
                None,
                vec![EXTENSION_HOST_CAPABILITY.into()],
            );
            writer.envelope(&greeting).await.unwrap();
            let reply = reader.next_envelope().await.unwrap().unwrap();
            let session = check_hello_result(&greeting, &reply, PeerRole::Presentation).unwrap();

            let open_id = Uuid::new_v4().to_string();
            writer
                .envelope(&session.envelope(
                    Some(open_id.clone()),
                    Body::OpenPluginSurface(OpenPluginSurface {
                        plugin_id: "corvid.agent-deck".into(),
                        host_id: Some(scope.host.to_string()),
                        controller_id: Some(scope.controller.to_string()),
                        register_desktop: false,
                    }),
                ))
                .await
                .unwrap();
            let opened = reader.next_envelope().await.unwrap().unwrap();
            assert_eq!(opened.request_id, Some(open_id));
            assert!(matches!(opened.body, Some(Body::PluginSurfaceOpened(_))));

            let retire_id = Uuid::new_v4().to_string();
            writer
                .envelope(&session.envelope(
                    Some(retire_id.clone()),
                    Body::RetirePlugin(RetirePlugin {
                        plugin_id: "corvid.agent-deck".into(),
                        controller_id: Some(scope.controller.to_string()),
                    }),
                ))
                .await
                .unwrap();
            let retired = reader.next_envelope().await.unwrap().unwrap();
            assert_eq!(retired.request_id, Some(retire_id));
            assert!(matches!(retired.body, Some(Body::PluginRetired(_))));
            task.await.unwrap().unwrap();
            assert!(scope.ctx.quitting());
        })
        .await
        .unwrap();
    }
}
