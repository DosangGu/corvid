use std::sync::{Arc, mpsc as blocking};
use std::time::Duration;

use corvid_async::{mpsc, watch};
use corvid_protocol::ansi_screen::{Decoder, Screen};
use corvid_protocol::wire::{
    TerminalColors, TerminalHistory, TerminalImagePlacement, ViewSelection, WheelEncoding,
};

use super::super::model::validate_history;
use super::super::state::{
    Changed, FrameModes, MAX_CACHED_PANE_SCREENS, apply_active_screen_state, cache_pane_screen,
    publish_attached_view,
};
use super::super::*;

#[test]
fn preview_snapshot_allows_publication_during_rendering() {
    let shared = Arc::new(Shared::new(&Destination::Local, session_runtime().unwrap()));
    let (actions, _) = mpsc::channel(1);
    let grid = Grid::new(2, 24);
    let (size, _) = watch::channel((0, 0, grid));
    let session = Session {
        shared: Arc::clone(&shared),
        actions,
        size,
    };
    shared.edit(|state| {
        let ui = Arc::make_mut(&mut state.ui);
        ui.selected = Some(ViewSelection {
            pane_id: "pane".into(),
            ..Default::default()
        });
        ui.connected = true;
        ui.changing = false;
        Changed::View
    });
    let mut parser = Decoder::new(grid.rows, grid.cols);
    parser.process(b"before");
    let screen = Arc::new(parser.screen().clone());
    shared.edit(move |state| {
        cache_pane_screen(state, "pane".into(), screen);
        Changed::Ui
    });

    thread::scope(|scope| {
        let (reading, started) = blocking::channel();
        let (published, resume) = blocking::channel();
        let session = &session;
        let reader = scope.spawn(move || {
            session.preview("pane", |screen| {
                reading.send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(5)).unwrap();
                screen.contents()
            })
        });

        started.recv_timeout(Duration::from_secs(5)).unwrap();
        parser.process(b" after");
        let screen = Arc::new(parser.screen().clone());
        shared.edit(move |state| {
            cache_pane_screen(state, "pane".into(), screen);
            Changed::Ui
        });
        published.send(()).unwrap();
        assert_eq!(reader.join().unwrap().as_deref(), Some("before"));
    });

    assert_eq!(
        session.preview("pane", Screen::contents).as_deref(),
        Some("before after")
    );
}

#[test]
fn clipboard_write_is_single_use_and_matches_the_current_view() {
    let shared = Arc::new(Shared::new(&Destination::Local, session_runtime().unwrap()));
    let (actions, _) = mpsc::channel(1);
    let (size, _) = watch::channel((0, 0, Grid::new(2, 24)));
    let session = Session {
        shared: Arc::clone(&shared),
        actions,
        size,
    };
    shared.edit(|snapshot| {
        let ui = Arc::make_mut(&mut snapshot.ui);
        ui.connected = true;
        ui.changing = false;
        ui.selected = Some(ViewSelection {
            pane_id: "pane".into(),
            ..Default::default()
        });
        snapshot.view_epoch = 2;
        Changed::View
    });
    let publish = |view_epoch| {
        shared.clipboard.send_replace(Some(ClipboardWrite {
            view_epoch,
            text: "한글 🐦".into(),
        }));
    };
    publish(1);
    assert!(session.take_clipboard("pane").is_none());
    publish(2);
    assert!(session.take_clipboard("another pane").is_none());
    assert_eq!(session.take_clipboard("pane").as_deref(), Some("한글 🐦"));
    assert!(session.take_clipboard("pane").is_none());

    publish(2);
    let change = shared.reserve_view_change().unwrap();
    assert!(session.take_clipboard("pane").is_none());
    drop(change);
    assert!(session.take_clipboard("pane").is_none());
}

#[test]
fn snapshot_reads_do_not_wait_for_the_state_actor() {
    let shared = Shared::new(&Destination::Local, session_runtime().unwrap());
    thread::scope(|scope| {
        let (editing, started) = blocking::channel();
        let (publish, ready) = blocking::channel();
        let producer = scope.spawn(|| {
            shared.edit(move |state| {
                Arc::make_mut(&mut state.ui).connected = true;
                editing.send(()).unwrap();
                ready.recv_timeout(Duration::from_secs(5)).unwrap();
                state.revision = 7;
                Changed::View
            });
        });

        started.recv_timeout(Duration::from_secs(5)).unwrap();
        let previous = shared.snapshot();
        assert!(!previous.ui.connected);
        assert_eq!(previous.revision, 0);
        publish.send(()).unwrap();
        producer.join().unwrap();

        let current = shared.snapshot();
        assert!(current.ui.connected);
        assert_eq!(current.revision, 7);
        assert!(!previous.ui.connected);
    });
}

#[test]
fn rejected_view_change_releases_its_input_gate() {
    let shared = Shared::new(&Destination::Local, session_runtime().unwrap());
    shared.update_ui(|ui| {
        ui.connected = true;
        ui.changing = false;
    });
    let (actions, mut incoming) = mpsc::channel(1);
    let (size, _) = watch::channel((0, 0, Grid::new(2, 24)));
    let session = Session {
        shared: Arc::new(shared),
        actions,
        size,
    };
    session.select(ViewSelection::default(), false);
    assert!(session.ui().changing);
    session.select(ViewSelection::default(), false);
    let queued = incoming.try_recv().unwrap();
    assert!(matches!(queued, Action::Change { .. }));
    assert!(incoming.try_recv().is_err());

    drop(queued);
    assert!(!session.ui().changing);
    session.commit_navigation();
    session.select(ViewSelection::default(), false);
    assert!(
        !session.ui().changing,
        "a full queue cannot reserve the view"
    );
}

