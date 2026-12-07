use std::collections::HashMap;
use std::path::Path;

use compio::io::util::Splittable;
use compio::runtime::spawn;
use compio::time::timeout;
use corvid_extension_host::{PluginPermission, connect_extension};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    FocusDesktopTarget, PluginRetired, PluginSurfaceOpened, RegisterPlugin, RemoveToolbarItem,
    UpsertToolbarItem,
};
use corvid_protocol::{
    COMMAND_TIMEOUT, CompioFrameReader, CompioFrameWriter, DESKTOP_FOCUS_TARGET_CAPABILITY,
    EXTENSION_HOST_CAPABILITY, FrameRole, PeerRole, ProtocolFault, check_hello_result, hello,
};
use uuid::Uuid;

use crate::env::PluginEnv;
use crate::error::SdkError;
use crate::types::{FocusTarget, HostEvent, ToolbarItem};

type ReplyTx<T> = async_channel::Sender<Result<T, SdkError>>;

enum HostCommand {
    UpsertToolbarItem {
        item: ToolbarItem,
        reply: ReplyTx<()>,
    },
    RemoveToolbarItem {
        item_id: String,
        reply: ReplyTx<()>,
    },
    FocusTarget {
        target: FocusTarget,
        reply: ReplyTx<()>,
    },
}

#[derive(Clone)]
pub struct HostClient {
    granted: Vec<PluginPermission>,
    tx: async_channel::Sender<HostCommand>,
}

pub struct HostEventReceiver {
    rx: async_channel::Receiver<HostEvent>,
}

impl HostEventReceiver {
    pub fn next(&self) -> Option<HostEvent> {
        self.rx.recv_blocking().ok()
    }

    pub fn try_next(&self) -> Option<HostEvent> {
        self.rx.try_recv().ok()
    }

    pub async fn next_async(&self) -> Option<HostEvent> {
        self.rx.recv().await.ok()
    }
}

impl HostClient {
    pub fn connect_from_env(
        requested_permissions: &[PluginPermission],
    ) -> Result<(Self, HostEventReceiver), SdkError> {
        let env = PluginEnv::from_env()?;
        Self::connect(
            &env.extension_runtime_dir,
            &env.plugin_id,
            &env.plugin_version,
            requested_permissions,
        )
    }

    pub fn connect(
        runtime_dir: &Path,
        plugin_id: &str,
        plugin_version: &str,
        requested_permissions: &[PluginPermission],
    ) -> Result<(Self, HostEventReceiver), SdkError> {
        let runtime_dir = runtime_dir.to_path_buf();
        let plugin_id = plugin_id.to_owned();
        let plugin_version = plugin_version.to_owned();
        let requested: Vec<String> = requested_permissions
            .iter()
            .map(|p| p.as_str().to_owned())
            .collect();

        let (cmd_tx, cmd_rx) = async_channel::bounded::<HostCommand>(32);
        let (event_tx, event_rx) = async_channel::bounded::<HostEvent>(64);
        let (ready_tx, ready_rx) =
            async_channel::bounded::<Result<Vec<PluginPermission>, SdkError>>(1);

        corvid_async::task::worker("corvid-sdk-host", move |runtime| {
            runtime.block_on(async move {
                if let Err(err) = run_host_session(
                    &runtime_dir,
                    &plugin_id,
                    &plugin_version,
                    requested,
                    cmd_rx,
                    event_tx,
                    &ready_tx,
                )
                .await
                {
                    let _ = ready_tx.try_send(Err(err));
                }
            });
        })
        .map_err(|e| SdkError::Connection(e.to_string()))?;

        let granted = ready_rx.recv_blocking().map_err(|_| SdkError::Closed)??;
        Ok((
            Self {
                granted,
                tx: cmd_tx,
            },
            HostEventReceiver { rx: event_rx },
        ))
    }

    pub fn granted_permissions(&self) -> &[PluginPermission] {
        &self.granted
    }

    fn call_sync(&self, make: impl FnOnce(ReplyTx<()>) -> HostCommand) -> Result<(), SdkError> {
        let (reply_tx, reply_rx) = async_channel::bounded(1);
        self.tx
            .send_blocking(make(reply_tx))
            .map_err(|_| SdkError::Closed)?;
        reply_rx.recv_blocking().map_err(|_| SdkError::Closed)?
    }

    async fn call_async(
        &self,
        make: impl FnOnce(ReplyTx<()>) -> HostCommand,
    ) -> Result<(), SdkError> {
        let (reply_tx, reply_rx) = async_channel::bounded(1);
        self.tx
            .send(make(reply_tx))
            .await
            .map_err(|_| SdkError::Closed)?;
        reply_rx.recv().await.map_err(|_| SdkError::Closed)?
    }

    pub fn upsert_toolbar_item(&self, item: ToolbarItem) -> Result<(), SdkError> {
        self.call_sync(|reply| HostCommand::UpsertToolbarItem { item, reply })
    }

