use std::time::Duration;

use portable_pty::ExitStatus;

use super::running::wire_exit_status;
use super::{
    PHASE_ADVANCE_POLL, PHASE_ADVANCE_RENDER, PHASE_DROP_REGISTRY, PHASE_DROP_STOP_SESSION,
    PHASE_DROP_STOP_TERMINAL, PHASE_EXITED, PHASE_HANDLE_COMMAND, PHASE_IDLE_RECV, PHASE_INIT,
    PHASE_RESTART_SPAWN, PHASE_RESTART_STOP, PHASE_TICK_SLEEP, bump_version,
    lease_render_timed_out, phase_name,
};

#[test]
fn phase_name_maps_all_known_phases_and_falls_back() {
    let expected = [
        (PHASE_INIT, "init"),
        (PHASE_IDLE_RECV, "idle_recv"),
        (PHASE_RESTART_STOP, "restart_stop"),
        (PHASE_RESTART_SPAWN, "restart_spawn"),
        (PHASE_HANDLE_COMMAND, "handle_command"),
        (PHASE_ADVANCE_POLL, "advance_poll"),
        (PHASE_ADVANCE_RENDER, "advance_render"),
        (PHASE_TICK_SLEEP, "tick_sleep"),
        (PHASE_DROP_STOP_SESSION, "drop_stop_session"),
        (PHASE_DROP_STOP_TERMINAL, "drop_stop_terminal"),
        (PHASE_DROP_REGISTRY, "drop_registry"),
        (PHASE_EXITED, "exited"),
    ];
    for (code, name) in expected {
        assert_eq!(phase_name(code), name);
    }
    assert_eq!(phase_name(u8::MAX), "unknown");
}

#[test]
fn wire_exit_status_preserves_code_and_truncates_utf8_signal_safely() {
    let plain = ExitStatus::with_exit_code(42);
    let wire = wire_exit_status(&plain);
    assert_eq!(wire.exit_code, 42);
    assert_eq!(wire.signal, None);

    let blank_sig = ExitStatus::with_signal("\x1b\x07\r\n");
    let wire_blank = wire_exit_status(&blank_sig);
    assert!(wire_blank.signal.is_none());

    let long_sig = "한".repeat(30); // 90 UTF-8 bytes
    let long = ExitStatus::with_signal(&long_sig);
    let wire_long = wire_exit_status(&long);
    let sig = wire_long.signal.expect("non-empty signal");
    assert!(sig.len() <= 64);
    assert!(sig.chars().all(|c| c == '한'));
}

#[test]
fn bump_version_increments_and_wraps_u64() {
    let (tx, rx) = corvid_async::watch::channel(u64::MAX - 1);
    bump_version(&tx);
    assert_eq!(*rx.borrow(), u64::MAX);
    bump_version(&tx);
    assert_eq!(*rx.borrow(), 0);
}

#[test]
fn lease_render_timeout_respects_frozen_and_switch_pending() {
    let limit = Duration::from_secs(5);
    assert!(lease_render_timed_out(false, false, Some(limit), limit));
    assert!(lease_render_timed_out(
        false,
        false,
        Some(limit + Duration::from_millis(1)),
        limit
    ));
    assert!(!lease_render_timed_out(
        false,
        false,
        Some(limit - Duration::from_millis(1)),
        limit
    ));
    assert!(!lease_render_timed_out(false, false, None, limit));
    assert!(!lease_render_timed_out(true, false, Some(limit * 2), limit));
    assert!(!lease_render_timed_out(false, true, Some(limit * 2), limit));
}