#[test]
fn publish_view_releasing_clears_view_change_atomically_with_snapshot() {
    let shared = Arc::new(Shared::new(&Destination::Local, session_runtime().unwrap()));
    shared.update_ui(|ui| {
        ui.connected = true;
        ui.changing = false;
    });
    let (actions, mut incoming) = mpsc::channel(4);
    let (size, _) = watch::channel((0, 0, Grid::new(2, 24)));
    let session = Session {
        shared: Arc::clone(&shared),
        actions,
        size,
    };
    let view_changes = session.view_changes();
    let initial_epoch = session.view_epoch();

    session.select(ViewSelection::default(), false);
    assert!(session.ui().changing);
    session.select(ViewSelection::default(), false);
    let Action::Change {
        view_epoch,
        reservation,
        ..
    } = incoming.try_recv().unwrap()
    else {
        panic!("expected queued view change");
    };
    assert_eq!(view_epoch, initial_epoch);
    assert!(incoming.try_recv().is_err());

    shared.publish_view_releasing(Some(reservation), |state| {
        Arc::make_mut(&mut state.ui).changing = false;
    });

    assert!(view_changes.has_changed().unwrap());
    assert_eq!(session.view_epoch(), initial_epoch + 1);
    assert!(!session.ui().changing);

    session.select(ViewSelection::default(), false);
    let Action::Change {
        view_epoch: next_epoch,
        ..
    } = incoming
        .try_recv()
        .expect("follow-up view change must not be dropped after snapshot publication")
    else {
        panic!("expected queued follow-up view change");
    };
    assert_eq!(next_epoch, initial_epoch + 1);
}

#[test]
fn wheel_reports_use_the_child_encoding_and_terminal_coordinates() {
    let cell = (1, 254);
    assert!(wheel_report(WheelEncoding::Disabled, cell, -3, 0).is_none());
    assert_eq!(
        wheel_report(WheelEncoding::Sgr, cell, -2, 0).unwrap(),
        b"\x1b[<64;255;2M".repeat(2)
    );
    assert_eq!(
        wheel_report(WheelEncoding::Sgr, cell, 1, 16).unwrap(),
        b"\x1b[<81;255;2M"
    );
    assert_eq!(
        wheel_report(WheelEncoding::Legacy, cell, 1, 0).unwrap(),
        b"\x1b[Ma\xff\x22"
    );
    assert_eq!(
        wheel_report(WheelEncoding::Utf8, cell, -1, 0).unwrap(),
        "\x1b[M\u{60}\u{11f}\u{22}".as_bytes()
    );
}

#[test]
fn large_ansi_update_keeps_previous_screen_and_input_available() {
    let shared = Arc::new(Shared::new(&Destination::Local, session_runtime().unwrap()));
    let (actions, mut incoming) = mpsc::channel(1);
    let grid = Grid::new(2, 24);
    let (size, _) = watch::channel((0, 7, grid));
    let session = Session {
        shared: Arc::clone(&shared),
        actions,
        size,
    };
    shared.edit(|state| {
        let ui = Arc::make_mut(&mut state.ui);
        ui.selected = Some(ViewSelection {
            pane_id: "pane".into(),
            ..Default::default()
        });
        ui.connected = true;
        ui.changing = false;
        state.revision = 7;
        Changed::View
    });
    assert_eq!(session.screen("pane", Screen::contents), None);
    assert!(!session.send("pane", b"key".to_vec(), false));

    let mut changes = session.screen_changes();
    thread::scope(|scope| {
        let (parsing, parsing_started) = blocking::channel();
        let (resume_parsing, resume) = blocking::channel();
        let mut parser = Decoder::new(grid.rows, grid.cols);
        shared.apply_ansi(
            "pane".into(),
            &mut parser,
            b"before",
            FrameModes {
                wheel_encoding: WheelEncoding::Sgr,
                alternate_screen: Some(false),
                ..Default::default()
            },
        );
        assert!(session.wheel_target("other").is_none());
        let route = session.wheel_target("pane").unwrap();
        session.send_wheel("pane", route, (3, 4), None, -1, 0);
        assert!(matches!(incoming.try_recv().unwrap(),
            Action::Input { revision: 7, bytes, paste: false, .. } if bytes == b"\x1b[<64;5;4M"
        ));
        changes.borrow_and_update();
        let shared = &shared;
        let parsing = scope.spawn(move || {
            shared.apply_frame(
                "pane".into(),
                FrameModes {
                    wheel_encoding: WheelEncoding::Disabled,
                    alternate_screen: Some(false),
                    ..Default::default()
                },
                || {
                    parser.process(b"\x1b[2J\x1b[Hpartial");
                    parsing.send(()).unwrap();
                    resume.recv_timeout(Duration::from_secs(5)).unwrap();
                    let mut ansi = vec![0; corvid_protocol::RENDER_LIMIT - 1024];
                    ansi.extend_from_slice(b"\x1b[2J\x1b[Hafter ");
                    ansi.extend_from_slice(&"한".as_bytes()[..1]);
                    parser.process(&ansi);
                    parser.screen().clone()
                },
            );
            parser
        });

        parsing_started
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        assert!(!changes.has_changed().unwrap());
        assert_eq!(
            session.screen("pane", Screen::contents).as_deref(),
            Some("before")
        );
        assert_eq!(session.screen("other", Screen::contents), None);
        assert!(session.send("pane", b"key".to_vec(), false));
        assert!(matches!(
            incoming.try_recv().unwrap(),
            Action::Input { revision: 7, bytes, paste: false, .. } if bytes == b"key"
        ));

        resume_parsing.send(()).unwrap();
        let mut parser = parsing.join().unwrap();
        assert!(changes.has_changed().unwrap());
        assert_eq!(
            session.wheel_target("pane").unwrap().1,
            WheelTarget::Scrollback
        );
        session.send_wheel("pane", route, (3, 4), None, -1, 0);
        assert!(incoming.try_recv().is_err());
        assert_eq!(
            session.screen("pane", Screen::contents).as_deref(),
            Some("after ")
        );

        shared.apply_ansi(
            "pane".into(),
            &mut parser,
            &"한".as_bytes()[1..],
            FrameModes {
                wheel_encoding: WheelEncoding::Disabled,
                alternate_screen: Some(false),
                ..Default::default()
            },
        );
        assert_eq!(
            session.screen("pane", Screen::contents).as_deref(),
            Some("after 한")
        );
    });
}

