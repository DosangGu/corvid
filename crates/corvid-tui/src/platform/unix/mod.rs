mod start;

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use corvid_client::{ControlEndpoint, ControllerRequest, ControllerScope};
use corvid_protocol::snapshot::SynchronizedSnapshot;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::snapshot_entity::Body as EntityBody;
use corvid_protocol::wire::{
    AttentionReason, HelloResult, LayoutRecovery, PersistenceState, ProgramPhase, TerminalState,
    TuiInputMode,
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
        ControlRequest::Terminals => {
            let cache = corvid_client::snapshot(&runtime).await?;
            print_terminals(&cache);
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
            "terminal_id={} attention_id={} reason={reason:?} acknowledged={}",
            alert.terminal_id,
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
            terminal_id,
            attention_id,
        } => ControllerRequest::Acknowledge {
            terminal: terminal_id,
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
    let mut attention = 0;
    for entry in cache.snapshot().entities() {
        match &entry.body {
            Some(EntityBody::Workspace(_)) => workspaces += 1,
            Some(EntityBody::Terminal(_)) => terminals += 1,
            Some(EntityBody::Client(_)) => clients += 1,
            Some(EntityBody::Attention(_)) => attention += 1,
            None => {}
        }
    }
    println!(
        "host_id={} server_epoch={} sequence={} workspaces={workspaces} terminals={terminals} clients={clients} attention={attention}",
        cache.session().host_id,
        cache.session().server_epoch,
        cache.snapshot().sequence(),
    );
}

fn print_terminals(cache: &SynchronizedSnapshot) {
    for entry in cache.snapshot().entities() {
        let Some(EntityBody::Terminal(terminal)) = &entry.body else {
            continue;
        };
        print_terminal(terminal);
    }
}

/// Prints a single terminal inventory line to stdout for `corvid control terminals`.
fn print_terminal(terminal: &TerminalState) {
    let location = terminal.location.as_ref();
    let workspace = location.map_or("-", |loc| loc.workspace_id.as_str());
    let tab = location.map_or("-", |loc| loc.tab_id.as_str());
    let pane = location.map_or("-", |loc| loc.pane_id.as_str());
    let app = terminal
        .program_status
        .as_ref()
        .map(|status| status.app.trim())
        .filter(|app| !app.is_empty())
        .unwrap_or("-");
    let phase = terminal.program_status.as_ref().map_or("None", |status| {
        match ProgramPhase::try_from(status.phase).unwrap_or(ProgramPhase::Unspecified) {
            ProgramPhase::Idle => "Idle",
            ProgramPhase::Working => "Working",
            ProgramPhase::Blocked => "Blocked",
            ProgramPhase::Done => "Done",
            ProgramPhase::Error => "Error",
            ProgramPhase::Unspecified => "Unspecified",
        }
    });
    print!(
        "{} pane={pane} workspace={workspace} tab={tab} app={app} phase={phase} response_pending={}",
        terminal.terminal_id, terminal.response_pending,
    );
    if let Some(session) = terminal
        .program_status
        .as_ref()
        .and_then(|status| status.session_id.as_deref())
    {
        print!(" session={session}");
    }
    println!();
}
