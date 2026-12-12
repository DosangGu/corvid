use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use corvid_ai_agents::intelligence::AgentSnapshot;
use corvid_async::{mpsc, watch};
use corvid_plugin_sdk::{AgentKey, AttentionKey, FocusTarget};
use corvid_presentation::ipc::{Completion, Link};
use corvid_presentation::model::Snapshot;
use corvid_protocol::wire::edit_slot_layout;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    AckPresentedAttention, CompanionConnection, EditSlotLayout, PinSlot, PresentedRun,
    PresentedRunKey,
};
use uuid::Uuid;

use crate::app::signal::UiSignal;
use crate::runtime::ai_agents_client::AiAgentsBridge;
use crate::runtime::background::Update;
use crate::runtime::sdk_projection::project_agent_snapshot;

pub(crate) const HOST_PREVIEW_LIMIT: usize = 64;

pub(crate) struct Catalog {
    pub views: watch::Receiver<View>,
    controls: mpsc::Sender<Control>,
    completed: RefCell<mpsc::Receiver<Completion>>,
}

#[derive(Clone, Default)]
pub(crate) struct View {
    pub hosts: BTreeMap<Uuid, Arc<Host>>,
}

#[derive(Clone, PartialEq)]
pub(crate) struct Host {
    pub label: String,
    pub link: Link,
    pub pages: Vec<Arc<Snapshot>>,
}

impl Host {
    pub fn accepts(&self, shown: &Snapshot) -> bool {
        self.link == Link::Online
            && shown.generation().is_some()
            && self.pages.first().is_some_and(|latest| {
                latest.link == shown.link && latest.generation() == shown.generation()
            })
    }

    pub fn runs(&self) -> impl Iterator<Item = (&Arc<Snapshot>, &PresentedRun)> {
        self.pages
            .first()
            .into_iter()
            .flat_map(|snapshot| {
                snapshot
                    .data
                    .slots
                    .iter()
                    .filter_map(move |slot| Some((snapshot, slot.run.as_ref()?)))
            })
            .chain(self.pages.iter().flat_map(|snapshot| {
                snapshot
                    .data
                    .overflow
                    .iter()
                    .map(move |run| (snapshot, run))
            }))
    }

    pub fn focus_snapshot(&self, key: &PresentedRunKey) -> Option<&Arc<Snapshot>> {
        self.runs()
            .find(|(snapshot, run)| snapshot.live_key(run) == Some(key))
            .map(|(snapshot, _)| snapshot)
    }

    pub fn needs_reconnect(&self) -> bool {
        if self.link == Link::Unavailable {
            return true;
        }
        self.link == Link::Online
            && self.pages.first().is_some_and(|snapshot| {
                matches!(
                    CompanionConnection::try_from(snapshot.data.connection),
                    Ok(CompanionConnection::Offline
                        | CompanionConnection::Error
                        | CompanionConnection::Connecting)
                )
            })
    }
}

enum Action {
    Focus {
        run: PresentedRunKey,
        require_card: bool,
    },
    Companion(Box<Body>),
}

struct Request {
    id: Uuid,
    snapshot: Arc<Snapshot>,
    action: Action,
}

enum Control {
    Action(Request),
    RefreshHosts,
}

impl Catalog {
    pub fn start(
        ai_agents: AiAgentsBridge,
        snapshots: watch::Receiver<Option<AgentSnapshot>>,
        ctx: UiSignal,
        updates: mpsc::Sender<Update>,
    ) -> Result<Self> {
        let (publish, views) = watch::channel(View::default());
        let (controls, incoming) = mpsc::channel(16);
        let (completions, completed) = mpsc::channel(8);
        corvid_async::task::worker("corvid-agent-deck-sdk-hosts", move |runtime| {
            runtime.block_on(run_sdk(
                ai_agents,
                snapshots,
                publish,
                incoming,
                completions,
                updates,
                ctx,
            ));
        })?;
        Ok(Self {
            views,
            controls,
            completed: RefCell::new(completed),
        })
    }

    pub fn try_completion(&self) -> Option<Completion> {
        self.completed.borrow_mut().try_recv().ok()
    }

    pub fn focus(
        &self,
        id: Uuid,
        snapshot: Arc<Snapshot>,
        run: PresentedRunKey,
        require_card: bool,
    ) -> bool {
        self.enqueue(id, snapshot, Action::Focus { run, require_card })
    }

    pub fn submit(&self, id: Uuid, snapshot: Arc<Snapshot>, body: Body) -> bool {
        self.enqueue(id, snapshot, Action::Companion(Box::new(body)))
    }

    pub fn refresh_hosts(&self) {
        let _ = self.controls.try_send(Control::RefreshHosts);
    }

    pub fn reconnect_host(&self, _host: Uuid) {
        self.refresh_hosts();
    }

    fn enqueue(&self, id: Uuid, snapshot: Arc<Snapshot>, action: Action) -> bool {
        self.controls
            .try_send(Control::Action(Request {
                id,
                snapshot,
                action,
            }))
            .is_ok()
    }
}

#[derive(Clone, Copy)]
struct SdkIdentity {
    link: Uuid,
    controller: Uuid,
    generation: Uuid,
}

async fn apply_sdk_snapshot(
    snapshot: &AgentSnapshot,
    sdk: SdkIdentity,
    pane_ids: &mut HashMap<AgentKey, Uuid>,
    publish: &watch::Sender<View>,
    updates: &mpsc::Sender<Update>,
    ctx: &UiSignal,
) {
    let projected = project_agent_snapshot(snapshot, sdk.link, sdk.controller, sdk.generation);
    *pane_ids = projected.pane_ids;
    publish.send_replace(View {
        hosts: projected.hosts,
    });
    let _ = updates.send(Update::Hosts(projected.host_labels)).await;
    for (host_id, att) in projected.attentions {
        let _ = updates.send(Update::Snapshot(host_id, Ok(att))).await;
    }
    ctx.notify();
}