#[test]
fn history_rejects_non_sgr_payloads_and_broken_character_offsets() {
    let mut history = TerminalHistory {
        columns: 10,
        lines: vec!["한글".into()],
        styles: vec![corvid_protocol::wire::HistoryStyle {
            row: 0,
            offset: 3,
            sgr: "38;5;2".into(),
        }],
        ..Default::default()
    };
    assert!(validate_history(&history).is_ok());
    history.styles[0].offset = 2;
    assert!(validate_history(&history).is_err());
    history.styles[0].offset = 3;
    history.styles[0].sgr = "0m\x1b[2J".into();
    assert!(validate_history(&history).is_err());
    history.styles[0].sgr = "38;5;2".into();
    history.wrapped_rows = vec![0, 0];
    assert!(validate_history(&history).is_err());
    history.wrapped_rows = Vec::new();
    history
        .commands
        .push(corvid_protocol::wire::HistoryCommand {
            prompt_row: Some(0),
            output_start_row: Some(0),
            output_start_offset: Some(1),
            ..Default::default()
        });
    assert!(validate_history(&history).is_err());
    history.commands[0].output_start_offset = Some(3);
    assert!(validate_history(&history).is_ok());
}

#[test]
fn mouse_reports_encode_press_drag_and_release_across_protocols() {
    let cell = (1, 4);
    let report = |button, action, cell, modifiers| MouseEventReport {
        button,
        action,
        cell,
        pixel: None,
        modifiers,
    };

    assert!(
        mouse_report(
            WheelEncoding::Disabled,
            report(MouseButtonCode::Left, MouseAction::Press, cell, 0),
        )
        .is_none()
    );

    assert_eq!(
        mouse_report(
            WheelEncoding::Sgr,
            report(MouseButtonCode::Left, MouseAction::Press, cell, 0),
        )
        .unwrap(),
        b"\x1b[<0;5;2M"
    );
    assert_eq!(
        mouse_report(
            WheelEncoding::Sgr,
            report(MouseButtonCode::Middle, MouseAction::Drag, cell, 8),
        )
        .unwrap(),
        b"\x1b[<41;5;2M"
    );
    assert_eq!(
        mouse_report(
            WheelEncoding::Sgr,
            report(MouseButtonCode::Right, MouseAction::Release, cell, 16),
        )
        .unwrap(),
        b"\x1b[<18;5;2m"
    );

    assert_eq!(
        mouse_report(
            WheelEncoding::Legacy,
            report(MouseButtonCode::Left, MouseAction::Press, cell, 0),
        )
        .unwrap(),
        b"\x1b[M \x25\x22"
    );
    assert_eq!(
        mouse_report(
            WheelEncoding::Legacy,
            report(MouseButtonCode::Right, MouseAction::Drag, cell, 8),
        )
        .unwrap(),
        b"\x1b[MJ\x25\x22"
    );
    assert_eq!(
        mouse_report(
            WheelEncoding::Legacy,
            report(MouseButtonCode::Middle, MouseAction::Release, cell, 16),
        )
        .unwrap(),
        b"\x1b[M3\x25\x22"
    );
    assert!(
        mouse_report(
            WheelEncoding::Legacy,
            report(MouseButtonCode::Left, MouseAction::Press, (0, 223), 0),
        )
        .is_none()
    );
    assert!(
        mouse_report(
            WheelEncoding::Legacy,
            report(MouseButtonCode::Left, MouseAction::Press, (223, 0), 0),
        )
        .is_none()
    );

    assert_eq!(
        mouse_report(
            WheelEncoding::Utf8,
            report(MouseButtonCode::Left, MouseAction::Press, (1, 254), 0),
        )
        .unwrap(),
        "\x1b[M \u{11f}\u{22}".as_bytes()
    );
    assert_eq!(
        mouse_report(
            WheelEncoding::Utf8,
            report(MouseButtonCode::Left, MouseAction::Drag, (1, 254), 0),
        )
        .unwrap(),
        "\x1b[M@\u{11f}\u{22}".as_bytes()
    );
    assert_eq!(
        mouse_report(
            WheelEncoding::Utf8,
            report(MouseButtonCode::Left, MouseAction::Release, (1, 254), 0),
        )
        .unwrap(),
        "\x1b[M#\u{11f}\u{22}".as_bytes()
    );
    assert!(
        mouse_report(
            WheelEncoding::Utf8,
            report(MouseButtonCode::Left, MouseAction::Press, (0, 2015), 0),
        )
        .is_none()
    );
}

