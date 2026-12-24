use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use compio::time::timeout;
use corvid_protocol::wire::PaneRestoreStatus;
use corvid_protocol::{
    COMMAND_TIMEOUT, CREATE_VIEW_CAPABILITY, MOVE_TAB_CAPABILITY, ProtocolFault,
};
use uuid::Uuid;

use crate::transport::endpoint::TuiConnection;
use crate::view_state;
use crate::{AttachRecovery, ControlEndpoint};
use tty::Tty;

mod config;
mod keys;
mod kitty_dnd;
mod kitty_graphics;
mod kitty_keyboard;
mod negotiate;
mod pump;
mod recovery;
mod route;
mod tty;
mod tty_ui;

use config::KeyboardProtocolMode as Mode;
pub use config::{
    KeyBinding, KeyboardProtocolMode, TuiKeybindingOverrides, TuiKeybindings,
    parse_palette_key_args,
};
use kitty_keyboard::KeyTranslator;
use negotiate::{request_attach, workspace_ui};
use pump::Interactive;
use recovery::{
    can_restore, can_use_saved_focus, check_recovery_scope, confirm_recovery_shell, restore_pane,
};
use tty_ui::TerminalNotificationMode;

pub(super) const INPUT_CHUNK: usize = 8192;

#[derive(Debug)]
pub struct ViewRestoreFailed {
    source: anyhow::Error,
}

impl ViewRestoreFailed {
    pub fn new(source: anyhow::Error) -> Self {
        Self { source }
    }

    pub fn cause(&self) -> &anyhow::Error {
        &self.source
    }
}

impl std::fmt::Display for ViewRestoreFailed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Cannot restore the previous terminal view.")
    }
}

impl std::error::Error for ViewRestoreFailed {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}
#[cfg(not(unix))]
pub(super) const RESIZE_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone)]
pub struct AttachOptions {
    /// Persist TUI navigation separately from Desktop. Explicit tab or pane selection takes precedence.
    pub remember_view: bool,
    pub launch: Option<Vec<OsString>>,
    pub take_over: bool,
    /// Open a shell only when there is no live terminal to join.
    pub launch_if_empty: bool,
    pub escape_delay: Duration,
    pub restore_cwd: bool,
    pub workspace: Option<String>,
    pub tab: Option<String>,
    pub pane: Option<String>,
    pub new_workspace: Option<String>,
    pub workspace_directory: Option<String>,
    pub new_tab: Option<String>,
    /// The tab ID and its destination workspace ID.
    pub move_tab: Option<(Uuid, Uuid)>,
    /// Optional CLI overrides for keyboard protocol and keybindings.
    pub keybindings: config::TuiKeybindingOverrides,
}

impl Default for AttachOptions {
    fn default() -> Self {
        Self {
            remember_view: false,
            launch: None,
            take_over: false,
            launch_if_empty: false,
            escape_delay: Duration::from_millis(100),
            restore_cwd: false,
            workspace: None,
            tab: None,
            pane: None,
            new_workspace: None,
            workspace_directory: None,
            new_tab: None,
            move_tab: None,
            keybindings: config::TuiKeybindingOverrides::default(),
        }
    }
}

pub fn check_tty() -> Result<()> {
    Tty::check().map(|_| ())
}

pub async fn attach(runtime: &Path, options: AttachOptions) -> Result<u32> {
    run_compio({
        let runtime = runtime.to_owned();
        move || async move { attach_terminal(&runtime, options).await }
    })
    .await
}

async fn run_compio<T, F, Run>(run: Run) -> Result<T>
where
    T: Send + 'static,
    F: Future<Output = Result<T>>,
    Run: FnOnce() -> F + Send + 'static,
{
    let (_stop_on_drop, stopped) = corvid_async::oneshot::channel::<()>();
    let (finished, result) = corvid_async::oneshot::channel();
    std::thread::Builder::new()
        .name("corvid-tui".into())
        .spawn(move || {
            let outcome = compio::runtime::Runtime::new()
                .map_err(anyhow::Error::from)
                .and_then(|runtime| {
                    runtime.block_on(async move {
                        // A cancelled caller releases the socket and restores terminal mode.
                        corvid_async::select! {
                            result = run() => result,
                            _ = stopped => bail!("terminal session was cancelled"),
                        }
                    })
                });
            let _ = finished.send(outcome);
        })?;
    result.await.context("terminal session worker stopped")?
}

