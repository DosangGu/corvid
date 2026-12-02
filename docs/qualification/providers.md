# Provider Qualification

> For OSC signal semantics and direct launcher usage, see [Terminal OSC Agent Integration](../guides/providers.md).

## OSC Observation & Attention Verification

Corvid's agent observation and attention pipeline is verified end-to-end across
unit tests, Rust integration tests, and live TTY/SSH suites without external
provider hooks:

1. **Daemon OSC State Machine (`crates/corvid-daemon/src/osc_agents.rs`)**:
   - `OSC 7501` lifecycle transitions (`Working` → `Blocked` → `Done` → `Idle`,
     `Error`) and `app` → `Provider` mapping (`Claude`, `Codex`, `Antigravity`,
     `Terminal`).
   - `OSC 9` / `OSC 777;notify` / `OSC 99` transient notification creation,
     deduplication while `OSC 7501` is active, and clearing on user input or
     `OSC 99` close.
   - `focus_terminal`, `acknowledge`, `relocate_terminal`, and `retire_terminal`
     handling across panes and tabs.

2. **Daemon + Companion + Exact Focus Integration (`crates/corvid-tui/tests/routing.rs`)**:
   - `osc_status_and_notifications_surface_in_companion_and_focus_exact_pane`:
     verifies that live PTYs emitting `OSC 7501` (`Working` → `Blocked`) and
     `OSC 9` automatically surface in `Snapshot` and `corvid-companion` slots
     with `unseen_attention >= 1`, and that `FocusAgent` switches an attached
     TUI to the exact emitting pane.
   - `agent_launcher_focuses_new_tab_and_rolls_back_failed_launch`: verifies
     direct `CreateView` / `Ctrl-] a` launching of `claude` and clean tab
     rollback when the binary is missing.

3. **Live TTY & SSH Notification Suite (`crates/corvid-tui/tests/interactive.py`, `ssh_lifecycle.py`)**:
   - `verify_osc_agent_notifications`: exercises `OSC 7501` (`working` →
     `done`) inside a live `OuterTerminal` PTY locally and over loopback OpenSSH,
     verifying `corvid control agents` and `corvid control attention` output.