#[test]
fn send_mouse_requires_matching_epoch_and_mouse_target() {
    let shared = Arc::new(Shared::new(&Destination::Local, session_runtime().unwrap()));
    let (actions, mut incoming) = mpsc::channel(4);
    let grid = Grid::new(4, 20);
    let (size, _) = watch::channel((0, 3, grid));
    let session = Session {
        shared: Arc::clone(&shared),
        actions,
        size,
    };
    shared.edit(|state| {
        let ui = Arc::make_mut(&mut state.ui);
        ui.selected = Some(ViewSelection {
            pane_id: "pane".into(),
            ..Default::default()
        });
        ui.connected = true;
        ui.changing = false;
        Changed::View
    });
    let mut parser = corvid_protocol::ansi_screen::Decoder::new(grid.rows, grid.cols);
    shared.apply_ansi(
        "pane".into(),
        &mut parser,
        b"ready",
        FrameModes {
            wheel_encoding: WheelEncoding::Sgr,
            mouse_tracking: Some(corvid_protocol::wire::MouseTrackingMode::Any),
            alternate_screen: Some(true),
            ..Default::default()
        },
    );

    let route = session.wheel_target("pane").unwrap();
    assert_eq!(route.1, WheelTarget::Mouse(WheelEncoding::Sgr));
    assert_eq!(
        session.mouse_tracking("pane"),
        Some((route.0, corvid_protocol::wire::MouseTrackingMode::Any))
    );

    assert!(session.send_mouse(
        "pane",
        route,
        MouseEventReport {
            button: MouseButtonCode::Left,
            action: MouseAction::Press,
            cell: (1, 2),
            pixel: None,
            modifiers: 0,
        },
    ));
    assert!(session.send_mouse(
        "pane",
        route,
        MouseEventReport {
            button: MouseButtonCode::Left,
            action: MouseAction::Drag,
            cell: (2, 4),
            pixel: None,
            modifiers: 0,
        },
    ));
    assert!(session.send_mouse(
        "pane",
        route,
        MouseEventReport {
            button: MouseButtonCode::Left,
            action: MouseAction::Move,
            cell: (3, 5),
            pixel: None,
            modifiers: 0,
        },
    ));
    assert!(session.send_mouse(
        "pane",
        route,
        MouseEventReport {
            button: MouseButtonCode::Left,
            action: MouseAction::Release,
            cell: (2, 4),
            pixel: None,
            modifiers: 0,
        },
    ));

    for expected in [
        &b"\x1b[<0;3;2M"[..],
        b"\x1b[<32;5;3M",
        b"\x1b[<35;6;4M",
        b"\x1b[<0;5;3m",
    ] {
        assert!(matches!(
            incoming.try_recv().unwrap(),
            Action::Input { bytes, paste: false, .. } if bytes == expected
        ));
    }

    assert!(!session.send_mouse(
        "pane",
        (route.0 + 1, route.1),
        MouseEventReport {
            button: MouseButtonCode::Left,
            action: MouseAction::Press,
            cell: (0, 0),
            pixel: None,
            modifiers: 0,
        },
    ));
    assert!(!session.send_mouse(
        "pane",
        (route.0, WheelTarget::Scrollback),
        MouseEventReport {
            button: MouseButtonCode::Left,
            action: MouseAction::Press,
            cell: (0, 0),
            pixel: None,
            modifiers: 0,
        },
    ));
    assert!(incoming.try_recv().is_err());
}

#[test]
fn pane_screens_cache_survives_view_switches_and_evicts_oldest_non_active() {
    let shared = Arc::new(Shared::new(&Destination::Local, session_runtime().unwrap()));
    let (actions, _) = mpsc::channel(1);
    let grid = Grid::new(2, 24);
    let (size, _) = watch::channel((0, 1, grid));
    let session = Session {
        shared: Arc::clone(&shared),
        actions,
        size,
    };

    let mut parser_a = Decoder::new(grid.rows, grid.cols);
    parser_a.process(b"pane-a");
    let screen_a = Arc::new(parser_a.screen().clone());
    let mut parser_b = Decoder::new(grid.rows, grid.cols);
    parser_b.process(b"pane-b");
    let screen_b = Arc::new(parser_b.screen().clone());

    shared.edit(move |state| {
        let ui = Arc::make_mut(&mut state.ui);
        ui.connected = true;
        ui.changing = false;
        ui.selected = Some(ViewSelection {
            workspace_id: "ws".into(),
            tab_id: "tab-1".into(),
            pane_id: "pane-a".into(),
        });
        state.active_screen_ready = true;
        cache_pane_screen(state, "pane-a".into(), screen_a);
        cache_pane_screen(state, "pane-b".into(), screen_b);
        Changed::View
    });

    assert_eq!(
        session.screen("pane-a", Screen::contents).as_deref(),
        Some("pane-a")
    );
    assert!(session.active_screen_ready("pane-a"));

    // Simulate switching to pane-b in another tab: cached screen_b is immediately available
    // while active_screen_ready stays false until the new live RenderFrame arrives.
    shared.edit(|state| {
        let ui = Arc::make_mut(&mut state.ui);
        ui.selected = Some(ViewSelection {
            workspace_id: "ws".into(),
            tab_id: "tab-2".into(),
            pane_id: "pane-b".into(),
        });
        state.active_screen_ready = false;
        Changed::View
    });
    assert_eq!(
        session.screen("pane-b", Screen::contents).as_deref(),
        Some("pane-b")
    );
    assert!(!session.active_screen_ready("pane-b"));
    assert_eq!(
        session.preview("pane-a", Screen::contents).as_deref(),
        Some("pane-a")
    );

    // Filling past MAX_CACHED_PANE_SCREENS evicts oldest non-active panes without evicting active pane-b.
    shared.edit(move |state| {
        for idx in 0..MAX_CACHED_PANE_SCREENS + 4 {
            let mut parser = Decoder::new(grid.rows, grid.cols);
            parser.process(format!("extra-{idx}").as_bytes());
            cache_pane_screen(
                state,
                format!("extra-{idx}"),
                Arc::new(parser.screen().clone()),
            );
        }
        Changed::Ui
    });
    let snapshot = shared.snapshot();
    assert_eq!(snapshot.pane_screens.len(), MAX_CACHED_PANE_SCREENS);
    assert!(snapshot.pane_screens.contains_key("pane-b"));
    assert!(!snapshot.pane_screens.contains_key("pane-a"));
}