async fn attach_terminal(runtime: &Path, mut options: AttachOptions) -> Result<u32> {
    Tty::check()?;
    let keybindings = TuiKeybindings::load(&options.keybindings)?;
    let (viewport, mut cell_width_px, mut cell_height_px) = Tty::viewport_with_cell_size()?;
    let mut required = vec!["attach.v1".into(), "render.v1".into(), "paste.v1".into()];
    if options.take_over {
        ensure!(
            options.launch.is_none()
                && !options.launch_if_empty
                && options.new_workspace.is_none()
                && options.new_tab.is_none()
                && options.move_tab.is_none(),
            "pane takeover requires an existing terminal"
        );
        required.push(corvid_protocol::SESSION_CLIENTS_CAPABILITY.into());
    }
    let store = options.remember_view.then(view_state::tui_store).flatten();
    let saved_target = view_state::tui_target(runtime)?;
    let offer_recovery = can_restore(&options);
    let restore = offer_recovery
        .then(|| {
            store
                .as_ref()
                .and_then(|store| store.for_target(&saved_target))
        })
        .flatten();
    let recorder = store.as_ref().and_then(|store| match store.recorder() {
        Ok(recorder) => Some(recorder),
        Err(error) => {
            eprintln!("corvid: could not save TUI views: {error:#}");
            None
        }
    });
    let move_tab = options.move_tab;
    if move_tab.is_some() {
        required.push(MOVE_TAB_CAPABILITY.into());
    }
    if options.pane.is_some() || restore.is_some() {
        required.push(CREATE_VIEW_CAPABILITY.into());
    }
    let connection = connect(runtime, required.clone()).await?;
    if let Some(saved) = restore {
        ensure!(
            connection.session().host_id == saved.host_id.to_string(),
            ProtocolFault::new(
                "HostMismatch",
                "the saved connection points to a different host"
            )
        );
        let snapshot = crate::ControlEndpoint::Local(runtime.to_owned())
            .view_snapshot(
                &connection.session().host_id,
                &connection.session().server_epoch,
            )
            .await?;
        let view = saved
            .resolve(&snapshot)
            .map_err(|source| anyhow::Error::from(ViewRestoreFailed::new(source)))?;
        options.workspace = Some(view.workspace_id);
        options.tab = Some(view.tab_id);
        options.pane = Some(view.pane_id);
        options.launch_if_empty = false;
    }
    let escape_delay = options.escape_delay;
    let scope = connection.session().clone();
    let mut preferred = None;
    let mut initial = options.clone();
    if can_use_saved_focus(&options)
        && scope
            .capabilities
            .iter()
            .any(|cap| cap == CREATE_VIEW_CAPABILITY)
        && let Some(workspace) = &options.workspace
        && let Some(saved) = store
            .as_ref()
            .and_then(|store| store.for_workspace(&saved_target, &scope.host_id, workspace))
        && let Ok(snapshot) = ControlEndpoint::Local(runtime.to_owned())
            .view_snapshot(&scope.host_id, &scope.server_epoch)
            .await
        && let Some(view) = saved.preferred_live_pane(&snapshot)
    {
        initial.tab = Some(view.tab_id.clone());
        initial.pane = Some(view.pane_id.clone());
        preferred = Some(view);
    }
    let shutdown = attach_shutdown()?;
    corvid_async::pin!(shutdown);
    let probe = corvid_async::select! {
        biased;
        result = &mut shutdown => return result.map(|()| 0),
        probe = crate::attach::tty::colors::probe_tty() => probe,
    };
    if (cell_width_px == 0 || cell_height_px == 0)
        && let Some((w, h)) = probe.cell_size_px
    {
        cell_width_px = w;
        cell_height_px = h;
    }
    let cell_size = (cell_width_px, cell_height_px);
    let (kitty_keyboard_supported, client_disambiguate) = match keybindings.keyboard_protocol {
        Mode::Auto => (probe.kitty_keyboard, probe.kitty_keyboard),
        Mode::Kitty => (true, true),
        Mode::Legacy => (false, false),
    };
    let enhanced_keyboard = client_disambiguate || cfg!(windows);
    let palette_shortcut_hint = keybindings.active_palette_hint(enhanced_keyboard);
    let mut attached = timeout(
        COMMAND_TIMEOUT,
        request_attach(
            connection,
            viewport,
            cell_size,
            &probe,
            initial,
            offer_recovery,
            true,
            palette_shortcut_hint.clone(),
        ),
    )
    .await?;
    if let Some(view) = preferred.as_ref() {
        match &attached {
            Ok((_, _, selection)) => ensure!(
                selection.as_ref() == Some(view),
                "daemon attached to a different pane than requested"
            ),
            Err(error) if view_state::workspace_preference_missed(error) => {
                let connection = connect(runtime, required.clone()).await?;
                check_recovery_scope(&scope, connection.session())?;
                attached = timeout(
                    COMMAND_TIMEOUT,
                    request_attach(
                        connection,
                        viewport,
                        cell_size,
                        &probe,
                        options.clone(),
                        false,
                        true,
                        palette_shortcut_hint.clone(),
                    ),
                )
                .await?;
            }
            Err(_) => {}
        }
    }
    let (connection, route, selection) = match attached {
        Ok(attached) => attached,
        Err(error) => {
            let mut offer = error.downcast::<AttachRecovery>()?;
            let mut expected_terminal = None;
            if offer.should_resume() {
                eprintln!("Restoring saved session…");
                offer.pane = restore_pane(runtime, &scope, &offer.view).await?;
                if matches!(
                    offer.pane.status(),
                    PaneRestoreStatus::Resumed | PaneRestoreStatus::Existing
                ) {
                    expected_terminal = Some(
                        offer
                            .pane
                            .terminal_id
                            .take()
                            .context("missing recovered terminal")?,
                    );
                }
            }
            if expected_terminal.is_none() {
                let confirmed = corvid_async::select! {
                    biased;
                    result = &mut shutdown => return result.map(|()| 0),
                    confirmed = confirm_recovery_shell(&offer) => confirmed?,
                };
                if !confirmed {
                    return Ok(0);
                }
            }
            let view = offer.view;
            options.workspace = Some(view.workspace_id.clone());
            options.tab = Some(view.tab_id.clone());
            options.pane = Some(view.pane_id.clone());
            options.launch_if_empty = false;
            options.launch = expected_terminal.is_none().then(Vec::new);
            let connection = connect(runtime, required).await?;
            check_recovery_scope(&scope, connection.session())?;
            let attached = timeout(
                COMMAND_TIMEOUT,
                request_attach(
                    connection,
                    viewport,
                    cell_size,
                    &probe,
                    options,
                    false,
                    false,
                    palette_shortcut_hint.clone(),
                ),
            )
            .await??;
            ensure!(
                attached.2.as_ref() == Some(&view)
                    && expected_terminal
                        .as_ref()
                        .is_none_or(|id| attached.1.terminal_id == *id),
                ProtocolFault::new("TargetGone", "the recovery pane changed before attach")
            );
            attached
        }
    };
    let notification = TerminalNotificationMode::negotiate(connection.session());
    let initial_pane = selection
        .as_ref()
        .map(|s| s.pane_id.clone())
        .unwrap_or_default();
    if let (Some(recorder), Some(selection)) = (&recorder, selection) {
        recorder.record(
            saved_target.clone(),
            &connection.session().host_id,
            &selection,
        );
    }
    let kitty_graphics_enabled = probe.kitty_graphics
        && connection
            .session()
            .capabilities
            .iter()
            .any(|name| name == corvid_protocol::KITTY_GRAPHICS_CAPABILITY);
    let kitty_dnd_enabled = probe.kitty_graphics
        && connection
            .session()
            .capabilities
            .iter()
            .any(|name| name == corvid_protocol::KITTY_DND_CAPABILITY);
    let palette_v2 = connection
        .session()
        .capabilities
        .iter()
        .any(|name| name == corvid_protocol::TUI_PALETTE_V2_CAPABILITY);
    corvid_async::select! {
        // Register signals before entering raw mode. A signal can interrupt a
        // partial write, so drop the connection to fence the route on EOF.
        biased;
        result = &mut shutdown => result.map(|()| 0),
        result = async {
            let mouse = workspace_ui(&connection);
            let tty = Tty::enter(mouse)?;
            if kitty_graphics_enabled {
                tty.enable_kitty_graphics();
            }
            if kitty_dnd_enabled {
                tty.enable_kitty_dnd();
            }
            tty.set_alternate_screen_active(true);
            timeout(COMMAND_TIMEOUT, tty.write_all(b"\x1b[?1049h\x1b[?2004h")).await??;
            let translator = KeyTranslator::new(keybindings, enhanced_keyboard);
            let mut client = Interactive::new(
                connection,
                viewport,
                route,
                escape_delay,
                notification,
                kitty_graphics_enabled,
                kitty_dnd_enabled,
                kitty_keyboard_supported,
                client_disambiguate,
                translator,
                palette_v2,
                initial_pane,
                cell_size,
            );
            let initial_modes = client.terminal_modes.initial_bytes();
            if !initial_modes.is_empty() {
                tty.set_kitty_keyboard_active(client.terminal_modes.outer_kitty_flags != 0);
                timeout(COMMAND_TIMEOUT, tty.write_all(&initial_modes)).await??;
            }
            client.saved_view = recorder.map(|recorder| (recorder, saved_target));
            client.configure_layout(&tty, move_tab).await?;
            client.run(&tty).await
        } => result,
    }
}

