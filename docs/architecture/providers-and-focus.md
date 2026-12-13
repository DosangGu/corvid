# Terminal OSC Observation and Exact Focus

> Split from the Corvid implementation design. See [Architecture Overview](overview.md) for context,
> [Terminal OSC Agent Integration](../guides/providers.md) for supported OSC sequences, and
> [Provider Qualification](../qualification/providers.md) for verification coverage.

## 6. Terminal OSC Observation (`OscAgents`)

### 6.1 Unified OSC-first observation model

Corvid observes AI coding agents and interactive terminal programs through
terminal **OSC escape sequences** parsed by the daemon's terminal runtime on
every live PTY. There is no separate provider hook subsystem, shell wrapper, or
`collector.sock`.

1. **Primary (`OSC 7501` `ProgramStatus`)**:
   - Parsed by `terminal/worker.rs` and forwarded to `OscAgents`.
   - First-class transitions (`Working`, `Blocked`, `Done`, `Error`, `Idle`)
     update a per-terminal `AgentRun` (`Provider::from_app` or
     `Provider::Terminal`) with `Source::TerminalOsc`.
   - `Blocked` raises `AttentionReason::Input`; `Done` (from `Working` or
     `Blocked`) raises `AttentionReason::Response`; `Error` raises
     `AttentionReason::Error`.
2. **Progress Fallback (`OSC 9;4`)**:
   - Tracked as a fallback `ProgramStatus` until an explicit `OSC 7501` report
     arrives on that PTY (and restored on full terminal reset).
3. **Notification Supplement (`OSC 9`, `OSC 777;notify`, `OSC 99`)**:
   - Emits `TerminalNotification` events to `OscAgents` when `OSC 7501` is not
     active on the PTY.
   - Creates/updates an `AgentRun` with `ResponseObserved` / `NeedsInput` badges
     and clears transient notifications on user keyboard input or `OSC 99` close.

Every live PTY that emits supported OSC signals automatically surfaces in
`Snapshot`, Agent Deck, Desktop, and the TUI without
per-CLI hook configuration.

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
  when explicitly invoked through `workspace.restore_agents.v1` /
  `attach.recovery.v1`.
- Exact in-Desktop focus routes through `FocusDesktopTarget` (`PeerRole::Extension`)
  and `FocusViewAgent` (`PeerRole::Tui`), targeting a live `terminal_id` /
  `agent_run_id` resolved by the daemon coordinator without external terminal
  pairing or binding RPCs.
- Direct launchers (`corvid attach -- <program>` and the plugin-provided TUI/GUI
  launcher) resolve the program on `PATH` and spawn it in a new pane/tab without
  injecting hook settings or wrapper scripts.