async fn run_sdk(
    ai_agents: AiAgentsBridge,
    mut snapshots: watch::Receiver<Option<AgentSnapshot>>,
    publish: watch::Sender<View>,
    mut incoming: mpsc::Receiver<Control>,
    completions: mpsc::Sender<Completion>,
    updates: mpsc::Sender<Update>,
    ctx: UiSignal,
) {
    let sdk = SdkIdentity {
        link: Uuid::new_v4(),
        controller: Uuid::new_v4(),
        generation: Uuid::new_v4(),
    };
    let mut pane_ids = HashMap::new();

    if let Some(snapshot) = snapshots.borrow_and_update().clone() {
        apply_sdk_snapshot(&snapshot, sdk, &mut pane_ids, &publish, &updates, &ctx).await;
    }

    loop {
        corvid_async::select! {
            _ = publish.closed() => break,
            changed = snapshots.changed() => {
                if changed.is_err() {
                    break;
                }
                if let Some(snapshot) = snapshots.borrow_and_update().clone() {
                    apply_sdk_snapshot(
                        &snapshot,
                        sdk,
                        &mut pane_ids,
                        &publish,
                        &updates,
                        &ctx,
                    )
                    .await;
                }
            }
            control = incoming.recv() => {
                let Some(control) = control else { break };
                match control {
                    Control::Action(request) => {
                        let id = request.id;
                        let completion = execute_sdk(request, &ai_agents, &pane_ids, &publish)
                            .await
                            .unwrap_or_else(|error| Completion {
                                id,
                                message: error.to_string(),
                                failed: true,
                                paired: None,
                            });
                        let _ = completions.try_send(completion);
                        ctx.notify();
                    }
                    Control::RefreshHosts => {
                        let ai = ai_agents.clone();
                        let _ = corvid_async::task::spawn_blocking(move || ai.refresh_snapshot()).await;
                    }
                }
            }
        }
    }
}

async fn execute_sdk(
    request: Request,
    ai_agents: &AiAgentsBridge,
    pane_ids: &HashMap<AgentKey, Uuid>,
    publish: &watch::Sender<View>,
) -> Result<Completion> {
    let Request {
        id,
        snapshot,
        action,
    } = request;
    let host = publish
        .borrow()
        .hosts
        .get(&snapshot.host)
        .cloned()
        .filter(|host| host.accepts(&snapshot))
        .context("The host connection changed. Review the updated agents and try again.")?;
    match action {
        Action::Focus { run, require_card } => {
            ensure!(
                !require_card || host.focus_snapshot(&run).is_some(),
                "The agent is no longer available."
            );
            let agent_key = parse_sdk_agent_key(&run)?;
            let pane_id = pane_ids.get(&agent_key).copied();
            let ai = ai_agents.clone();
            #[cfg(target_os = "macos")]
            if let Some(pid) = ai.host_pid() {
                crate::platform::yield_activation(pid).await;
            }
            #[cfg(windows)]
            if let Some(pid) = ai.host_pid() {
                unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(pid);
                }
            }
            corvid_async::task::spawn_blocking(move || {
                ai.focus_target(FocusTarget {
                    host_id: agent_key.host_id,
                    remote_epoch: agent_key.epoch,
                    agent_run_id: Some(agent_key.agent_run_id),
                    pane_id,
                })
            })
            .await??;
            Ok(Completion {
                id,
                message: "Focused in Corvid Desktop.".into(),
                failed: false,
                paired: None,
            })
        }
        Action::Companion(body) => match *body {
            Body::EditSlotLayout(EditSlotLayout {
                action:
                    Some(edit_slot_layout::Action::Pin(PinSlot {
                        slot: Some(slot_token),
                        pinned: Some(pinned),
                    })),
                ..
            }) => {
                let run = slot_token
                    .run
                    .context("The agent is no longer available.")?;
                let agent_key = parse_sdk_agent_key(&run)?;
                let ai = ai_agents.clone();
                corvid_async::task::spawn_blocking(move || ai.set_pinned(agent_key, pinned))
                    .await??;
                Ok(Completion {
                    id,
                    message: if pinned {
                        "Pinned agent."
                    } else {
                        "Unpinned agent."
                    }
                    .into(),
                    failed: false,
                    paired: None,
                })
            }
            Body::AckPresentedAttention(AckPresentedAttention {
                run: Some(run),
                attention_id,
                ..
            }) => {
                let agent_key = parse_sdk_agent_key(&run)?;
                let att_key = AttentionKey {
                    host_id: agent_key.host_id,
                    epoch: agent_key.epoch,
                    agent_run_id: agent_key.agent_run_id,
                    attention_id,
                };
                let ai = ai_agents.clone();
                corvid_async::task::spawn_blocking(move || ai.acknowledge_attention(att_key))
                    .await??;
                Ok(Completion {
                    id,
                    message: "Notification acknowledged.".into(),
                    failed: false,
                    paired: None,
                })
            }
            _ => anyhow::bail!("This action is only supported via the Desktop ExtensionHost."),
        },
    }
}

fn parse_sdk_agent_key(run: &PresentedRunKey) -> Result<AgentKey> {
    Ok(AgentKey {
        host_id: Uuid::parse_str(&run.host_id).context("Invalid agent host ID")?,
        epoch: Uuid::parse_str(&run.remote_epoch).context("Invalid agent epoch ID")?,
        agent_run_id: Uuid::parse_str(&run.agent_run_id).context("Invalid agent run ID")?,
    })
}