    pub async fn upsert_toolbar_item_async(&self, item: ToolbarItem) -> Result<(), SdkError> {
        self.call_async(|reply| HostCommand::UpsertToolbarItem { item, reply })
            .await
    }

    pub fn remove_toolbar_item(&self, item_id: &str) -> Result<(), SdkError> {
        let item_id = item_id.to_owned();
        self.call_sync(|reply| HostCommand::RemoveToolbarItem { item_id, reply })
    }

    pub async fn remove_toolbar_item_async(&self, item_id: &str) -> Result<(), SdkError> {
        let item_id = item_id.to_owned();
        self.call_async(|reply| HostCommand::RemoveToolbarItem { item_id, reply })
            .await
    }

    pub fn focus_target(&self, target: FocusTarget) -> Result<(), SdkError> {
        self.call_sync(|reply| HostCommand::FocusTarget { target, reply })
    }

    pub async fn focus_target_async(&self, target: FocusTarget) -> Result<(), SdkError> {
        self.call_async(|reply| HostCommand::FocusTarget { target, reply })
            .await
    }
}

fn parse_permission(name: &str) -> Option<PluginPermission> {
    serde_json_free_parse(name)
}

fn serde_json_free_parse(name: &str) -> Option<PluginPermission> {
    Some(match name {
        "read.hosts" => PluginPermission::ReadHosts,
        "read.layout" => PluginPermission::ReadLayout,
        "read.terminals" => PluginPermission::ReadTerminals,
        "read.terminal_status" => PluginPermission::ReadTerminalStatus,
        "read.user_vars" => PluginPermission::ReadUserVars,
        "read.agents" => PluginPermission::ReadAgents,
        "read.attention" => PluginPermission::ReadAttention,
        "action.focus" => PluginPermission::ActionFocus,
        "action.ack_attention" => PluginPermission::ActionAckAttention,
        "action.reconnect" => PluginPermission::ActionReconnect,
        "action.pair" => PluginPermission::ActionPair,
        "ui.toolbar" => PluginPermission::UiToolbar,
        "ui.settings" => PluginPermission::UiSettings,
        "ui.commands" => PluginPermission::UiCommands,
        "ui.surface" => PluginPermission::UiSurface,
        _ => return None,
    })
}