#[test]
fn reconnect_preserves_cached_screen_until_fresh_render_arrives() {
    let shared = Arc::new(Shared::new(&Destination::Local, session_runtime().unwrap()));
    let (actions, _) = mpsc::channel(1);
    let grid = Grid::new(2, 24);
    let (size, _) = watch::channel((0, 1, grid));
    let session = Session {
        shared: Arc::clone(&shared),
        actions,
        size,
    };
    let selected = ViewSelection {
        workspace_id: "ws".into(),
        tab_id: "tab-1".into(),
        pane_id: "pane-a".into(),
    };

    assert!(!session.ui().keeps_terminal_view());

    let mut parser = Decoder::new(grid.rows, grid.cols);
    shared.publish_view({
        let selected = selected.clone();
        let images = Arc::clone(&shared.images);
        move |state| {
            publish_attached_view(
                state,
                &images,
                selected,
                "term-1".into(),
                false,
                1,
                Some((8, 16)),
            );
        }
    });
    shared.apply_ansi(
        "pane-a".into(),
        &mut parser,
        b"before-drop",
        FrameModes::default(),
    );
    assert!(session.ui().keeps_terminal_view());
    assert!(session.active_screen_ready("pane-a"));

    // Disconnect into auto-reconnect: terminal view and cached screen stay available.
    shared.update_ui(|ui| {
        ui.connected = false;
        ui.reconnecting = true;
        ui.changing = true;
        ui.message = "Reconnecting to the existing Corvid terminal…".into();
    });
    assert!(session.ui().keeps_terminal_view());
    assert_eq!(
        session.screen("pane-a", Screen::contents).as_deref(),
        Some("before-drop")
    );

    // Reattach to the same pane & terminal_id: cached screen stays visible until fresh frame arrives.
    shared.publish_view({
        let selected = selected.clone();
        let images = Arc::clone(&shared.images);
        move |state| {
            publish_attached_view(
                state,
                &images,
                selected,
                "term-1".into(),
                false,
                1,
                Some((8, 16)),
            );
        }
    });
    assert!(!session.ui().reconnecting);
    assert!(session.ui().connected);
    assert!(!session.active_screen_ready("pane-a"));
    assert_eq!(
        session.screen("pane-a", Screen::contents).as_deref(),
        Some("before-drop")
    );

    let mut fresh_parser = Decoder::new(grid.rows, grid.cols);
    shared.apply_ansi(
        "pane-a".into(),
        &mut fresh_parser,
        b"after-reconnect",
        FrameModes::default(),
    );
    assert!(session.active_screen_ready("pane-a"));
    assert_eq!(
        session.screen("pane-a", Screen::contents).as_deref(),
        Some("after-reconnect")
    );

    // Reconnecting to a different terminal_id clears stale cached screens.
    shared.update_ui(|ui| {
        ui.connected = false;
        ui.reconnecting = true;
    });
    let images = Arc::clone(&shared.images);
    shared.publish_view(move |state| {
        publish_attached_view(
            state,
            &images,
            selected,
            "term-2".into(),
            false,
            1,
            Some((8, 16)),
        );
    });
    assert_eq!(session.screen("pane-a", Screen::contents), None);
}

#[test]
fn publish_view_with_screen_commits_selection_screen_colors_and_releases_reservation() {
    use image::ImageEncoder;

    let shared = Arc::new(Shared::new(&Destination::Local, session_runtime().unwrap()));
    shared.update_ui(|ui| {
        ui.connected = true;
        ui.changing = false;
    });
    let (actions, mut incoming) = mpsc::channel(4);
    let grid = Grid::new(4, 16);
    let (size, _) = watch::channel((0, 0, grid));
    let session = Session {
        shared: Arc::clone(&shared),
        actions,
        size,
    };

    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(&[0, 255, 0, 255], 1, 1, image::ExtendedColorType::Rgba8)
        .unwrap();
    shared.cache_png_image("pane-b", 11, 1, &png);

    session.select(
        ViewSelection {
            workspace_id: "ws".into(),
            tab_id: "tab-2".into(),
            pane_id: "pane-b".into(),
        },
        false,
    );
    let Action::Change { reservation, .. } = incoming.try_recv().unwrap() else {
        panic!("expected queued view change");
    };
    assert!(session.ui().changing);

    let mut parser = Decoder::new(grid.rows, grid.cols);
    parser.process(b"live-b");
    let screen = Arc::new(parser.screen().clone());
    let colors = TerminalColors {
        background_rgb: Some(0x112233),
        foreground_rgb: Some(0xccddee),
        ..Default::default()
    };
    let placement = TerminalImagePlacement {
        image_id: 11,
        image_generation: 1,
        grid_cols: 1,
        grid_rows: 1,
        ..Default::default()
    };
    let meta = FrameModes {
        terminal_colors: Some(colors.clone()),
        image_placements: vec![placement],
        ..Default::default()
    };
    let images = Arc::clone(&shared.images);
    let target = ViewSelection {
        workspace_id: "ws".into(),
        tab_id: "tab-2".into(),
        pane_id: "pane-b".into(),
    };
    let initial_epoch = session.view_epoch();

    shared.publish_view_releasing(Some(reservation), move |state| {
        publish_attached_view(
            state,
            &images,
            target,
            "term-b".into(),
            false,
            5,
            Some((8, 16)),
        );
        apply_active_screen_state(state, &images, "pane-b".into(), screen, meta, Some((8, 16)));
    });

    assert_eq!(session.view_epoch(), initial_epoch + 1);
    assert!(!session.ui().changing);
    assert!(session.active_screen_ready("pane-b"));
    assert_eq!(
        session.screen_snapshot("pane-b").unwrap().contents(),
        "live-b"
    );
    assert_eq!(session.terminal_colors("pane-b"), Some(colors));
    assert_eq!(session.resolved_image_placements("pane-b").len(), 1);
}

