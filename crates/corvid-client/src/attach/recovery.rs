use std::path::Path;

use anyhow::{Context, Result, ensure};
use corvid_protocol::wire::{AgentRestoreMode, PaneRestoreResult, RestoreWorkspace, ViewSelection};
use corvid_protocol::{ProtocolFault, Session};

use super::AttachOptions;
use crate::attach::tty::Tty;
use crate::{AttachRecovery, ControlEndpoint};
pub(super) fn can_restore(options: &AttachOptions) -> bool {
    options.workspace.is_none() && !options.take_over && can_use_saved_focus(options)
}

pub(super) fn can_use_saved_focus(options: &AttachOptions) -> bool {
    options.remember_view
        && options.tab.is_none()
        && options.pane.is_none()
        && options.launch.is_none()
        && options.agent.is_none()
        && !options.restore_cwd
        && options.new_workspace.is_none()
        && options.workspace_directory.is_none()
        && options.new_tab.is_none()
        && options.claim_workspaces.is_empty()
        && options.move_tab.is_none()
}

pub(super) async fn confirm_recovery_shell(offer: &AttachRecovery) -> Result<bool> {
    let tty = Tty::enter(false)?;
    let reason = offer.pane.error.as_ref().map_or_else(
        || "Could not restore the saved agent conversation.".to_owned(),
        |error| corvid_protocol::sanitize_fault_message(&error.message),
    );
    tty.write_all(format!("{reason}\r\n[S] Open shell  [Esc] Cancel\r\n").as_bytes())
        .await?;
    let mut key = [0];
    loop {
        if tty.read(&mut key).await? == 0 {
            return Ok(false);
        }
        match key[0].to_ascii_lowercase() {
            b's' => return Ok(true),
            3 | 4 | 27 => return Ok(false),
            _ => {}
        }
    }
}

pub(super) fn check_recovery_scope(original: &Session, current: &Session) -> Result<()> {
    ensure!(
        original.host_id == current.host_id && original.server_epoch == current.server_epoch,
        ProtocolFault::new("TargetGone", "the daemon changed while recovering the pane")
    );
    Ok(())
}

pub(super) async fn restore_pane(
    runtime: &Path,
    scope: &Session,
    view: &ViewSelection,
) -> Result<PaneRestoreResult> {
    let mut link = ControlEndpoint::Local(runtime.to_owned())
        .interactive(vec![corvid_protocol::RESTORE_AGENTS_CAPABILITY.into()])
        .await?;
    check_recovery_scope(scope, link.session())?;
    let result = link
        .restore_workspace(RestoreWorkspace {
            workspace_id: view.workspace_id.clone(),
            pane_id: Some(view.pane_id.clone()),
            mode: AgentRestoreMode::Resume as i32,
        })
        .await?;
    let pane = result
        .panes
        .into_iter()
        .next()
        .context("missing recovered pane")?;
    ensure!(
        pane.location.as_ref() == Some(view),
        "the restore result targeted a different pane"
    );
    Ok(pane)
}
