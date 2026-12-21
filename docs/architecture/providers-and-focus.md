# Terminal OSC Observation and Exact Focus

> Split from the Corvid implementation design. See [Architecture Overview](overview.md) for context,
> [Terminal OSC Agent Integration](../guides/providers.md) for supported OSC sequences, and
> [Provider Qualification](../qualification/providers.md) for verification coverage.

## 6. Terminal OSC Observation & Plugin Attention Synthesis

### 6.1 Unified OSC-first observation model

Corvid observes interactive terminal programs through terminal **OSC escape
sequences** parsed passively by the daemon's terminal runtime on every live PTY.
There is no separate provider hook subsystem or shell wrapper. Higher-level
attention state machines, acknowledgment, and agent OS notifications live in the
bundled `corvid.ai-agents` plugin rather than the terminal core.

1. **Primary (`OSC 7501` `ProgramStatus`)**:
   - Parsed by `corvid-vt` / `terminal/worker.rs` and projected passively onto
     `TerminalState.program_status` and `program_status_observed_unix_ms`.
   - `corvid.ai-agents` subscribes to `HubTopic::Terminals` and synthesizes
     attention transitions: `Blocked` raises `AttentionReason::Input`; `Done`
     (from `Working` or `Blocked`) raises `AttentionReason::Response`; `Error`
     raises `AttentionReason::Failure`.
2. **Progress Fallback (`OSC 9;4`)**:
   - Tracked as a fallback `ProgramStatus` until an explicit `OSC 7501` report
     arrives on that PTY (and restored on full terminal reset).
3. **Notification Supplement (`OSC 9`, `OSC 777;notify`, `OSC 99`)**:
   - Recorded passively on `TerminalState.last_notification` (alongside
     non-spamming `last_input_unix_ms` when a notification is active) and
     delivered to attached clients as `TerminalNotification`.
   - `corvid.ai-agents` synthesizes transient response attention when `OSC 7501`
     is not active on the PTY and clears it on user input (`last_input_unix_ms`)
     or an `OSC 99` close observation.

Every live PTY that emits supported OSC signals automatically surfaces in
`Snapshot` and plugin surfaces such as Agent Deck without per-CLI hook
configuration.

### 6.2 Trust and provenance boundaries

- Corvid classifies all terminal OSC sequences under the four-tier trust model
  in [Native OSC Policy & OSC 7577](osc-policy.md). Untrusted Tier 0/1 OSC
  payloads (`OSC 7501`, `OSC 9;4`, notifications, CWD/user vars) drive display
  titles, observation badges, attention alerts, and provider-catalog session
  hints — **never** arbitrary command execution, automatic approvals, or
  keystroke injection.
- Tier 3 `OSC 7577` (Program Resume Protocol) requires per-PTY cryptographic
  authentication (`OSC7577_TOKEN` + SHA-256 MAC + ±60 s monotonic `time` + same
  UID + non-root + non-remote) and authorizes only shell-free pane restoration
  when explicitly invoked through `RestoreAgents` / `attach.recovery.v1`.
- Exact in-Desktop focus routes through `FocusDesktopTarget` (`PeerRole::Extension`)
  and `FocusViewTerminal` (`PeerRole::Tui`), targeting a live `terminal_id`
  resolved by the daemon coordinator without external terminal
  pairing or binding RPCs.
- Direct launchers (`corvid attach -- <program>` and the plugin-provided TUI/GUI
  launcher) resolve the program on `PATH` and spawn it in a new pane/tab without
  injecting hook settings or wrapper scripts.
