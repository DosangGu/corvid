mod start;

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result, bail, ensure};
use corvid_client::{ControlEndpoint, ControllerRequest, ControllerScope};
use corvid_protocol::snapshot::{HISTORY_CAPABILITY, SynchronizedSnapshot};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::snapshot_entity::Body as EntityBody;
use corvid_protocol::wire::{
    AgentActivity, AgentBadge, AgentCollection, AgentEndReason, AgentInfo, AgentLifecycle,
    AgentProcessState, AgentProvider, AttentionReason, HelloResult, HookEvent, InputRequestKind,
    InputRequestStatus, LayoutRecovery, PersistenceState, PromptObservation,
    ProviderCapabilityKind, ProviderCorrelation, ProviderExecutionMode, ProviderQualification,
    TuiInputMode,
};
use uuid::Uuid;

use crate::cli_common::{ControlRequest, ControllerAction};
use crate::read_pairing_code;

pub(super) use start::{desktop_handoff, ensure, start, upgrade};

pub(super) async fn run_control_request(runtime: PathBuf, request: ControlRequest) -> Result<u32> {
    match request {
        ControlRequest::Host | ControlRequest::Ping => {
            unreachable!("host and ping are handled in cli_common")
        }
        ControlRequest::Capabilities => {
            let capabilities = ControlEndpoint::Local(runtime).capabilities().await?;
            print_capabilities(capabilities)?;
            Ok(0)
        }
        ControlRequest::Status => {
            let status = corvid_client::status(&runtime).await?;
            let persistence = match PersistenceState::try_from(status.persistence) {
                Ok(PersistenceState::Saved) => "saved",
                Ok(PersistenceState::Pending) => "pending",
                Ok(PersistenceState::Failed) => "failed",
                _ => bail!("unknown persistence status"),
            };
            let recovery = match LayoutRecovery::try_from(status.layout_recovery) {
                Ok(LayoutRecovery::Normal) => "normal",
                Ok(LayoutRecovery::Backup) => "backup",
                Ok(LayoutRecovery::Fresh) => "fresh",
                _ => bail!("unknown layout recovery state"),
            };
            println!(
                "terminal_live={}\npersistence={persistence}\nlayout_recovery={recovery}",
                status.terminal_live
            );
            Ok(0)
        }
        ControlRequest::Workspaces => {
            let list = corvid_client::workspaces(&runtime).await?;
            for workspace in list.workspaces {
                println!("workspace {} {}", workspace.workspace_id, workspace.label);
                for tab in workspace.tabs {
                    println!("  tab {} {}", tab.tab_id, tab.label);
                    for pane in tab.pane_ids {
                        println!("    pane {pane}");
                    }
                }
            }
            Ok(0)
        }
        ControlRequest::Agents => {
            let list = corvid_client::agents(&runtime).await?;
            for agent in list.agents {
                print_agent(agent);
            }
            Ok(0)
        }
        ControlRequest::History => {
            print_history(&corvid_client::snapshot(&runtime).await?)?;
            Ok(0)
        }
        ControlRequest::Attention => {
            let cache = corvid_client::snapshot(&runtime).await?;
            print_attention(&cache);
            Ok(0)
        }
        ControlRequest::Clients => {
            for client in corvid_client::clients(&runtime).await?.clients {
                print!(
                    "{} generation={}",
                    client.client_id, client.connection_generation
                );
                if let Some(terminal) = client.active_terminal() {
                    print!(" terminal={terminal}");
                }
                let pane_view = client.pane_writer_view.as_ref();
                if let Some(revision) = pane_view
                    .map(|view| view.view_revision)
                    .or(client.view_revision)
                {
                    print!(" view_revision={revision}");
                }
                if let Some(mode) = pane_view.map(|view| view.input_mode).or(client.input_mode) {
                    let mode = TuiInputMode::try_from(mode)?;
                    print!(" mode={mode:?}");
                }
                if let Some(keymap) = client.keymap {
                    print!(
                        " keymap_tabs={} keymap_pairing={}",
                        keymap.tabs, keymap.pairing
                    );
                }
                for lease in client.writer_leases {
                    print!(" writer={}/{}", lease.workspace_id, lease.generation);
                }
                if let Some(view) = pane_view
                    && let Some(location) = &view.selection
                {
                    print!(
                        " pane-writer={}/{}",
                        location.pane_id, view.lease_generation
                    );
                }
                for binding in client.bindings {
                    print!(
                        " binding={}/{}",
                        binding.controller_id, binding.binding_revision
                    );
                }
                println!();
            }
            Ok(0)
        }
        ControlRequest::Snapshot => {
            print_snapshot(&corvid_client::snapshot(&runtime).await?);
            Ok(0)
        }
        ControlRequest::Watch => {
            let mut watch = corvid_client::watch_snapshot(&runtime).await?;
            print_snapshot(watch.state());
            loop {
                watch.next_change().await?;
                print_snapshot(watch.state());
            }
        }
    }
}