fn attach_shutdown() -> Result<impl Future<Output = Result<()>>> {
    Ok(async {
        #[cfg(unix)]
        {
            use compio::signal::unix::signal;
            use nix::libc::{SIGHUP, SIGTERM};
            corvid_async::select! {
                result = signal(SIGTERM) => result?,
                result = signal(SIGHUP) => result?,
                result = compio::signal::ctrl_c() => result?,
            }
        }
        #[cfg(windows)]
        compio::signal::windows::ctrl_break().await?;
        Ok(())
    })
}

async fn connect(runtime: &Path, required: Vec<String>) -> Result<TuiConnection> {
    TuiConnection::connect_local(runtime, required).await
}

#[cfg(test)]
mod restore_tests {
    #[cfg(windows)]
    use super::pump::peer_disconnected;
    use super::*;
    use crate::transport::compio_connection::LocalConnection as Connection;
    use corvid_core::Viewport;
    use corvid_protocol::wire::envelope::Body;
    use corvid_protocol::wire::{FrameApplied, RouteToken};
    use corvid_protocol::{
        CompioFrameReader as FrameReader, CompioFrameWriter as FrameWriter, PeerRole, Session,
    };

    #[cfg(unix)]
    #[compio::test]
    async fn a_closed_frame_acknowledgement_can_read_the_queued_terminal_exit() -> Result<()> {
        return run_compio(acknowledgement_after_peer_close).await;
    }

