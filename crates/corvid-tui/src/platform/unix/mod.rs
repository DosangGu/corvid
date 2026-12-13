mod start;

use std::path::PathBuf;

use anyhow::{Context, Result, bail, ensure};
use corvid_client::{ControlEndpoint, ControllerRequest, ControllerScope};
use corvid_protocol::snapshot::{HISTORY_CAPABILITY, SynchronizedSnapshot};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::snapshot_entity::Body as EntityBody;
use corvid_protocol::wire::{
    AgentActivity, AgentBadge, AgentCollection, AgentEndReason, AgentInfo, AgentLifecycle,
    AgentProcessState, AgentProvider, AttentionReason, HelloResult, LayoutRecovery,
    PersistenceState, TuiInputMode,
};
use uuid::Uuid;

use crate::cli::{ControlRequest, ControllerAction};

pub(crate) use start::{desktop_handoff, ensure, start, upgrade};

pub(crate) async fn run_control_request(runtime: PathBuf, request: ControlRequest) -> Result<u32> {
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
                if let Some(view) = client.pane_writer_view.as_ref() {
                    print!(" view_revision={}", view.view_revision);
                    let mode = TuiInputMode::try_from(view.input_mode)?;
                    print!(" mode={mode:?}");
                    if let Some(keymap) = client.keymap {
                        print!(" keymap_tabs={}", keymap.tabs);
                    }
                    if let Some(location) = &view.selection {
                        print!(
                            " pane-writer={}/{}",
                            location.pane_id, view.lease_generation
                        );
                    }
                } else if let Some(keymap) = client.keymap {
                    print!(" keymap_tabs={}", keymap.tabs);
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
    Ok(())
}

fn print_attention(cache: &SynchronizedSnapshot) {
    for entry in cache.snapshot().entities() {
        let Some(EntityBody::Attention(alert)) = &entry.body else {
            continue;
        };
        let reason =
            AttentionReason::try_from(alert.reason).unwrap_or(AttentionReason::Unspecified);
        println!(
            "run_id={} attention_id={} reason={reason:?} acknowledged={}",
            alert.agent_run_id,
            alert.attention_id,
            alert.acknowledged_unix_ms.is_some(),
        );
    }
}

pub(crate) async fn controller_action(
    runtime: &std::path::Path,
    scope: &ControllerScope,
    request_id: Option<String>,
    action: ControllerAction,
) -> Result<u32> {
    let command = match action {
        ControllerAction::Ack {
            run_id,
            attention_id,
        } => ControllerRequest::Acknowledge {
            run: run_id,
            attention: attention_id,
        },
    };
    let request_id = request_id.unwrap_or_else(|| Uuid::new_v4().to_string());
    match corvid_client::controller(runtime, scope, request_id, command).await? {
        Body::AttentionAcknowledged(ack) => println!(
            "attention_id={} acknowledged_unix_ms={} sequence={}",
            ack.attention_id, ack.acknowledged_unix_ms, ack.commit_sequence,
        ),
        _ => bail!("unexpected controller response"),
    }
    Ok(0)
}

fn print_snapshot(cache: &SynchronizedSnapshot) {
    let mut workspaces = 0;
    let mut terminals = 0;
    let mut clients = 0;
    let mut agents = 0;
    let mut attention = 0;
    for entry in cache.snapshot().entities() {
        match &entry.body {
            Some(EntityBody::Workspace(_)) => workspaces += 1,
            Some(EntityBody::Terminal(_)) => terminals += 1,
            Some(EntityBody::Client(_)) => clients += 1,
            Some(EntityBody::Agent(_)) => agents += 1,
            Some(EntityBody::Attention(_)) => attention += 1,
            None => {}
        }
    }
    println!(
        "host_id={} server_epoch={} sequence={} workspaces={workspaces} terminals={terminals} clients={clients} agents={agents} attention={attention}",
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
            "{} epoch={} run={} terminal={} provider={provider:?} state=Historical last_lifecycle={lifecycle:?} last_process={process:?} last_activity={activity:?} observed_unix_ms={}",
            cache.session().host_id,
            run.server_epoch,
            run.agent_run_id,
            run.terminal_id,
            evidence.observed_unix_ms,
        );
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
        "{} terminal={} provider={provider:?} process={process:?} badge={badge:?} collection={collection:?} end={end:?} pending={} response={}",
        agent.agent_run_id,
        agent.terminal_id,
        agent.pending_requests,
        agent.response_observed_unix_ms.is_some(),
    );
    if let Some(session) = agent.provider_session_id {
        // Explicit local CLI inventory output (not routine daemon logs).
        print!(" session={session}");
    }
    println!();
}
