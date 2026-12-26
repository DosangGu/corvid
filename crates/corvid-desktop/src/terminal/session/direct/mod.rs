mod driver;
mod layout;
mod pty;

pub(super) use driver::DirectDriver;

#[cfg(test)]
mod tests {
    use super::driver::DirectWorkspace;
    #[cfg(windows)]
    use super::pty::build_command;
    use crate::terminal::session::{AttachTarget, Destination, Grid, Session};
    use corvid_async::mpsc;
    use corvid_client::SshAlias;
    use corvid_core::Viewport;
    use corvid_protocol::wire::reorder_tab::Placement;
    use corvid_protocol::wire::{SplitAxis, TabStep, create_view::Target};
    use corvid_vt::TerminalScreen;

    async fn wait_for_shell_prompt(session: &Session, pane_id: &str) {
        let timeout_secs = if cfg!(windows) { 15 } else { 5 };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
        while std::time::Instant::now() < deadline {
            if let Some(screen) = session.screen_snapshot(pane_id) {
                let contents = screen.contents();
                let ready = if cfg!(windows) {
                    contents.lines().any(|line| {
                        let trimmed = line.trim_end();
                        trimmed.ends_with('>') || trimmed.ends_with('\u{276f}')
                    })
                } else {
                    !contents.trim().is_empty()
                };
                if ready {
                    return;
                }
            }
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    #[test]
    fn destination_direct_mode_helpers_round_trip() {
        assert!(!Destination::Local.is_direct());
        assert!(Destination::DirectLocal.is_direct());
        assert_eq!(Destination::DirectLocal.remote_host_label(), None);
        assert_eq!(
            Destination::Local.with_daemon_mode(false),
            Destination::DirectLocal
        );
        assert_eq!(
            Destination::DirectLocal.with_daemon_mode(true),
            Destination::Local
        );

        let alias = SshAlias::new("build".into()).unwrap();
        let ssh = Destination::Ssh(alias.clone());
        let direct_ssh = Destination::DirectSsh(alias);
        assert!(!ssh.is_direct());
        assert!(direct_ssh.is_direct());
        assert!(direct_ssh.remote().is_none());
        assert_eq!(direct_ssh.remote_host_label().as_deref(), Some("build"));
        assert_eq!(ssh.with_daemon_mode(false), direct_ssh);
        assert_eq!(direct_ssh.with_daemon_mode(true), ssh);

        #[cfg(windows)]
        {
            let distro = corvid_client::WslDistribution::new("Ubuntu".into()).unwrap();
            let wsl = Destination::Wsl(distro.clone());
            let direct_wsl = Destination::DirectWsl(distro);
            assert!(!wsl.is_direct());
            assert!(direct_wsl.is_direct());
            assert!(direct_wsl.remote().is_none());
            assert_eq!(direct_wsl.remote_host_label().as_deref(), Some("Ubuntu"));
            assert_eq!(wsl.with_daemon_mode(false), direct_wsl);
            assert_eq!(direct_wsl.with_daemon_mode(true), wsl);
        }
    }

    #[cfg(windows)]
    #[test]
    fn direct_wsl_build_command_sets_distribution_and_cd() {
        let distro = corvid_client::WslDistribution::new("Ubuntu".into()).unwrap();
        let dest = Destination::DirectWsl(distro);

        let default_cmd = build_command(&dest, None).unwrap();
        let default_argv: Vec<String> = default_cmd
            .get_argv()
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            default_argv,
            vec!["wsl.exe", "--distribution", "Ubuntu", "--cd", "~"]
        );

        let dir_cmd = build_command(&dest, Some("/tmp")).unwrap();
        let dir_argv: Vec<String> = dir_cmd
            .get_argv()
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            dir_argv,
            vec!["wsl.exe", "--distribution", "Ubuntu", "--cd", "/tmp"]
        );
    }

