use std::collections::BTreeSet;

use super::EntityKey;
use super::cache::{Entries, resync};
use crate::ProtocolFault;
use crate::framing::session::valid_id;
use crate::wire::layout_node_state::Body as NodeBody;
use crate::wire::snapshot_entity::Body;
use crate::wire::{
    ClientState, EntityKind, LayoutNodeState, SnapshotEntity, SplitAxis, TuiInputMode,
    ViewSelection, WorkspaceState,
};

type Result<T> = std::result::Result<T, ProtocolFault>;

pub(super) fn key(item: &SnapshotEntity) -> Result<EntityKey> {
    let key = EntityKey::from_entity(item).ok_or_else(|| resync("unknown snapshot entity"))?;
    require(valid_id(&key.id), "invalid entity ID")?;
    Ok(key)
}

pub(super) fn all(entries: &Entries) -> Result<()> {
    validate_layout(entries)?;
    let mut pane_writers = BTreeSet::new();
    let mut live_panes = BTreeSet::new();
    for item in entries.values() {
        entity(entries, item)?;
        if let Some(Body::Client(client)) = &item.body
            && let Some(location) = client
                .pane_writer_view
                .as_ref()
                .and_then(|view| view.selection.as_ref())
        {
            require(
                pane_writers.insert(&location.pane_id),
                "duplicate pane writer",
            )?;
        }
        if let Some(Body::Terminal(terminal)) = &item.body
            && let Some(location) = &terminal.location
        {
            require(
                live_panes.insert(&location.pane_id),
                "pane has more than one live terminal",
            )?;
        }
    }
    Ok(())
}

pub(super) fn entity(entries: &Entries, item: &SnapshotEntity) -> Result<()> {
    match item
        .body
        .as_ref()
        .ok_or_else(|| resync("unknown snapshot entity"))?
    {
        Body::Workspace(_) => Ok(()),
        Body::Terminal(terminal) => {
            let location = terminal
                .location
                .as_ref()
                .ok_or_else(|| resync("terminal location missing"))?;
            require(
                pane_exists(entries, location)
                    && !is_plugin_pane(entries, location)
                    && terminal
                        .program_resume
                        .as_ref()
                        .is_none_or(valid_program_resume_info)
                    && terminal.exit_status.as_ref().is_none_or(valid_exit_status),
                "terminal location is missing from layout",
            )
        }
        Body::Client(client) => client_state(entries, client),
    }
}

fn client_state(entries: &Entries, client: &ClientState) -> Result<()> {
    require(
        client.connection_generation > 0,
        "invalid client generation",
    )?;
    let tty_dimensions = 2..=u32::from(u16::MAX);
    if let Some(view) = &client.pane_writer_view {
        require(
            client.keymap.is_some()
                && view.lease_generation > 0
                && view.view_revision > 0
                && matches!(
                    TuiInputMode::try_from(view.input_mode),
                    Ok(TuiInputMode::Passthrough | TuiInputMode::Command)
                )
                && view.viewport.as_ref().is_some_and(|size| {
                    tty_dimensions.contains(&size.cols) && tty_dimensions.contains(&size.rows)
                })
                && view
                    .selection
                    .as_ref()
                    .is_some_and(|location| terminal_matches(entries, &view.terminal_id, location)),
            "invalid pane writer view",
        )?;
    }
    Ok(())
}

fn validate_layout(entries: &Entries) -> Result<()> {
    let mut ids = BTreeSet::new();
    let mut workspaces = 0;
    let mut tabs = 0;
    let mut nodes = 0;
    for item in entries.values() {
        let Some(Body::Workspace(workspace)) = &item.body else {
            continue;
        };
        workspaces += 1;
        tabs += workspace.tabs.len();
        require(
            workspaces <= 32 && tabs <= 128 && !workspace.tabs.is_empty(),
            "layout exceeds its bounds",
        )?;
        require(
            ids.insert(workspace.workspace_id.as_str()) && valid_display(&workspace.label),
            "invalid workspace",
        )?;
        for tab in &workspace.tabs {
            require(
                valid_id(&tab.tab_id)
                    && ids.insert(tab.tab_id.as_str())
                    && valid_display(&tab.label)
                    && tab.manual_name.as_deref().is_none_or(valid_display),
                "invalid tab",
            )?;
            nodes += tab.nodes.len();
            require(
                nodes <= 1024 && !tab.nodes.is_empty(),
                "invalid pane tree size",
            )?;
            validate_tree(&tab.nodes, &mut ids)?;
        }
    }
    require(workspaces > 0, "snapshot has no layout")
}