#[test]
fn cached_pane_colors_and_images_survive_switch_before_fresh_frame() {
    use image::ImageEncoder;

    let shared = Arc::new(Shared::new(&Destination::Local, session_runtime().unwrap()));
    let (actions, _) = mpsc::channel(1);
    let grid = Grid::new(4, 16);
    let (size, _) = watch::channel((0, 0, grid));
    let session = Session {
        shared: Arc::clone(&shared),
        actions,
        size,
    };

    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(&[255, 0, 0, 255], 1, 1, image::ExtendedColorType::Rgba8)
        .unwrap();
    shared.cache_png_image("pane-a", 1, 1, &png);
    shared.cache_png_image("pane-b", 2, 1, &png);

    let colors_a = TerminalColors {
        background_rgb: Some(0x101010),
        ..Default::default()
    };
    let colors_b = TerminalColors {
        background_rgb: Some(0x202020),
        ..Default::default()
    };
    let placement_a = TerminalImagePlacement {
        image_id: 1,
        image_generation: 1,
        grid_cols: 1,
        grid_rows: 1,
        ..Default::default()
    };
    let placement_b = TerminalImagePlacement {
        image_id: 2,
        image_generation: 1,
        grid_cols: 1,
        grid_rows: 1,
        ..Default::default()
    };

    shared.publish_view(|state| {
        let ui = Arc::make_mut(&mut state.ui);
        ui.connected = true;
        ui.selected = Some(ViewSelection {
            workspace_id: "ws".into(),
            tab_id: "tab-1".into(),
            pane_id: "pane-a".into(),
        });
    });
    let mut parser_a = Decoder::new(grid.rows, grid.cols);
    parser_a.process(b"pane-a");
    shared.apply_ansi(
        "pane-a".into(),
        &mut parser_a,
        b"",
        FrameModes {
            terminal_colors: Some(colors_a.clone()),
            image_placements: vec![placement_a],
            ..Default::default()
        },
    );

    shared.publish_view(|state| {
        let ui = Arc::make_mut(&mut state.ui);
        ui.selected = Some(ViewSelection {
            workspace_id: "ws".into(),
            tab_id: "tab-2".into(),
            pane_id: "pane-b".into(),
        });
        state.active_screen_ready = false;
    });
    let mut parser_b = Decoder::new(grid.rows, grid.cols);
    parser_b.process(b"pane-b");
    shared.apply_ansi(
        "pane-b".into(),
        &mut parser_b,
        b"",
        FrameModes {
            terminal_colors: Some(colors_b.clone()),
            image_placements: vec![placement_b],
            ..Default::default()
        },
    );

    // Switch back to pane-a before a fresh frame arrives (fallback path):
    // pane-a keeps its own cached colors and images instead of inheriting pane-b's.
    let images = Arc::clone(&shared.images);
    shared.publish_view(move |state| {
        publish_attached_view(
            state,
            &images,
            ViewSelection {
                workspace_id: "ws".into(),
                tab_id: "tab-1".into(),
                pane_id: "pane-a".into(),
            },
            "term-a".into(),
            false,
            2,
            None,
        );
    });
    assert!(!session.active_screen_ready("pane-a"));
    assert_eq!(session.terminal_colors("pane-a"), Some(colors_a));
    assert_eq!(session.resolved_image_placements("pane-a").len(), 1);
    assert_eq!(session.terminal_colors("pane-b"), Some(colors_b));
    assert_eq!(session.terminal_colors("pane-unknown"), None);
}

#[test]
fn is_active_pane_tracks_selected_pane() {
    let shared = Arc::new(Shared::new(&Destination::Local, session_runtime().unwrap()));
    let (actions, _) = mpsc::channel(1);
    let (size, _) = watch::channel((0, 0, Grid::new(2, 24)));
    let session = Session {
        shared: Arc::clone(&shared),
        actions,
        size,
    };

    assert!(!session.is_active_pane("pane-a"));
    shared.publish_view(|state| {
        let ui = Arc::make_mut(&mut state.ui);
        ui.connected = true;
        ui.selected = Some(ViewSelection {
            workspace_id: "ws".into(),
            tab_id: "tab-1".into(),
            pane_id: "pane-a".into(),
        });
    });
    assert!(session.is_active_pane("pane-a"));
    assert!(!session.is_active_pane("pane-b"));

    shared.publish_view(|state| {
        let ui = Arc::make_mut(&mut state.ui);
        ui.selected = Some(ViewSelection {
            workspace_id: "ws".into(),
            tab_id: "tab-2".into(),
            pane_id: "pane-b".into(),
        });
    });
    assert!(!session.is_active_pane("pane-a"));
    assert!(session.is_active_pane("pane-b"));
}

