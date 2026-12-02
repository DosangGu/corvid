# Terminal OSC Agent Integration

> For architecture details, see [Providers and Exact Focus](../architecture/providers-and-focus.md).
> For verification coverage, see [Provider Qualification](../qualification/providers.md).

## Overview

Corvid observes AI coding agents and interactive terminal tools directly through
standard **terminal OSC escape sequences** on every live PTY — no provider
hooks, shell wrappers, or separate collector sockets are required.

Any program running inside a Corvid PTY (launched via `corvid attach --agent`,
the TUI/Desktop agent launcher, or typed directly in a shell) automatically
surfaces in `Snapshot`, `corvid-companion`, **Agent Deck**, **Corvid Desktop**,
and the **TUI** as soon as it emits supported OSC status or notification
sequences.

## Supported OSC Signals

### 1. Primary: `OSC 7501` (`ProgramStatus`)

Structured key-value status reports emitted by tools such as Antigravity CLI
(`agy`), or any CLI/script that implements the Program Status Protocol:

```text
ESC ] 7501 ; state=<state>[:kind=<wait_kind>][:app=<name>] BEL
```

- `state=working` → **Working** activity (`AgentProcessState::Running`, clears
  transient completion badges).
- `state=blocked` (`kind=permission`, `kind=question`, etc.) → **Needs Input**
  (`AttentionReason::Input`), creating a high-priority attention alert and slot
  in Agent Deck / Desktop.
- `state=done` (transitioning from `working` or `blocked`) → **Response
  Observed** (`AttentionReason::Response`).
- `state=error` → **Error** (`AttentionReason::Error`).
- `state=idle` → **Idle** (`AgentProcessState::WaitingForInput`).
- `app=<name>` → Maps known agent names (`claude`, `codex`, `antigravity`/`agy`)
  to their provider identity, and any other name to `AgentProvider::Terminal`
  with the reported app name shown in Agent Deck / Desktop.

### 2. Progress Fallback: `OSC 9;4`

ConEmu/Windows Terminal progress sequences (`ESC ] 9 ; 4 ; <state> ; <progress> BEL`)
are tracked as a fallback `ProgramStatus` until the terminal receives an
explicit `OSC 7501` report (and restored after a full terminal reset `RIS`):

- `state=1` (normal) / `state=3` (indeterminate) → `Working`
- `state=2` (error) → `Error`
- `state=4` (paused) → `Blocked` (`kind=unspecified`)
- `state=0` (clear) → `Idle`

### 3. Notification Supplement: `OSC 9`, `OSC 777;notify`, `OSC 99`

Terminal notification sequences (`OSC 9;<msg>`, `OSC 777;notify;<title>;<body>`,
`OSC 99;...`) emitted by tools such as Claude Code, Codex CLI, or build scripts
automatically create/update an `OscAgents` run when `OSC 7501` is not active on
that PTY:

- Raises a `ResponseObserved` attention record and surfaces the terminal in
  Agent Deck / Desktop.
- Automatically clears transient notification badges on the next user keyboard
  input to that PTY or an `OSC 99` close event.
- Suppressed when `OSC 7501` is already active on the same PTY to avoid
  duplicate alerts.

## Direct Agent Launchers

`corvid attach --agent <claude|codex|agy>` and the TUI/Desktop agent launcher
remain available as convenient direct launchers:

- Resolves `claude`, `codex`, or `agy` from the daemon's `PATH`.
- Opens a new tab/pane running that binary directly with its provider label —
  without injecting `--settings`, `hooks.json`, shell wrappers, or environment
  overrides.
- When the launched process exits, the run retires cleanly while the pane/tab
  lifecycle follows normal terminal rules.
