# Terminal OSC Agent Integration

> For architecture details, see [Providers and Exact Focus](../architecture/providers-and-focus.md)
> and [Native OSC Policy & OSC 7577](../architecture/osc-policy.md).
> For verification coverage, see [Provider Qualification](../qualification/providers.md).

## Overview

Corvid observes AI coding agents and interactive terminal tools directly through
standard **terminal OSC escape sequences** on every live PTY — no provider
hooks, shell wrappers, or separate collector sockets are required.

Any program running inside a Corvid PTY (launched via `corvid attach -- <program>`,
a plugin-provided TUI/Desktop launcher, or typed directly in a shell) automatically
surfaces in `Snapshot`, **Agent Deck**, **Corvid Desktop**,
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
- `app=<name>` → Preserves normalized agent/program identifiers (e.g., `claude`,
  `codex`, `antigravity`/`agy`, or custom provider names) as `provider_id`,
  shown with resolved provider metadata in Agent Deck / Desktop.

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
are recorded passively on `TerminalState.last_notification` and synthesized into
transient response attention by `corvid.ai-agents` when `OSC 7501` is not active on
that PTY:

- Raises a `ResponseObserved` attention record and surfaces the terminal in
  Agent Deck / Desktop.
- Automatically clears transient notification badges on the next user keyboard
  input to that PTY or an `OSC 99` close event.
- Suppressed when `OSC 7501` is already active on the same PTY to avoid
  duplicate alerts.

### 4. Program Resume: `OSC 7577` (Program Resume Protocol, rev 0.6)

Daemon-managed PTYs inject a per-PTY 256-bit `OSC7577_TOKEN` (never issued for
root or Direct Mode) so any AI coding agent or CLI/TUI program can register an
authenticated shell-free resume command (`argv` + optional `cwd`) that survives
daemon restarts and OS reboots:

```text
ESC ] 7577 ; pid=<pid>:time=<unix>:argv=<b64_arg0>,<b64_arg1>:cwd=<b64_cwd>:mac=<sha256_hex> ST
```

- Verified natively in `corvid-vt` (`SHA-256(head + ":" + token)`, ±60 s and
  per-PID monotonic `time`) and checked in `corvid-daemon` (same UID, local
  non-remote `OSC 3008` context, process-tree ancestor ownership).
- Sole native daemon resume & startup auto-restore mechanism in `corvidd`; an
  authenticated `clear=1` leaving no active 7577 records clears the daemon's
  persisted resume record (and `corvid.ai-agents` clears any plugin-side
  `SavedSession` for that pane as well). AI-agent-specific `OSC 7501 session=`
  / `SetUserVar` `SavedSession` tracking and provider `resume_args` templates live
  in the bundled `corvid.ai-agents` plugin rather than `corvidd`.
- Raw `argv` and `OSC7577_TOKEN` never cross into snapshots, Hub, or plugins;
  only sanitized `ProgramResumeInfo` summaries are projected. See
  [Native OSC Policy & OSC 7577](../architecture/osc-policy.md) for the full
  contract.

## Direct Launchers

`corvid attach -- <program>` and the per-agent Command Palette commands provided by
`corvid.ai-agents` (`AI Agents: Launch Claude Code`, `AI Agents: Launch Codex`,
`AI Agents: Launch Antigravity`, plus any launchable custom providers defined under
`~/.config/corvid/providers/*.json`) start the requested binary directly in a new tab:

- Resolves the program from the daemon's `PATH`.
- Opens a new tab running that binary directly — without injecting
  `--settings`, `hooks.json`, shell wrappers, or environment overrides.
- When the launched process exits, the run retires cleanly while the pane/tab
  lifecycle follows normal terminal rules.