#[test]
fn select_transition_queues_input_for_target_and_drains_on_commit() {
    let shared = Arc::new(Shared::new(&Destination::Local, session_runtime().unwrap()));
    let grid = Grid::new(4, 16);
    let mut parser = Decoder::new(grid.rows, grid.cols);
    parser.process(b"pane-a");
    let screen_a = Arc::new(parser.screen().clone());
    let images = Arc::clone(&shared.images);
    shared.publish_view(move |state| {
        publish_attached_view(
            state,
            &images,
            ViewSelection {
                workspace_id: "ws".into(),
                tab_id: "tab-1".into(),
                pane_id: "pane-a".into(),
            },
            "term-a".into(),
            false,
            1,
            None,
        );
        apply_active_screen_state(
            state,
            &images,
            "pane-a".into(),
            screen_a,
            FrameModes::default(),
            None,
        );
    });

    let (actions, mut incoming) = mpsc::channel(4);
    let (size, _) = watch::channel((0, 0, grid));
    let session = Session {
        shared: Arc::clone(&shared),
        actions,
        size,
    };

    let target = ViewSelection {
        workspace_id: "ws".into(),
        tab_id: "tab-1".into(),
        pane_id: "pane-b".into(),
    };
    session.select(target.clone(), false);
    assert!(session.ui().changing);
    assert!(session.send_terminal_input("pane-a", b"echo pid1".to_vec(), true));
    assert!(session.send_terminal_input("pane-a", b"\r".to_vec(), false));

    let Action::Change { reservation, .. } = incoming.try_recv().unwrap() else {
        panic!("expected queued select action");
    };
    assert!(
        incoming.try_recv().is_err(),
        "input during select transition must not route to old pane"
    );

    let mut parser_b = Decoder::new(grid.rows, grid.cols);
    parser_b.process(b"pane-b");
    let screen_b = Arc::new(parser_b.screen().clone());
    let images = Arc::clone(&shared.images);
    shared.publish_view_releasing(Some(reservation), move |state| {
        publish_attached_view(state, &images, target, "term-b".into(), false, 2, None);
        apply_active_screen_state(
            state,
            &images,
            "pane-b".into(),
            screen_b,
            FrameModes::default(),
            None,
        );
    });

    assert_eq!(
        shared.take_pending_select_input("pane-b"),
        vec![(b"echo pid1".to_vec(), true), (b"\r".to_vec(), false)]
    );

    // Before TerminalView::switch_pane updates its local pane id, send_terminal_input
    // routes stale "pane-a" input to committed "pane-b" until acknowledged.
    assert!(session.send_terminal_input("pane-a", b"ls\r".to_vec(), false));
    assert!(matches!(
        incoming.try_recv().unwrap(),
        Action::Input { bytes, paste: false, .. } if bytes == b"ls\r"
    ));

    session.acknowledge_pane_sync("pane-b");
    assert!(!session.send_terminal_input("pane-a", b"stale".to_vec(), false));
}

#[test]
fn rejected_or_failed_select_discards_pending_input_without_leaking() {
    let shared = Arc::new(Shared::new(&Destination::Local, session_runtime().unwrap()));
    let grid = Grid::new(4, 16);
    let mut parser = Decoder::new(grid.rows, grid.cols);
    parser.process(b"pane-a");
    let screen_a = Arc::new(parser.screen().clone());
    let images = Arc::clone(&shared.images);
    shared.publish_view(move |state| {
        publish_attached_view(
            state,
            &images,
            ViewSelection {
                workspace_id: "ws".into(),
                tab_id: "tab-1".into(),
                pane_id: "pane-a".into(),
            },
            "term-a".into(),
            false,
            1,
            None,
        );
        apply_active_screen_state(
            state,
            &images,
            "pane-a".into(),
            screen_a,
            FrameModes::default(),
            None,
        );
    });

    let (actions, mut incoming) = mpsc::channel(4);
    let (size, _) = watch::channel((0, 0, grid));
    let session = Session {
        shared: Arc::clone(&shared),
        actions,
        size,
    };

    session.select(
        ViewSelection {
            workspace_id: "ws".into(),
            tab_id: "tab-1".into(),
            pane_id: "pane-b".into(),
        },
        false,
    );
    assert!(session.send_terminal_input("pane-a", b"secret".to_vec(), true));

    let queued = incoming.try_recv().unwrap();
    drop(queued);

    assert!(!session.ui().changing);
    assert!(shared.take_pending_select_input("pane-a").is_empty());
    assert!(shared.take_pending_select_input("pane-b").is_empty());
    assert!(incoming.try_recv().is_err());
}