async fn run_host_session(
    runtime_dir: &Path,
    plugin_id: &str,
    plugin_version: &str,
    requested_permissions: Vec<String>,
    cmd_rx: async_channel::Receiver<HostCommand>,
    event_tx: async_channel::Sender<HostEvent>,
    ready_tx: &async_channel::Sender<Result<Vec<PluginPermission>, SdkError>>,
) -> Result<(), SdkError> {
    let stream = connect_extension(runtime_dir)
        .await
        .map_err(|e| SdkError::Connection(e.to_string()))?;
    let (read, write) = stream.split();
    let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
        .await
        .map_err(|e| SdkError::Connection(e.to_string()))?;
    let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
        .await
        .map_err(|e| SdkError::Connection(e.to_string()))?;

    let greeting = hello(
        "sdk-ext-hello".into(),
        Some(plugin_id.to_owned()),
        vec![
            EXTENSION_HOST_CAPABILITY.into(),
            DESKTOP_FOCUS_TARGET_CAPABILITY.into(),
        ],
    );
    timeout(COMMAND_TIMEOUT, writer.envelope(&greeting))
        .await
        .map_err(|_| SdkError::Timeout)?
        .map_err(|e| SdkError::Connection(e.to_string()))?;
    let reply = timeout(COMMAND_TIMEOUT, reader.next_envelope())
        .await
        .map_err(|_| SdkError::Timeout)?
        .map_err(|e| SdkError::Connection(e.to_string()))?
        .ok_or(SdkError::Closed)?;
    let session = check_hello_result(&greeting, &reply, PeerRole::Extension)
        .map_err(|e| SdkError::from_anyhow(e.into()))?;

    let reg_env = session.envelope(
        Some("sdk-reg-1".into()),
        Body::RegisterPlugin(RegisterPlugin {
            plugin_id: plugin_id.to_owned(),
            plugin_version: plugin_version.to_owned(),
            requested_permissions,
        }),
    );
    timeout(COMMAND_TIMEOUT, writer.envelope(&reg_env))
        .await
        .map_err(|_| SdkError::Timeout)?
        .map_err(|e| SdkError::Connection(e.to_string()))?;
    let reg_reply = timeout(COMMAND_TIMEOUT, reader.next_envelope())
        .await
        .map_err(|_| SdkError::Timeout)?
        .map_err(|e| SdkError::Connection(e.to_string()))?
        .ok_or(SdkError::Closed)?;
    session
        .validate_scope(&reg_reply)
        .map_err(|e| SdkError::from_anyhow(e.into()))?;

    let granted = match reg_reply.body {
        Some(Body::PluginRegistered(reg)) => reg
            .granted_permissions
            .iter()
            .filter_map(|p| parse_permission(p))
            .collect(),
        Some(Body::Error(err)) => {
            return Err(SdkError::from_anyhow(ProtocolFault::from_wire(&err).into()));
        }
        other => {
            return Err(SdkError::Protocol {
                code: "UnexpectedReply".into(),
                message: format!("expected PluginRegistered, got {other:?}"),
            });
        }
    };
    let _ = ready_tx.send(Ok(granted)).await;

    // Dedicated reader task so CompioFrameReader is never cancelled mid-frame by select!.
    let (in_tx, in_rx) = async_channel::bounded::<Option<corvid_protocol::wire::Envelope>>(16);
    let reader_task = spawn(async move {
        while let Ok(Some(env)) = reader.next_envelope().await {
            if in_tx.send(Some(env)).await.is_err() {
                return;
            }
        }
        let _ = in_tx.send(None).await;
    });

    let mut pending: HashMap<String, ReplyTx<()>> = HashMap::new();
    let mut next_req: u64 = 1;

    loop {
        corvid_async::select! {
            incoming = in_rx.recv() => {
                let Ok(Some(env)) = incoming else {
                    break;
                };
                if session.validate_scope(&env).is_err() {
                    break;
                }
                if let Some(req_id) = env.request_id.as_deref()
                    && let Some(reply_tx) = pending.remove(req_id)
                {
                    let res = match env.body {
                        Some(Body::Pong(_)) => Ok(()),
                        Some(Body::Error(err)) => {
                            Err(SdkError::from_anyhow(ProtocolFault::from_wire(&err).into()))
                        }
                        other => Err(SdkError::Protocol {
                            code: "UnexpectedReply".into(),
                            message: format!("unexpected ExtensionHost reply: {other:?}"),
                        }),
                    };
                    let _ = reply_tx.send(res).await;
                    continue;
                }

                match env.body {
                    Some(Body::InvokePluginAction(act)) => {
                        let _ = event_tx.send(HostEvent::ActionInvoked {
                            action_id: act.action_id,
                        }).await;
                    }
                    Some(Body::OpenPluginSurface(open)) => {
                        let ack = session.envelope(
                            env.request_id.clone(),
                            Body::PluginSurfaceOpened(PluginSurfaceOpened {}),
                        );
                        let _ = writer.envelope(&ack).await;
                        let _ = event_tx.send(HostEvent::OpenSurface {
                            host_id: open.host_id.and_then(|s| Uuid::parse_str(&s).ok()),
                            controller_id: open.controller_id.and_then(|s| Uuid::parse_str(&s).ok()),
                            register_desktop: open.register_desktop,
                        }).await;
                    }
                    Some(Body::RetirePlugin(retire)) => {
                        let ack = session.envelope(
                            env.request_id.clone(),
                            Body::PluginRetired(PluginRetired {}),
                        );
                        let _ = writer.envelope(&ack).await;
                        let _ = event_tx.send(HostEvent::Retire {
                            controller_id: retire.controller_id.and_then(|s| Uuid::parse_str(&s).ok()),
                        }).await;
                        break;
                    }
                    _ => {}
                }
            }
            outbound = cmd_rx.recv() => {
                let Ok(cmd) = outbound else {
                    break;
                };
                let req_id = format!("sdk-req-{next_req}");
                next_req += 1;
                let (body, reply) = match cmd {
                    HostCommand::UpsertToolbarItem { item, reply } => (
                        Body::UpsertToolbarItem(UpsertToolbarItem {
                            plugin_id: plugin_id.to_owned(),
                            item_id: item.item_id,
                            label: item.label,
                            badge_count: item.badge_count,
                            highlighted: item.highlighted,
                            action_id: item.action_id,
                        }),
                        reply,
                    ),
                    HostCommand::RemoveToolbarItem { item_id, reply } => (
                        Body::RemoveToolbarItem(RemoveToolbarItem {
                            plugin_id: plugin_id.to_owned(),
                            item_id,
                        }),
                        reply,
                    ),
                    HostCommand::FocusTarget { target, reply } => (
                        Body::FocusDesktopTarget(FocusDesktopTarget {
                            host_id: target.host_id.to_string(),
                            remote_epoch: target.remote_epoch.to_string(),
                            agent_run_id: target.agent_run_id.map(|id| id.to_string()),
                            pane_id: target.pane_id.map(|id| id.to_string()),
                        }),
                        reply,
                    ),
                };
                pending.insert(req_id.clone(), reply);
                let env = session.envelope(Some(req_id.clone()), body);
                if let Err(err) = writer.envelope(&env).await {
                    if let Some(reply) = pending.remove(&req_id) {
                        let _ = reply.send(Err(SdkError::Connection(err.to_string()))).await;
                    }
                    break;
                }
            }
        }
    }

    for (_, reply) in pending.drain() {
        let _ = reply.send(Err(SdkError::Closed)).await;
    }
    drop(in_rx);
    let _ = reader_task.await;
    Ok(())
}