fn validate_tree<'a>(nodes: &'a [LayoutNodeState], ids: &mut BTreeSet<&'a str>) -> Result<()> {
    let mut depths = vec![0; nodes.len()];
    depths[0] = 1;
    for (index, node) in nodes.iter().enumerate() {
        require(
            (node.title.is_empty() || valid_display(&node.title))
                && node
                    .resume_info
                    .as_ref()
                    .is_none_or(valid_program_resume_info),
            "invalid pane title",
        )?;
        let depth = depths[index];
        require((1..=32).contains(&depth), "invalid pane tree depth")?;
        match &node.body {
            Some(NodeBody::PaneId(pane)) => {
                require(
                    valid_id(pane) && ids.insert(pane.as_str()),
                    "duplicate or invalid pane",
                )?;
                if let Some(plugin_pane) = &node.plugin_pane {
                    require(
                        crate::valid_plugin_pane_state(plugin_pane)
                            && node.resume_info.is_none()
                            && node.saved_snapshot_unix_secs.is_none(),
                        "invalid plugin pane metadata",
                    )?;
                }
            }
            Some(NodeBody::Split(split)) => {
                require(
                    node.saved_snapshot_unix_secs.is_none() && node.plugin_pane.is_none(),
                    "split node cannot carry snapshot or plugin pane metadata",
                )?;
                require(
                    matches!(
                        SplitAxis::try_from(split.axis),
                        Ok(SplitAxis::Horizontal | SplitAxis::Vertical)
                    ) && split.children.len() >= 2,
                    "invalid pane split",
                )?;
                for child in &split.children {
                    let child = *child as usize;
                    require(
                        child > index && depths.get(child) == Some(&0),
                        "invalid pane tree edge",
                    )?;
                    depths[child] = depth + 1;
                }
            }
            None => return Err(resync("unknown pane node")),
        }
    }
    Ok(())
}

fn workspace<'a>(entries: &'a Entries, id: &str) -> Option<&'a WorkspaceState> {
    match lookup(entries, EntityKind::Workspace, id)? {
        Body::Workspace(workspace) => Some(workspace),
        _ => None,
    }
}

fn pane_exists(entries: &Entries, location: &ViewSelection) -> bool {
    workspace(entries, &location.workspace_id)
        .and_then(|workspace| workspace.tabs.iter().find(|tab| tab.tab_id == location.tab_id))
        .is_some_and(|tab| tab.nodes.iter().any(|node| matches!(&node.body, Some(NodeBody::PaneId(pane)) if pane == &location.pane_id)))
}

fn is_plugin_pane(entries: &Entries, location: &ViewSelection) -> bool {
    workspace(entries, &location.workspace_id)
        .and_then(|workspace| {
            workspace
                .tabs
                .iter()
                .find(|tab| tab.tab_id == location.tab_id)
        })
        .is_some_and(|tab| {
            tab.nodes.iter().any(|node| {
                matches!(&node.body, Some(NodeBody::PaneId(pane)) if pane == &location.pane_id)
                    && node.plugin_pane.is_some()
            })
        })
}

fn terminal_matches(entries: &Entries, id: &str, location: &ViewSelection) -> bool {
    matches!(lookup(entries, EntityKind::Terminal, id),
        Some(Body::Terminal(terminal)) if terminal.location.as_ref() == Some(location))
}

fn lookup<'a>(entries: &'a Entries, kind: EntityKind, id: &str) -> Option<&'a Body> {
    let key = EntityKey {
        kind: kind as i32,
        id: id.to_owned(),
    };
    entries.get(&key)?.body.as_ref()
}

fn valid_display(value: &str) -> bool {
    value.len() <= 1024 && !value.chars().any(char::is_control)
}

fn valid_program_resume_info(info: &crate::wire::ProgramResumeInfo) -> bool {
    !info.program.is_empty()
        && valid_display(&info.program)
        && info.cwd.as_deref().is_none_or(valid_display)
        && info.arg_count <= 64
}

fn valid_exit_status(status: &crate::wire::TerminalExitStatus) -> bool {
    status
        .signal
        .as_deref()
        .is_none_or(|signal| !signal.is_empty() && signal.len() <= 64 && valid_display(signal))
}

fn require(condition: bool, message: &str) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(resync(message))
    }
}