#[test]
fn create_view_change_does_not_queue_input() {
    let shared = Arc::new(Shared::new(&Destination::Local, session_runtime().unwrap()));
    let grid = Grid::new(4, 16);
    let mut parser = Decoder::new(grid.rows, grid.cols);
    parser.process(b"pane-a");
    let screen_a = Arc::new(parser.screen().clone());
    let images = Arc::clone(&shared.images);
    shared.publish_view(move |state| {
        publish_attached_view(
            state,
            &images,
            ViewSelection {
                workspace_id: "ws".into(),
                tab_id: "tab-1".into(),
                pane_id: "pane-a".into(),
            },
            "term-a".into(),
            false,
            1,
            None,
        );
        apply_active_screen_state(
            state,
            &images,
            "pane-a".into(),
            screen_a,
            FrameModes::default(),
            None,
        );
    });

    let (actions, mut incoming) = mpsc::channel(4);
    let (size, _) = watch::channel((0, 0, grid));
    let session = Session {
        shared: Arc::clone(&shared),
        actions,
        size,
    };

    session.create(corvid_protocol::wire::create_view::Target::TabLabel(
        String::new(),
    ));
    assert!(session.ui().changing);
    assert!(!session.send_terminal_input("pane-a", b"dropped".to_vec(), false));
    assert!(matches!(
        incoming.try_recv().unwrap(),
        Action::Change { .. }
    ));
    assert!(incoming.try_recv().is_err());
}

#[test]
fn publish_resize_revision_preserves_view_epoch_and_accepts_compatible_revisions() {
    let shared = Arc::new(Shared::new(&Destination::Local, session_runtime().unwrap()));
    let grid = Grid::new(4, 16);
    let mut parser = Decoder::new(grid.rows, grid.cols);
    parser.process(b"pane-a");
    let screen_a = Arc::new(parser.screen().clone());
    let images = Arc::clone(&shared.images);
    shared.publish_view(move |state| {
        publish_attached_view(
            state,
            &images,
            ViewSelection {
                workspace_id: "ws".into(),
                tab_id: "tab-1".into(),
                pane_id: "pane-a".into(),
            },
            "term-a".into(),
            false,
            5,
            None,
        );
        apply_active_screen_state(
            state,
            &images,
            "pane-a".into(),
            screen_a,
            FrameModes::default(),
            None,
        );
    });

    let (actions, _incoming) = mpsc::channel(4);
    let (size, _) = watch::channel((0, 0, grid));
    let session = Session {
        shared: Arc::clone(&shared),
        actions,
        size,
    };

    let initial_epoch = session.view_epoch();
    shared.publish_clipboard("keep-me".into());
    let reservation = shared.reserve_view_change().unwrap();

    shared.publish_resize_revision_releasing(
        Some(reservation),
        "pane-a".into(),
        false,
        7,
        Some((9, 18)),
    );

    assert_eq!(session.view_epoch(), initial_epoch);
    assert_eq!(session.view_revision(), 7);
    assert!(!session.ui().changing);
    assert!(session.active_screen_ready("pane-a"));
    assert_eq!(session.take_clipboard("pane-a").as_deref(), Some("keep-me"));
    assert!(session.matches_view(initial_epoch, 5));
    assert!(session.matches_view(initial_epoch, 6));
    assert!(session.matches_view(initial_epoch, 7));
    assert!(!session.matches_view(initial_epoch, 4));
    assert!(!session.matches_view(initial_epoch, 8));

    // A subsequent view publication bumps view_epoch and resets resize_base_revision.
    let images = Arc::clone(&shared.images);
    shared.publish_view(move |state| {
        publish_attached_view(
            state,
            &images,
            ViewSelection {
                workspace_id: "ws".into(),
                tab_id: "tab-1".into(),
                pane_id: "pane-b".into(),
            },
            "term-b".into(),
            false,
            8,
            None,
        );
    });
    let next_epoch = session.view_epoch();
    assert_eq!(next_epoch, initial_epoch + 1);
    assert!(!session.matches_view(initial_epoch, 5));
    assert!(!session.matches_view(next_epoch, 7));
    assert!(session.matches_view(next_epoch, 8));
}

#[test]
fn apply_ansi_with_wrapped_rows_preserves_wrap_for_selection() {
    let shared = Arc::new(Shared::new(&Destination::Local, session_runtime().unwrap()));
    let (actions, _) = mpsc::channel(1);
    let grid = Grid::new(3, 16);
    let (size, _) = watch::channel((0, 0, grid));
    let session = Session {
        shared: Arc::clone(&shared),
        actions,
        size,
    };
    shared.edit(|state| {
        let ui = Arc::make_mut(&mut state.ui);
        ui.selected = Some(ViewSelection {
            pane_id: "pane".into(),
            ..Default::default()
        });
        ui.connected = true;
        ui.changing = false;
        Changed::View
    });
    let mut parser = Decoder::new(grid.rows, grid.cols);

    shared.apply_ansi_with_wrapped_rows(
        "pane".into(),
        &mut parser,
        b"\x1b[1;1Hhttps://example.\x1b[2;1Htest/wrapped",
        &[0],
        FrameModes {
            alternate_screen: Some(false),
            ..Default::default()
        },
    );
    assert_eq!(
        session.screen("pane", |screen| (screen.row_wrapped(0), screen.contents())),
        Some((true, "https://example.test/wrapped".into()))
    );
    assert_eq!(
        session.screen("pane", |screen| screen.contents_between(0, 8, 1, 12)),
        Some("example.test/wrapped".into())
    );

    shared.apply_ansi_with_wrapped_rows(
        "pane".into(),
        &mut parser,
        b"\x1b[1;1Hshort\x1b[K",
        &[],
        FrameModes {
            alternate_screen: Some(false),
            ..Default::default()
        },
    );
    assert_eq!(
        session.screen("pane", |screen| (screen.row_wrapped(0), screen.contents())),
        Some((false, "short\ntest/wrapped".into()))
    );
}