    #[compio::test]
    async fn direct_local_session_runs_shell_tabs_and_splits_without_daemon() {
        let (session, _job, _prompts, _activations) = crate::terminal::session::Session::start(
            Destination::DirectLocal,
            corvid_client::view_state::ViewStore::new(std::env::temp_dir()),
            AttachTarget::Direct {
                workspace_id: None,
                label: Some("Direct Test".into()),
                directory: None,
            },
            true,
            crate::terminal::session::ParkedConnections::default(),
        )
        .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !session.ui().connected && std::time::Instant::now() < deadline {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(session.ui().connected);
        assert!(session.ui().direct_mode);
        assert!(session.ui().message.is_empty());

        let initial_tabs = session.ui().inventory.as_ref().unwrap().workspaces[0]
            .tabs
            .len();
        assert_eq!(initial_tabs, 1);

        session.create(Target::TabLabel("Second".into()));
        let tab_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while session
            .ui()
            .inventory
            .as_ref()
            .is_none_or(|inv| inv.workspaces[0].tabs.len() < 2)
            && std::time::Instant::now() < tab_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(
            session.ui().inventory.as_ref().unwrap().workspaces[0]
                .tabs
                .len(),
            2
        );

        session.create(Target::SplitAxis(SplitAxis::Horizontal as i32));
        let split_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while session
            .ui()
            .inventory
            .as_ref()
            .is_none_or(|inv| inv.terminals.len() < 3)
            && std::time::Instant::now() < split_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(session.ui().inventory.as_ref().unwrap().terminals.len(), 3);

        let active_pane = session.ui().selected.as_ref().unwrap().pane_id.clone();
        wait_for_shell_prompt(&session, &active_pane).await;
        #[cfg(windows)]
        let marker_cmd = b"echo ('DIRECT-' + 'OK-123')\r".to_vec();
        #[cfg(not(windows))]
        let marker_cmd = b"printf 'DIRECT-OK-123\\n'\n".to_vec();
        assert!(session.send(&active_pane, marker_cmd.clone(), false));
        let start = std::time::Instant::now();
        let text_deadline = start + std::time::Duration::from_secs(10);
        let mut resent = false;
        let mut saw_marker = false;
        while std::time::Instant::now() < text_deadline {
            if let Some(screen) = session.screen_snapshot(&active_pane)
                && screen.contents().contains("DIRECT-OK-123")
            {
                saw_marker = true;
                break;
            }
            if !resent && start.elapsed() >= std::time::Duration::from_secs(2) {
                resent = true;
                let _ = session.send(&active_pane, marker_cmd.clone(), false);
            }
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(saw_marker, "expected direct PTY output on screen");
    }

    #[test]
    fn direct_screen_handles_queries_reflow_and_scrollback_history() {
        let viewport = Viewport::new(10, 3).unwrap();
        let mut screen = TerminalScreen::new(viewport).unwrap();

        assert_eq!(screen.process(b"\x1b[c").unwrap(), b"\x1b[?6c");
        assert_eq!(screen.process(b"\x1b[5n").unwrap(), b"\x1b[0n");
        screen.process(b"\x1b[3;5H\x1b[").unwrap();
        assert_eq!(screen.process(b"6n").unwrap(), b"\x1b[3;5R");

        screen
            .process(b"\x1b[2J\x1b[Habcdefghijkl\r\nsecond")
            .unwrap();
        screen.resize(Viewport::new(20, 4).unwrap()).unwrap();
        let history = screen.history().unwrap();
        assert!(history.lines.iter().any(|line| line == "abcdefghijkl"));
    }

    #[compio::test]
    async fn direct_session_preserves_requested_workspace_id_and_stops_cleanly() {
        let requested_id = "direct-workspace-123".to_owned();
        let (session, mut job, _prompts, _activations) = crate::terminal::session::Session::start(
            Destination::DirectLocal,
            corvid_client::view_state::ViewStore::new(std::env::temp_dir()),
            AttachTarget::Direct {
                workspace_id: Some(requested_id.clone()),
                label: Some("Direct Preserved".into()),
                directory: None,
            },
            true,
            crate::terminal::session::ParkedConnections::default(),
        )
        .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !session.ui().connected && std::time::Instant::now() < deadline {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let ui = session.ui();
        assert!(ui.connected);
        assert_eq!(
            ui.selected
                .as_ref()
                .map(|selected| selected.workspace_id.as_str()),
            Some(requested_id.as_str())
        );
        assert_eq!(
            ui.inventory
                .as_ref()
                .and_then(|inv| inv.workspaces.first())
                .map(|ws| ws.workspace_id.as_str()),
            Some(requested_id.as_str())
        );

        job.stop(false);
        let stop_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !job.finished() && std::time::Instant::now() < stop_deadline {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(job.finished());
        job.join();

        let ui = session.ui();
        assert!(!ui.connected);
        assert!(ui.closed_view);
    }

    #[compio::test]
    async fn direct_output_preserves_view_epoch_and_mouse_drag_route() {
        use crate::terminal::session::{
            MouseAction, MouseButtonCode, MouseEventReport, WheelTarget,
        };
        use corvid_protocol::wire::MouseTrackingMode;

        let (session, _job, _prompts, _activations) = crate::terminal::session::Session::start(
            Destination::DirectLocal,
            corvid_client::view_state::ViewStore::new(std::env::temp_dir()),
            AttachTarget::Direct {
                workspace_id: None,
                label: Some("Direct Mouse".into()),
                directory: None,
            },
            true,
            crate::terminal::session::ParkedConnections::default(),
        )
        .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !session.ui().connected && std::time::Instant::now() < deadline {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(session.ui().connected);
        let active_pane = session.ui().selected.as_ref().unwrap().pane_id.clone();

        wait_for_shell_prompt(&session, &active_pane).await;

        #[cfg(not(windows))]
        let mouse_cmd = b"printf '\\033[?1002h\\033[?1006h'\n".to_vec();
        #[cfg(windows)]
        let mouse_cmd = b"Add-Type -Name K -Namespace W -MemberDefinition '[DllImport(\"kernel32.dll\")]public static extern IntPtr GetStdHandle(int h);[DllImport(\"kernel32.dll\")]public static extern bool SetConsoleMode(IntPtr h,int m);'; [void][W.K]::SetConsoleMode([W.K]::GetStdHandle(-10),0x0203); [void][W.K]::SetConsoleMode([W.K]::GetStdHandle(-11),0x0005); $e=[char]27; [Console]::Write($e+'[?1002h'+$e+'[?1006h'); $null=[Console]::ReadLine(); [Console]::WriteLine(('DRAG-KEEP-'+'EPOCH')); Start-Sleep -Seconds 15\r".to_vec();
        assert!(session.send(&active_pane, mouse_cmd, false));
        let tracking_deadline = std::time::Instant::now()
            + std::time::Duration::from_secs(if cfg!(windows) { 45 } else { 5 });
        let mut route = None;
        while std::time::Instant::now() < tracking_deadline {
            if let Some((epoch, MouseTrackingMode::Button)) = session.mouse_tracking(&active_pane)
                && let Some(target @ (target_epoch, WheelTarget::Mouse(_))) =
                    session.wheel_target(&active_pane)
                && target_epoch == epoch
            {
                route = Some(target);
                break;
            }
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let route = route.expect("expected button mouse tracking route");

        #[cfg(not(windows))]
        let marker_cmd = b"printf 'DRAG-KEEP-EPOCH\\n'\n".to_vec();
        #[cfg(windows)]
        let marker_cmd = b"go\r".to_vec();
        assert!(session.send(&active_pane, marker_cmd, false));
        let output_deadline = std::time::Instant::now()
            + std::time::Duration::from_secs(if cfg!(windows) { 15 } else { 5 });
        let mut saw_marker = false;
        while std::time::Instant::now() < output_deadline {
            if let Some(screen) = session.screen_snapshot(&active_pane)
                && screen.contents().contains("DRAG-KEEP-EPOCH")
            {
                saw_marker = true;
                break;
            }
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(saw_marker, "expected PTY output after enabling mouse mode");

        assert_eq!(
            session.wheel_target(&active_pane).map(|(epoch, _)| epoch),
            Some(route.0),
            "PTY output must not bump view_epoch"
        );
        assert!(session.send_mouse(
            &active_pane,
            route,
            MouseEventReport {
                button: MouseButtonCode::Left,
                action: MouseAction::Drag,
                cell: (1, 1),
                pixel: None,
                modifiers: 0,
            },
        ));

        session.create(Target::TabLabel("Second".into()));
        let tab_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while session
            .ui()
            .selected
            .as_ref()
            .is_none_or(|selected| selected.pane_id == active_pane)
            && std::time::Instant::now() < tab_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let new_pane = session.ui().selected.as_ref().unwrap().pane_id.clone();
        assert_ne!(new_pane, active_pane);
        let new_epoch = session
            .wheel_target(&new_pane)
            .expect("expected wheel target on new tab")
            .0;
        assert!(
            new_epoch > route.0,
            "switching to a newly created tab must increment view_epoch"
        );
    }

    #[compio::test]
    async fn direct_session_forwards_clipboard_and_notifications() {
        let (session, _job, _prompts, _activations) = crate::terminal::session::Session::start(
            Destination::DirectLocal,
            corvid_client::view_state::ViewStore::new(std::env::temp_dir()),
            AttachTarget::Direct {
                workspace_id: None,
                label: Some("Direct Sideband".into()),
                directory: None,
            },
            true,
            crate::terminal::session::ParkedConnections::default(),
        )
        .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !session.ui().connected && std::time::Instant::now() < deadline {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let active_pane = session.ui().selected.as_ref().unwrap().pane_id.clone();

        wait_for_shell_prompt(&session, &active_pane).await;

        #[cfg(not(windows))]
        let sideband_cmd =
            b"printf '\\033]52;c;aGVsbG8=\\007\\033]9;direct notify\\007'\n".to_vec();
        #[cfg(windows)]
        let sideband_cmd =
            b"$e=[char]27; $b=[char]7; [Console]::Write($e+']52;c;aGVsbG8='+$b+$e+']9;direct notify'+$b)\r".to_vec();
        assert!(session.send(&active_pane, sideband_cmd, false));
        let wait_deadline = std::time::Instant::now()
            + std::time::Duration::from_secs(if cfg!(windows) { 30 } else { 5 });
        let mut clipboard = None;
        let mut notification = None;
        while std::time::Instant::now() < wait_deadline {
            if clipboard.is_none() {
                clipboard = session.take_clipboard(&active_pane);
            }
            if notification.is_none() {
                notification = session.take_notification(&active_pane);
            }
            if clipboard.is_some() && notification.is_some() {
                break;
            }
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(clipboard.as_deref(), Some("hello"));
        assert_eq!(
            notification.map(|n| n.title),
            Some("direct notify".to_owned())
        );
    }

    #[compio::test]
    async fn direct_session_reorders_tabs_without_bumping_view_epoch() {
        let (session, _job, _prompts, _activations) = crate::terminal::session::Session::start(
            Destination::DirectLocal,
            corvid_client::view_state::ViewStore::new(std::env::temp_dir()),
            AttachTarget::Direct {
                workspace_id: None,
                label: Some("Direct Reorder".into()),
                directory: None,
            },
            true,
            crate::terminal::session::ParkedConnections::default(),
        )
        .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !session.ui().connected && std::time::Instant::now() < deadline {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        session.create(Target::TabLabel("Second".into()));
        let tab_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while session
            .ui()
            .inventory
            .as_ref()
            .is_none_or(|inv| inv.workspaces[0].tabs.len() < 2)
            && std::time::Instant::now() < tab_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        let inv = session.ui().inventory.as_ref().unwrap().clone();
        let workspace_id = inv.workspaces[0].workspace_id.clone();
        let first_tab_id = inv.workspaces[0].tabs[0].tab_id.clone();
        let second_tab_id = inv.workspaces[0].tabs[1].tab_id.clone();
        let reorder_view = session
            .tab_reorder_view()
            .expect("direct mode should support tab reordering");
        let epoch_before = reorder_view.view_epoch;

        session.reorder_tab(
            &reorder_view,
            workspace_id,
            second_tab_id.clone(),
            Placement::Step(TabStep::Left as i32),
        );
        let reorder_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut reordered = false;
        while std::time::Instant::now() < reorder_deadline {
            if let Some(inv) = session.ui().inventory.as_ref()
                && inv.workspaces[0].tabs[0].tab_id == second_tab_id
                && inv.workspaces[0].tabs[1].tab_id == first_tab_id
            {
                reordered = true;
                break;
            }
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(reordered, "expected second tab to move before first tab");
        assert_eq!(
            session.tab_reorder_view().unwrap().view_epoch,
            epoch_before,
            "reordering tabs must not bump view_epoch"
        );
    }

    #[compio::test]
    async fn direct_session_wraps_bracketed_paste_and_checks_epoch() {
        let (session, _job, _prompts, _activations) = crate::terminal::session::Session::start(
            Destination::DirectLocal,
            corvid_client::view_state::ViewStore::new(std::env::temp_dir()),
            AttachTarget::Direct {
                workspace_id: None,
                label: Some("Direct Paste".into()),
                directory: None,
            },
            true,
            crate::terminal::session::ParkedConnections::default(),
        )
        .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !session.ui().connected && std::time::Instant::now() < deadline {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let active_pane = session.ui().selected.as_ref().unwrap().pane_id.clone();

        wait_for_shell_prompt(&session, &active_pane).await;

        #[cfg(not(windows))]
        let paste_cmd = b"printf '\\033[?2004h'; sh -c 'stty -echo raw; printf \"PASTE-%s\\n\" READY; dd bs=1 count=17 2>/dev/null | od -An -tx1; stty sane'\n".to_vec();
        #[cfg(windows)]
        let paste_cmd = b"Add-Type -Name K -Namespace W -MemberDefinition '[DllImport(\"kernel32.dll\")]public static extern IntPtr GetStdHandle(int h);[DllImport(\"kernel32.dll\")]public static extern bool SetConsoleMode(IntPtr h,int m);[DllImport(\"kernel32.dll\")]public static extern bool ReadFile(IntPtr h,byte[] b,int n,out int r,IntPtr o);'; $h=[W.K]::GetStdHandle(-10); [void][W.K]::SetConsoleMode($h,0x0200); $e=[char]27; [Console]::Write($e+'[?2004h'+('PASTE-'+'READY')+[Environment]::NewLine); $buf=New-Object byte[] 17; $got=0; while($got -lt 17){ $r=0; $chunk=New-Object byte[] (17-$got); if(-not [W.K]::ReadFile($h,$chunk,$chunk.Length,[ref]$r,[IntPtr]::Zero) -or $r -le 0){break}; [Array]::Copy($chunk,0,$buf,$got,$r); $got+=$r }; [Console]::WriteLine((($buf[0..($got-1)]|%{$_.ToString('x2')})-join''))\r".to_vec();
        assert!(session.send(&active_pane, paste_cmd, false));
        let ready_deadline = std::time::Instant::now()
            + std::time::Duration::from_secs(if cfg!(windows) { 45 } else { 5 });
        let mut ready = false;
        while std::time::Instant::now() < ready_deadline {
            if let Some(screen) = session.screen_snapshot(&active_pane)
                && screen.contents().contains("PASTE-READY")
            {
                ready = true;
                break;
            }
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(ready, "expected paste reader to become ready");

        assert!(session.send(&active_pane, b"hello".to_vec(), true));
        let paste_deadline = std::time::Instant::now()
            + std::time::Duration::from_secs(if cfg!(windows) { 15 } else { 5 });
        let mut saw_bracketed = false;
        while std::time::Instant::now() < paste_deadline {
            if let Some(screen) = session.screen_snapshot(&active_pane) {
                let compact: String = screen.contents().split_whitespace().collect();
                if compact.contains("1b5b3230307e68656c6c6f1b5b3230317e") {
                    saw_bracketed = true;
                    break;
                }
            }
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            saw_bracketed,
            "expected pasted bytes to be wrapped with bracketed paste markers"
        );
    }

    #[compio::test]
    async fn direct_session_flushes_stalled_synchronized_output_after_hold_timeout() {
        let (session, _job, _prompts, _activations) = crate::terminal::session::Session::start(
            Destination::DirectLocal,
            corvid_client::view_state::ViewStore::new(std::env::temp_dir()),
            AttachTarget::Direct {
                workspace_id: None,
                label: Some("Direct Sync".into()),
                directory: None,
            },
            true,
            crate::terminal::session::ParkedConnections::default(),
        )
        .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !session.ui().connected && std::time::Instant::now() < deadline {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let active_pane = session.ui().selected.as_ref().unwrap().pane_id.clone();

        wait_for_shell_prompt(&session, &active_pane).await;

        #[cfg(not(windows))]
        let sync_cmd = b"printf '\\033[?2026hSTALLED-SYNC\\n'\n".to_vec();
        #[cfg(windows)]
        let sync_cmd = b"$e=[char]27; [Console]::Write($e+'[?2026h'+('STALLED-'+'SYNC')+[Environment]::NewLine); Start-Sleep -Seconds 5\r".to_vec();
        assert!(session.send(&active_pane, sync_cmd, false));
        let flush_deadline = std::time::Instant::now()
            + std::time::Duration::from_secs(if cfg!(windows) { 30 } else { 4 });
        let mut flushed = false;
        while std::time::Instant::now() < flush_deadline {
            if let Some(screen) = session.screen_snapshot(&active_pane)
                && screen.contents().contains("STALLED-SYNC")
            {
                flushed = true;
                break;
            }
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            flushed,
            "expected stalled synchronized output to flush after hold timeout"
        );
    }

    #[compio::test]
    async fn direct_session_resizes_switched_tab_to_latest_grid() {
        let (session, _job, _prompts, _activations) = crate::terminal::session::Session::start(
            Destination::DirectLocal,
            corvid_client::view_state::ViewStore::new(std::env::temp_dir()),
            AttachTarget::Direct {
                workspace_id: None,
                label: Some("Direct Resize".into()),
                directory: None,
            },
            true,
            crate::terminal::session::ParkedConnections::default(),
        )
        .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !session.ui().connected && std::time::Instant::now() < deadline {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let first_sel = session.ui().selected.clone().unwrap();

        session.create(Target::TabLabel("Second".into()));
        let tab_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while session
            .ui()
            .selected
            .as_ref()
            .is_none_or(|sel| sel.tab_id == first_sel.tab_id)
            && std::time::Instant::now() < tab_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let second_sel = session.ui().selected.clone().unwrap();

        let target_grid = Grid::with_cell_size(30, 100, 9, 18);
        session.resize(&second_sel.pane_id, target_grid);
        let resize_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while session
            .screen_snapshot(&second_sel.pane_id)
            .is_none_or(|screen| {
                let (rows, cols) = screen.size();
                (rows.get(), cols.get()) != (30, 100)
            })
            && std::time::Instant::now() < resize_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        session.select(first_sel.clone(), false);
        let switch_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut first_resized = false;
        while std::time::Instant::now() < switch_deadline {
            if session.ui().selected.as_ref() == Some(&first_sel)
                && let Some(screen) = session.screen_snapshot(&first_sel.pane_id)
            {
                let (rows, cols) = screen.size();
                if (rows.get(), cols.get()) == (30, 100) {
                    first_resized = true;
                    break;
                }
            }
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            first_resized,
            "expected switching back to tab 1 to resize it to (30, 100)"
        );
    }

    #[test]
    fn direct_workspace_inherits_terminal_colors_in_new_tabs() {
        let (tx, _rx) = mpsc::channel(64);
        let grid = Grid::new(24, 80);
        let mut workspace = DirectWorkspace::new(
            Destination::DirectLocal,
            &AttachTarget::Direct {
                workspace_id: None,
                label: Some("Direct Colors".into()),
                directory: None,
            },
            grid,
            tx,
        )
        .unwrap();

        let colors = corvid_protocol::wire::TerminalColors {
            foreground_rgb: Some(0x0011_2233),
            background_rgb: Some(0x0044_5566),
            ..Default::default()
        };
        workspace.terminal_colors = Some(colors.clone());
        for pane in workspace.panes.values_mut() {
            pane.screen.set_colors(&colors).unwrap();
        }

        workspace
            .create(Target::TabLabel("Second".into()), false)
            .unwrap();
        let reply = workspace
            .active_pane_mut()
            .unwrap()
            .screen
            .process(b"\x1b]10;?\x07")
            .unwrap();
        assert_eq!(reply, b"\x1b]10;rgb:1111/2222/3333\x07");
    }

    #[compio::test]
    async fn direct_session_splits_explicit_target_pane() {
        let (session, _job, _prompts, _activations) = crate::terminal::session::Session::start(
            Destination::DirectLocal,
            corvid_client::view_state::ViewStore::new(std::env::temp_dir()),
            AttachTarget::Direct {
                workspace_id: None,
                label: Some("Direct Split Target".into()),
                directory: None,
            },
            true,
            crate::terminal::session::ParkedConnections::default(),
        )
        .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !session.ui().connected && std::time::Instant::now() < deadline {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let pane_a = session.ui().selected.as_ref().unwrap().pane_id.clone();

        session.create(Target::SplitAxis(SplitAxis::Horizontal as i32));
        let split_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while session
            .ui()
            .inventory
            .as_ref()
            .is_none_or(|inv| inv.terminals.len() < 2)
            && std::time::Instant::now() < split_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let pane_b = session.ui().selected.as_ref().unwrap().pane_id.clone();
        assert_ne!(pane_a, pane_b);

        session.create(Target::SplitPane(corvid_protocol::wire::SplitPane {
            pane_id: pane_a.clone(),
            axis: SplitAxis::Vertical as i32,
        }));
        let split2_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while session
            .ui()
            .inventory
            .as_ref()
            .is_none_or(|inv| inv.terminals.len() < 3)
            && std::time::Instant::now() < split2_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let inv = session.ui().inventory.as_ref().unwrap().clone();
        assert_eq!(inv.workspaces[0].tabs.len(), 1);
        assert_eq!(inv.terminals.len(), 3);
        let pane_c = session.ui().selected.as_ref().unwrap().pane_id.clone();
        assert_ne!(pane_c, pane_a);
        assert_ne!(pane_c, pane_b);
    }

    #[compio::test]
    async fn direct_session_renames_and_resets_tab_name_without_bumping_epoch() {
        let (session, _job, _prompts, _activations) = crate::terminal::session::Session::start(
            Destination::DirectLocal,
            corvid_client::view_state::ViewStore::new(std::env::temp_dir()),
            AttachTarget::Direct {
                workspace_id: None,
                label: Some("Direct Rename".into()),
                directory: None,
            },
            true,
            crate::terminal::session::ParkedConnections::default(),
        )
        .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !session.ui().connected && std::time::Instant::now() < deadline {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let epoch_before = session.tab_reorder_view().unwrap().view_epoch;

        session.rename_tab("Custom".into(), session.view_revision());
        let rename_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while session
            .ui()
            .inventory
            .as_ref()
            .is_none_or(|inv| inv.workspaces[0].tabs[0].manual_name.as_deref() != Some("Custom"))
            && std::time::Instant::now() < rename_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(
            session.ui().inventory.as_ref().unwrap().workspaces[0].tabs[0].label,
            "Custom"
        );

        session.rename_tab("   ".into(), session.view_revision());
        let reset_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while session
            .ui()
            .inventory
            .as_ref()
            .is_none_or(|inv| inv.workspaces[0].tabs[0].manual_name.is_some())
            && std::time::Instant::now() < reset_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let ui = session.ui();
        let tab = &ui.inventory.as_ref().unwrap().workspaces[0].tabs[0];
        assert_eq!(tab.manual_name, None);
        assert_eq!(tab.label, "Shell 1");
        assert_eq!(session.tab_reorder_view().unwrap().view_epoch, epoch_before);
    }

    #[compio::test]
    async fn direct_preview_resize_updates_inactive_split_pane_before_select() {
        let (session, _job, _prompts, _activations) = crate::terminal::session::Session::start(
            Destination::DirectLocal,
            corvid_client::view_state::ViewStore::new(std::env::temp_dir()),
            AttachTarget::Direct {
                workspace_id: None,
                label: Some("Direct Preview Resize".into()),
                directory: None,
            },
            true,
            crate::terminal::session::ParkedConnections::default(),
        )
        .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !session.ui().connected && std::time::Instant::now() < deadline {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let first_sel = session.ui().selected.clone().unwrap();

        session.create(Target::SplitAxis(SplitAxis::Horizontal as i32));
        let split_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while session
            .ui()
            .selected
            .as_ref()
            .is_none_or(|sel| sel.pane_id == first_sel.pane_id)
            && std::time::Instant::now() < split_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let second_sel = session.ui().selected.clone().unwrap();
        assert_ne!(second_sel.pane_id, first_sel.pane_id);

        let half_grid = Grid::with_cell_size(24, 40, 9, 18);
        session.resize(&second_sel.pane_id, half_grid);
        session.resize_preview(&first_sel.pane_id, half_grid);

        let resize_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut both_resized = false;
        while std::time::Instant::now() < resize_deadline {
            let first_ok = session
                .preview(&first_sel.pane_id, |screen| screen.size())
                .is_some_and(|(rows, cols)| (rows.get(), cols.get()) == (24, 40));
            let second_ok = session
                .screen_snapshot(&second_sel.pane_id)
                .is_some_and(|screen| {
                    let (rows, cols) = screen.size();
                    (rows.get(), cols.get()) == (24, 40)
                });
            if first_ok && second_ok {
                both_resized = true;
                break;
            }
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            both_resized,
            "expected resize_preview to resize inactive split pane before switching to it"
        );
        assert_eq!(session.ui().selected.as_ref(), Some(&second_sel));

        session.select(first_sel.clone(), false);
        let select_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while session.ui().selected.as_ref() != Some(&first_sel)
            && std::time::Instant::now() < select_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(session.ui().selected.as_ref(), Some(&first_sel));
        let active_size = session
            .screen_snapshot(&first_sel.pane_id)
            .map(|screen| screen.size());
        assert_eq!(active_size.map(|(r, c)| (r.get(), c.get())), Some((24, 40)));
    }

    #[compio::test]
    async fn direct_session_auto_closes_clean_exits_and_stops_on_last_tab() {
        let (session, job, _prompts, _activations) = crate::terminal::session::Session::start(
            Destination::DirectLocal,
            corvid_client::view_state::ViewStore::new(std::env::temp_dir()),
            AttachTarget::Direct {
                workspace_id: None,
                label: Some("Direct Clean Exit".into()),
                directory: None,
            },
            true,
            crate::terminal::session::ParkedConnections::default(),
        )
        .unwrap();

        let wait_secs = if cfg!(windows) { 15 } else { 10 };
        let ready_deadline = std::time::Instant::now() + std::time::Duration::from_secs(wait_secs);
        while (!session.ui().connected || !session.ui().inventory_ready)
            && std::time::Instant::now() < ready_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(session.ui().connected);
        let first = session.ui().selected.unwrap();
        wait_for_shell_prompt(&session, &first.pane_id).await;

        session.create(Target::TabLabel("Second".into()));
        let second_deadline = std::time::Instant::now() + std::time::Duration::from_secs(wait_secs);
        while session
            .ui()
            .selected
            .as_ref()
            .is_none_or(|sel| sel.tab_id == first.tab_id)
            && std::time::Instant::now() < second_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let second = session.ui().selected.unwrap();
        assert_ne!(second.tab_id, first.tab_id);
        wait_for_shell_prompt(&session, &second.pane_id).await;

        assert!(session.send(&second.pane_id, b"exit 0\r".to_vec(), false));
        let switch_deadline = std::time::Instant::now() + std::time::Duration::from_secs(wait_secs);
        while session.ui().selected.as_ref() != Some(&first)
            && std::time::Instant::now() < switch_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let ui = session.ui();
        assert!(ui.connected);
        assert_eq!(ui.selected.as_ref(), Some(&first));
        let inv = ui.inventory.as_ref().unwrap();
        assert_eq!(inv.terminals.len(), 1);
        assert!(
            !inv.workspaces[0]
                .tabs
                .iter()
                .any(|tab| tab.tab_id == second.tab_id)
        );

        assert!(session.send(&first.pane_id, b"exit 0\r".to_vec(), false));
        let stop_deadline = std::time::Instant::now() + std::time::Duration::from_secs(wait_secs);
        while (!job.finished() || session.ui().connected)
            && std::time::Instant::now() < stop_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(job.finished());
        job.join();

        let final_ui = session.ui();
        assert!(!final_ui.connected);
        assert!(final_ui.closed_view);
    }

    #[compio::test]
    async fn direct_session_holds_nonzero_exit_until_explicit_close() {
        let (session, mut job, _prompts, _activations) = crate::terminal::session::Session::start(
            Destination::DirectLocal,
            corvid_client::view_state::ViewStore::new(std::env::temp_dir()),
            AttachTarget::Direct {
                workspace_id: None,
                label: Some("Direct Held Exit".into()),
                directory: None,
            },
            true,
            crate::terminal::session::ParkedConnections::default(),
        )
        .unwrap();

        let wait_secs = if cfg!(windows) { 15 } else { 10 };
        let ready_deadline = std::time::Instant::now() + std::time::Duration::from_secs(wait_secs);
        while (!session.ui().connected || !session.ui().inventory_ready)
            && std::time::Instant::now() < ready_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let first = session.ui().selected.unwrap();
        wait_for_shell_prompt(&session, &first.pane_id).await;

        session.create(Target::TabLabel("Failing".into()));
        let second_deadline = std::time::Instant::now() + std::time::Duration::from_secs(wait_secs);
        while session
            .ui()
            .selected
            .as_ref()
            .is_none_or(|sel| sel.tab_id == first.tab_id)
            && std::time::Instant::now() < second_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let second = session.ui().selected.unwrap();
        assert_ne!(second.tab_id, first.tab_id);
        wait_for_shell_prompt(&session, &second.pane_id).await;

        #[cfg(windows)]
        let fail_cmd = b"Write-Output ('DIRECT_ERR_' + '42'); exit 42\r".to_vec();
        #[cfg(not(windows))]
        let fail_cmd = b"printf 'DIRECT_ERR_%s\\n' 42; exit 42\r".to_vec();
        assert!(session.send(&second.pane_id, fail_cmd, false));

        let exit_deadline = std::time::Instant::now() + std::time::Duration::from_secs(wait_secs);
        while session
            .ui()
            .inventory
            .as_ref()
            .and_then(|inv| inv.exit_status(&second).cloned())
            .is_none()
            && std::time::Instant::now() < exit_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        let ui = session.ui();
        assert!(ui.connected);
        assert_eq!(ui.selected.as_ref(), Some(&second));
        let inv = ui.inventory.as_ref().unwrap();
        assert_eq!(
            inv.exit_status(&second).map(|status| status.exit_code),
            Some(42)
        );
        assert!(!inv.has_running_terminal_in_pane(&second));
        assert!(
            session
                .screen_snapshot(&second.pane_id)
                .is_some_and(|screen| screen.contents().contains("DIRECT_ERR_42"))
        );

        // Resizing reflows and passthrough input is ignored while keeping the exited pane intact.
        session.resize(&second.pane_id, crate::terminal::session::Grid::new(28, 90));
        let _ = session.send(&second.pane_id, b"ignored-input\r".to_vec(), false);
        corvid_async::time::sleep(std::time::Duration::from_millis(150)).await;
        let held_ui = session.ui();
        assert!(held_ui.connected);
        assert_eq!(held_ui.selected.as_ref(), Some(&second));
        assert_eq!(
            held_ui
                .inventory
                .as_ref()
                .and_then(|inv| inv.exit_status(&second))
                .map(|status| status.exit_code),
            Some(42)
        );
        assert!(
            session
                .screen_snapshot(&second.pane_id)
                .is_some_and(|screen| screen.contents().contains("DIRECT_ERR_42"))
        );

        session.close(corvid_protocol::wire::CloseView {
            expected_view_revision: Some(session.view_revision()),
            workspace_id: second.workspace_id.clone(),
            tab_id: Some(second.tab_id.clone()),
            pane_id: Some(second.pane_id.clone()),
        });
        let close_deadline = std::time::Instant::now() + std::time::Duration::from_secs(wait_secs);
        while session.ui().selected.as_ref() != Some(&first)
            && std::time::Instant::now() < close_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(session.ui().selected.as_ref(), Some(&first));
        assert_eq!(session.ui().inventory.as_ref().unwrap().terminals.len(), 1);

        job.stop(false);
        let stop_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !job.finished() && std::time::Instant::now() < stop_deadline {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(job.finished());
        job.join();
    }
}