    #[cfg(unix)]
    async fn acknowledgement_after_peer_close() -> Result<()> {
        use corvid_protocol::FrameRole;
        use corvid_protocol::wire::TerminalExited;

        for exit_code in [Some(7), None] {
            let (client, daemon) = {
                let (client, daemon) = std::os::unix::net::UnixStream::pair()?;
                (
                    compio::net::UnixStream::from_std(client)?,
                    compio::net::UnixStream::from_std(daemon)?,
                )
            };
            let (read, write) = client.into_split();
            let (daemon_read, daemon_write) = daemon.into_split();
            let mut writer = FrameWriter::start(write, FrameRole::StructuredOnly).await?;
            let mut daemon_writer = FrameWriter::start(daemon_write, FrameRole::TuiOutput).await?;
            let daemon_reader = FrameReader::start(daemon_read, FrameRole::StructuredOnly).await?;
            let reader = FrameReader::start(read, FrameRole::TuiOutput).await?;
            // Close the outbound half explicitly so the acknowledgement is
            // guaranteed to fail even if the peer's close has not propagated.
            writer.shutdown().await?;
            let session = Session {
                role: PeerRole::Tui,
                protocol_minor: corvid_protocol::PROTOCOL_MINOR,
                host_id: Uuid::new_v4().to_string(),
                server_epoch: Uuid::new_v4().to_string(),
                controller_id: None,
                capabilities: Vec::new(),
                daemon_version: None,
                client_version: None,
                min_compatible_client_version: None,
            };
            let route = RouteToken {
                terminal_id: Uuid::new_v4().to_string(),
                ..Default::default()
            };
            if let Some(exit_code) = exit_code {
                daemon_writer
                    .envelope(&session.envelope(
                        None,
                        Body::TerminalExited(TerminalExited {
                            terminal_id: route.terminal_id.clone(),
                            exit_code,
                            signal: None,
                        }),
                    ))
                    .await?;
            }
            drop(daemon_writer);
            drop(daemon_reader);

            let mut client = Interactive::new(
                TuiConnection::from_compio(Connection {
                    session,
                    reader,
                    writer,
                })
                .await,
                Viewport::new(80, 24)?,
                route,
                Duration::ZERO,
                None,
                false,
                false,
                false,
                false,
                KeyTranslator::new(TuiKeybindings::default(), false),
                false,
                String::new(),
                (0, 0),
            );
            let result = client
                .acknowledge_frame(FrameApplied {
                    render_generation: 1,
                    frame_id: 1,
                })
                .await;
            if exit_code.is_some() {
                assert_eq!(result?, exit_code);
            } else {
                assert!(result.is_err(), "an unexpected closure must still fail");
            }
        }
        Ok(())
    }