fn print_capabilities(description: HelloResult) -> Result<()> {
    let limits = description
        .limits
        .context("capability response lacks limits")?;
    println!("writer_policy={}", description.writer_policy);
    println!("control_frame_bytes={}", limits.control_frame_bytes);
    println!("command_timeout_ms={}", limits.command_timeout_ms);
    for feature in description.capabilities {
        println!("capability={feature}");
    }

    for profile in description.provider_profiles {
        let adapter = profile
            .adapter
            .context("provider profile lacks an adapter")?;
        println!(
            "provider={} qualified_version={} adapter={} adapter_schema={}",
            enum_name::<AgentProvider>(profile.provider),
            profile.version,
            enum_name::<ProviderExecutionMode>(adapter.mode),
            adapter.schema_revision,
        );
        for event in adapter.qualified_events {
            println!("  event={}", enum_name::<HookEvent>(event));
        }
        for field in adapter.correlation {
            println!("  correlation={}", enum_name::<ProviderCorrelation>(field));
        }
        for capability in adapter.capabilities {
            println!(
                "  observation={} qualification={} reason={:?}",
                enum_name::<ProviderCapabilityKind>(capability.kind),
                enum_name::<ProviderQualification>(capability.qualification),
                capability.reason,
            );
        }
    }
    Ok(())
}

fn enum_name<T: TryFrom<i32> + std::fmt::Debug>(value: i32) -> String {
    match T::try_from(value) {
        Ok(value) => format!("{value:?}"),
        Err(_) => format!("Unknown({value})"),
    }
}

fn print_attention(cache: &SynchronizedSnapshot) {
    let requests: BTreeMap<_, _> = cache
        .snapshot()
        .entities()
        .filter_map(|entry| {
            let Some(EntityBody::Request(request)) = &entry.body else {
                return None;
            };
            Some((
                (request.agent_run_id.as_str(), request.request_id.as_str()),
                request,
            ))
        })
        .collect();
    for entry in cache.snapshot().entities() {
        let Some(EntityBody::Attention(alert)) = &entry.body else {
            continue;
        };
        let reason =
            AttentionReason::try_from(alert.reason).unwrap_or(AttentionReason::Unspecified);
        let request = alert
            .request_id
            .as_deref()
            .and_then(|id| requests.get(&(alert.agent_run_id.as_str(), id)));
        let kind = request
            .and_then(|request| InputRequestKind::try_from(request.kind).ok())
            .unwrap_or(InputRequestKind::Unspecified);
        print!(
            "run_id={} attention_id={} reason={reason:?} request_kind={kind:?} acknowledged={}",
            alert.agent_run_id,
            alert.attention_id,
            alert.acknowledged_unix_ms.is_some(),
        );
        if let Some(request) = request {
            print!(" request_id={}", request.request_id);
            if let Ok(status) = InputRequestStatus::try_from(request.status) {
                print!(" request_status={status:?}");
            } else {
                print!(" request_status=Unknown");
            }
        }
        println!();
    }
}

pub(super) async fn controller_action(
    runtime: &std::path::Path,
    scope: &ControllerScope,
    request_id: Option<String>,
    action: ControllerAction,
) -> Result<u32> {
    let command = match action {
        ControllerAction::Pair => ControllerRequest::Register {
            code: read_pairing_code()?,
        },
        ControllerAction::Unpair {
            client_id,
            binding_revision,
        } => ControllerRequest::Unregister {
            client: client_id,
            revision: binding_revision,
        },
        ControllerAction::Ack {
            run_id,
            attention_id,
        } => ControllerRequest::Acknowledge {
            run: run_id,
            attention: attention_id,
        },
        ControllerAction::Focus {
            client_id,
            binding_revision,
            run_id,
        } => ControllerRequest::Focus {
            client: client_id,
            run: run_id,
            revision: binding_revision,
        },
    };
    let request_id = request_id.unwrap_or_else(|| Uuid::new_v4().to_string());
    match corvid_client::controller(runtime, scope, request_id, command).await? {
        Body::ClientBindingRegistered(binding) => println!(
            "client_id={} binding_revision={} sequence={}",
            binding.client_id, binding.binding_revision, binding.commit_sequence,
        ),
        Body::ClientBindingUnregistered(binding) => {
            println!("sequence={}", binding.commit_sequence)
        }
        Body::AttentionAcknowledged(ack) => println!(
            "attention_id={} acknowledged_unix_ms={} sequence={}",
            ack.attention_id, ack.acknowledged_unix_ms, ack.commit_sequence,
        ),
        Body::FocusApplied(applied) => {
            let selection = applied
                .selection
                .context("focus response is missing a selection")?;
            println!(
                "client_id={} run_id={} terminal_id={} workspace_id={} tab_id={} pane_id={} view_revision={} sequence={}",
                applied.client_id,
                applied.agent_run_id,
                applied.terminal_id,
                selection.workspace_id,
                selection.tab_id,
                selection.pane_id,
                applied.view_revision,
                applied.commit_sequence,
            );
        }
        _ => bail!("unexpected controller response"),
    }
    Ok(0)
}

