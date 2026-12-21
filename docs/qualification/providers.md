# Provider Qualification

> For OSC signal semantics and direct launcher usage, see [Terminal OSC Agent Integration](../guides/providers.md).

## OSC Observation & Attention Verification

Corvid's agent observation and attention pipeline is verified end-to-end across
unit tests, Rust integration tests, and live TTY/SSH suites without external
provider hooks:

1. **Plugin OSC Attention State Machine (`plugins/ai-agents/src/intelligence.rs`)**:
   - `OSC 7501` lifecycle transitions (`Working` → `Blocked` → `Done` → `Idle`,
     `Error`) and `app` → `Provider` resolution (`claude`, `codex`, `antigravity`,
     custom providers).
   - `OSC 9` / `OSC 777;notify` / `OSC 99` transient notification creation,
     suppression while `OSC 7501` is active, and clearing on user input
     (`last_input_unix_ms`) or `OSC 99` close.
   - `acknowledge_attention` and terminal retirement handling across panes and
     epochs.

2. **Daemon Launch & Exact Focus Integration (`crates/corvid-tui/tests/routing.rs`)**:
   - `agent_launcher_focuses_new_tab_and_rolls_back_failed_launch`: verifies
     direct `CreateView` / `Ctrl-] a` launching of `claude` and clean tab
     rollback when the binary is missing.
   - `create_view_launch_runs_with_shell_env_and_syncs_osc_title`: verifies
     shell-env launch and dynamic OSC title synchronization.

3. **Live TTY & SSH Notification Suite (`tests/platform/common/pty_interactive.py`, `tests/platform/linux/test_ssh_lifecycle.py`)**:
   - `verify_osc_agent_notifications`: exercises `OSC 7501` (`working` →
     `done`) inside a live `OuterTerminal` PTY locally and over loopback OpenSSH,
     verifying `corvid control terminals` output.
