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
`Snapshot`, `corvid-companion`, Agent Deck, Desktop, and the TUI without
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
- Exact focus (`FocusAgent`) targets a live `terminal_id` / `agent_run_id`
  resolved by the daemon coordinator and verified against the client's
  `binding_revision`.
- Direct launchers (`corvid attach --agent <claude|codex|agy>` and the TUI/GUI
  agent launcher) resolve the provider executable on `PATH` and spawn it in a
  new pane/tab without injecting hook settings or wrapper scripts.


## 10. Exact focus and local terminal registration

The daemon supports single-use pairing, unregistration, exact focus, and exact
attention acknowledgment. The TUI displays a 60-second pairing code with Ctrl-] then r.
The control CLI accepts the code on stdin. Client projections expose controller
IDs and binding revisions. Pairing codes are private to the issuing TUI.

### 10.1 FocusAgent transaction

Decoded TextFormat illustration of the Protobuf request (sent as a kind-1
binary frame, not as text):

```textproto
protocol_major: 1
protocol_minor: 0
request_id: "rpc-focus-19"
host_id: "host-1"
server_epoch: "epoch-7"
focus_agent {
  controller_id: "controller-1"
  client_id: "client-4"
  agent_run_id: "run-A"
  binding_revision: 12
}
```

Binding revision identifies the server's controller-to-client registration, not a pane
index, screen revision, or slot assignment. Slot revision is validated by the companion
before constructing this request (§11). Server binding revisions never wrap or get reused.

Under the coordinator, after authentication and protocol validation:

1. Require matching HostId and ServerEpoch; validate binding belongs to ControllerId,
   names the requested current ClientId, and has the expected revision.
2. Require the exact client to be attached. A missing explicit client is NoAttachedClient.
   Companion selection with several registrations and no chosen one is AmbiguousClient;
   v1 daemon FocusAgent itself always requires ClientId.
3. Resolve AgentRunId through the current terminal/layout mapping. Require a current,
   navigable, non-ended run with its terminal present; otherwise TargetGone. No creation.
4. Apply initial writer policy: target client must already hold the destination workspace
   lease. Return WriterRequired if unclaimed, WorkspaceBusy if another client owns it.
   Do not acquire, release, or steal input rights.
5. Fence its input route (§7.4), then select workspace → tab → pane in one transaction,
   increment that client's view revision, and publish/render the change. Active paste
   returns InputBusy for a fresh user retry. Other ClientIds' view/keymap stay unchanged.
6. Return selection, resolved IDs, new view revision, and commit sequence. Run movement
   before the transaction is followed through current mapping; removal before it is an
   error. Removal after it appears as a later delta, never as a silently substituted run.

A request for the client's current view returns its existing view revision. If the
binding or target changes after the fence, restore the source with a fresh input token.
The controller can replay the same request ID to recover the recorded outcome.

A binding mismatch is StaleBinding, not a hint to retry a different target. After daemon
restart, EpochMismatch is returned before interpreting old run/client IDs. Unsupported
focus capability returns UnsupportedCapability. Selection success means the server view
changed; rendering may still be queued. A separate optional wait for FrameApplied can
report delivery, but cannot prove local OS foreground activation.

The companion returns two independent outcomes:

```text
remote_selection: Applied(view_revision, commit_seq) | Rejected(code) | OutcomeUnknown
local_activation: Activated | PaneSelectedForegroundUnknown | ManualRequired
                  | Unavailable | NotAttempted
```

The daemon cannot return local activation success. Local activation failure does not
undo a successful remote selection or cause another terminal to be chosen.

### 10.2 Initial terminal adapter: explicit WezTerm registration

Choose one local integration first: **WezTerm on Windows, ordinary SSH, explicit pairing**.
No remote WezTerm mux/SSH-domain service is required. Official commands list existing
panes as JSON and activate a named pane; see [list](https://wezterm.org/cli/cli/list.html)
and [activate-pane](https://wezterm.org/cli/cli/activate-pane.html), checked 2026-11-07.
See the [companion verification record](../qualification/platforms.md#desktop-and-companion-verification) for the
tested WezTerm and Windows versions.

The Windows desktop pairing flow works as follows.

1. In the already attached remote TUI, the user invokes a Corvid “register controller”
   command. Daemon issues a random one-time code valid for 60 seconds, bound to that
   ClientId/connection generation/epoch. Rate-limit guesses and do not expose the code
   through the ordinary inventory/watch API.
2. The desktop lists verified local WezTerm panes. The user chooses the pane
   containing that SSH TUI and enters the displayed code for the configured host.
   The companion rechecks the selected process, socket file, and pane location
   before submitting the code.
3. Companion sends RegisterClientBinding over the authenticated control link. The daemon
   consumes the code and returns ClientId plus a binding revision. Store the association
   `(local terminal instance, window/tab/pane, host, epoch, client, binding revision)`.
4. On click, verify the local instance/pane still exists, send FocusAgent, recheck the
   same registration, then invoke WezTerm's existing-pane activation by numeric pane ID
   through structured arguments. Never call spawn/split/send-text as a fallback.
5. Report OS window activation separately. If it cannot be confirmed, show ManualRequired
   or PaneSelectedForegroundUnknown and identify the registered window for manual switching.

Window IDs, PID, and TTY names are runtime hints only. The Windows companion keeps
registrations in a volatile registry key scoped to the current logon. After a
companion-only restart it checks the exact remote binding and validates the process
creation time, socket file identity, socket peer, and pane before focus. Require
pairing again after a local PC reboot, a new TUI attach, or a failed identity check.
Do not infer associations from titles, CWDs, SSH aliases alone, or reused numeric IDs.
[Companion restart behavior](../guides/desktop.md#wezterm-on-windows)

A manual fallback lets the user confirm an existing terminal and explicit ClientId,
then performs remote focus while returning ManualRequired locally. This supports the
Phase 2 virtual controller without claiming automatic terminal discovery. With no
attached/registered client, display ConnectionRequired/NoAttachedClient. For another
host, require an existing registration to that host; never reuse a convenient client on
the current host. Paired bindings expire on client disconnect, explicit unregister, or
epoch change. Control-channel loss alone does not destroy a still-live TUI binding.