fn print_snapshot(cache: &SynchronizedSnapshot) {
    let mut workspaces = 0;
    let mut terminals = 0;
    let mut clients = 0;
    let mut agents = 0;
    let mut requests = 0;
    let mut attention = 0;
    for entry in cache.snapshot().entities() {
        match &entry.body {
            Some(EntityBody::Workspace(_)) => workspaces += 1,
            Some(EntityBody::Terminal(_)) => terminals += 1,
            Some(EntityBody::Client(_)) => clients += 1,
            Some(EntityBody::Agent(_)) => agents += 1,
            Some(EntityBody::Request(_)) => requests += 1,
            Some(EntityBody::Attention(_)) => attention += 1,
            None => {}
        }
    }
    println!(
        "host_id={} server_epoch={} sequence={} workspaces={workspaces} terminals={terminals} clients={clients} agents={agents} requests={requests} attention={attention}",
        cache.session().host_id,
        cache.session().server_epoch,
        cache.snapshot().sequence(),
    );
}

fn print_history(cache: &SynchronizedSnapshot) -> Result<()> {
    ensure!(
        cache
            .snapshot()
            .capabilities()
            .iter()
            .any(|item| item == HISTORY_CAPABILITY),
        "daemon does not expose historical runs"
    );
    for run in cache.snapshot().history() {
        let provider = AgentProvider::try_from(run.provider)?;
        let lifecycle = AgentLifecycle::try_from(run.last_lifecycle)?;
        let process = AgentProcessState::try_from(run.last_process)?;
        let activity = AgentActivity::try_from(run.last_activity)?;
        let evidence = run
            .last_evidence
            .as_ref()
            .context("historical evidence is missing")?;
        println!(
            "{} epoch={} run={} terminal={} provider={provider:?} state=Historical process=Unknown last_lifecycle={lifecycle:?} last_process={process:?} last_activity={activity:?} observed_unix_ms={}",
            cache.session().host_id,
            run.server_epoch,
            run.agent_run_id,
            run.terminal_id,
            evidence.observed_unix_ms,
        );
        for request in &run.requests {
            let kind = InputRequestKind::try_from(request.kind)?;
            let status = InputRequestStatus::try_from(request.status)?;
            println!(
                "  request={} kind={kind:?} status={status:?}",
                request.request_id
            );
        }
        for attention in &run.attention {
            let reason = AttentionReason::try_from(attention.reason)?;
            print!("  attention={} reason={reason:?}", attention.attention_id);
            if let Some(time) = attention.acknowledged_unix_ms {
                print!(" acknowledged_unix_ms={time}");
            }
            println!();
        }
    }
    Ok(())
}

/// Prints a single agent inventory line to stdout for `corvid control agents`.
///
/// This command is an explicit, local, UID-authenticated CLI query rather than
/// routine daemon logging; `session=<provider_session_id>` is included on stdout
/// for local diagnostics and qualification parsers.
fn print_agent(agent: AgentInfo) {
    let provider = AgentProvider::try_from(agent.provider).unwrap_or(AgentProvider::Unspecified);
    let process =
        AgentProcessState::try_from(agent.process).unwrap_or(AgentProcessState::Unspecified);
    let badge = AgentBadge::try_from(agent.badge).unwrap_or(AgentBadge::Unspecified);
    let collection =
        AgentCollection::try_from(agent.collection).unwrap_or(AgentCollection::Unspecified);
    let end = AgentEndReason::try_from(agent.end_reason).unwrap_or(AgentEndReason::Unspecified);
    print!(
        "{} terminal={} provider={provider:?} process={process:?} badge={badge:?} collection={collection:?} end={end:?} pending={} unverified={} resolved={} cancelled={} response={}",
        agent.agent_run_id,
        agent.terminal_id,
        agent.pending_requests,
        agent.unverified_requests,
        agent.resolved_requests,
        agent.cancelled_requests,
        agent.response_observed_unix_ms.is_some(),
    );
    if let Some(time) = agent.prompt_observed_unix_ms {
        let signal = PromptObservation::try_from(agent.prompt_observation).unwrap_or_default();
        print!(" prompt_observation={signal:?} prompt_observed_unix_ms={time}");
    }
    if let Some(process) = agent.process_identity {
        print!(" pid={}", process.pid);
    }
    if let Some(session) = agent.provider_session_id {
        // Explicit local CLI inventory output (not routine daemon logs).
        print!(" session={session}");
    }
    if let Some(parent) = agent.parent_run_id {
        print!(" parent_run={parent}");
    }
    if let Some(actor) = agent.actor_id {
        print!(" actor={actor}");
    }
    if agent.child_coverage_gap {
        print!(" child_coverage_gap=true");
    }
    if let Some(version) = agent.qualified_provider_version {
        print!(" version={version}");
    }
    if let Some(adapter) = agent.adapter {
        let mode = ProviderExecutionMode::try_from(adapter.mode)
            .unwrap_or(ProviderExecutionMode::Unspecified);
        print!(
            " adapter={mode:?} adapter_schema={}",
            adapter.schema_revision
        );
    }
    println!();
}