    #[cfg(windows)]
    #[compio::test]
    async fn closed_named_pipe_preserves_the_queued_terminal_status() -> Result<()> {
        use compio::io::util::Splittable;
        use corvid_protocol::FrameRole;
        use corvid_protocol::windows::{CompioPipeListener, open_compio_pipe};
        use corvid_protocol::wire::{Detach, TerminalExited};
        use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_PIPE_NOT_CONNECTED};

        assert!(peer_disconnected(&std::io::Error::from_raw_os_error(
            ERROR_PIPE_NOT_CONNECTED as i32
        )));
        assert!(!peer_disconnected(&std::io::Error::from_raw_os_error(
            ERROR_ACCESS_DENIED as i32
        )));

        for expected in [Some(0), Some(7), None] {
            let instance = Uuid::new_v4().simple().to_string();
            let mut listener = CompioPipeListener::bind(&instance)?;
            let (read, write) = timeout(COMMAND_TIMEOUT, open_compio_pipe(&instance))
                .await??
                .split();
            let mut daemon = timeout(COMMAND_TIMEOUT, listener.accept()).await??;
            let session = Session {
                role: PeerRole::Tui,
                protocol_minor: corvid_protocol::PROTOCOL_MINOR,
                host_id: Uuid::new_v4().to_string(),
                server_epoch: Uuid::new_v4().to_string(),
                controller_id: None,
                capabilities: Vec::new(),
                daemon_version: None,
                client_version: None,
                min_compatible_client_version: None,
            };
            let route = RouteToken {
                terminal_id: Uuid::new_v4().to_string(),
                ..Default::default()
            };
            let final_event = match expected {
                Some(0) => Some(Body::Detach(Detach {})),
                Some(exit_code) => Some(Body::TerminalExited(TerminalExited {
                    terminal_id: route.terminal_id.clone(),
                    exit_code,
                    signal: None,
                })),
                None => None,
            };
            {
                let mut daemon_writer =
                    FrameWriter::start(&mut daemon, FrameRole::TuiOutput).await?;
                if let Some(event) = final_event {
                    daemon_writer
                        .envelope(&session.envelope(None, event))
                        .await?;
                }
            }
            let writer = FrameWriter::start(write, FrameRole::StructuredOnly).await?;
            let reader = FrameReader::start(read, FrameRole::TuiOutput).await?;
            let mut client = Interactive::new(
                TuiConnection::from_compio(Connection {
                    session,
                    reader,
                    writer,
                })
                .await,
                Viewport::new(80, 24)?,
                route,
                Duration::ZERO,
                None,
                false,
                false,
                false,
                false,
                KeyTranslator::new(TuiKeybindings::default(), false),
                false,
                String::new(),
                (0, 0),
            );
            if expected.is_some() {
                // Wait until the reader has queued the status before closing the server handle.
                timeout(COMMAND_TIMEOUT, async {
                    while !client.connection.has_queued_frame() {
                        compio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
                .await
                .context("waiting for the queued status")?;
            }
            drop(daemon);
            let result = client
                .acknowledge_frame(FrameApplied {
                    render_generation: 1,
                    frame_id: 1,
                })
                .await;
            if expected.is_some() {
                assert_eq!(result?, expected);
            } else {
                assert!(
                    result.is_err(),
                    "a pipe closure without a final status must fail"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn explicit_selection_launch_and_layout_commands_override_saved_views() {
        let remembered = || AttachOptions {
            remember_view: true,
            ..Default::default()
        };
        assert!(can_restore(&remembered()));
        assert!(!can_restore(&AttachOptions::default()));
        for options in [
            AttachOptions {
                workspace: Some(Uuid::new_v4().to_string()),
                ..remembered()
            },
            AttachOptions {
                tab: Some(Uuid::new_v4().to_string()),
                ..remembered()
            },
            AttachOptions {
                pane: Some(Uuid::new_v4().to_string()),
                ..remembered()
            },
            AttachOptions {
                launch: Some(Vec::new()),
                ..remembered()
            },
            AttachOptions {
                take_over: true,
                ..remembered()
            },
            AttachOptions {
                new_workspace: Some("Example".into()),
                ..remembered()
            },
            AttachOptions {
                new_tab: Some("Example".into()),
                ..remembered()
            },
        ] {
            assert!(!can_restore(&options));
        }
    }

    #[test]
    fn tui_terminal_modes_sync_and_clear_idempotently() {
        let mut modes = super::tty_ui::TuiTerminalModes::new(true, true);
        assert_eq!(modes.initial_bytes(), b"\x1b[=1;1u");
        assert_eq!(modes.outer_kitty_flags, 1);

        let mut header = corvid_protocol::wire::RenderHeader {
            kitty_keyboard_flags: Some(5),
            focus_events: Some(true),
            pointer_shape: Some(corvid_protocol::wire::PointerShape::Pointer.into()),
            tui_overlay_active: Some(true),
            ..Default::default()
        };
        let sync1 = String::from_utf8(modes.sync(&header)).unwrap();
        assert_eq!(sync1, "\x1b[=5;1u\x1b[?1004h\x1b]22;pointer\x1b\\");
        assert!(modes.tui_overlay_active);
        assert_eq!(modes.inner_kitty_flags, 5);
        assert!(modes.sync(&header).is_empty());

        header.pointer_shape = Some(corvid_protocol::wire::PointerShape::Unspecified.into());
        assert_eq!(modes.sync(&header), b"\x1b]22;\x1b\\");

        // View change keeps client disambiguate baseline (flag 1) active.
        let cleared = String::from_utf8(modes.clear_for_view_change()).unwrap();
        assert_eq!(cleared, "\x1b[=1;1u\x1b[?1004l");
        assert!(!modes.tui_overlay_active);
        assert_eq!(modes.inner_kitty_flags, 0);
        assert_eq!(modes.outer_kitty_flags, 1);
        assert!(modes.clear_for_view_change().is_empty());

        // Legacy mode never enables outer Kitty keyboard flags.
        let mut legacy = super::tty_ui::TuiTerminalModes::new(false, false);
        assert!(legacy.initial_bytes().is_empty());
        let legacy_sync = String::from_utf8(legacy.sync(&header)).unwrap();
        assert!(!legacy_sync.contains("\x1b[="));
        assert_eq!(legacy.outer_kitty_flags, 0);
    }
}
