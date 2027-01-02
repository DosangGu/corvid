# IPC, Protocol, and Snapshot Consistency

> Cross-cutting transport, wire-evolution, and snapshot-barrier architecture.
> See [Architecture Overview](overview.md) for system ownership and [Native OSC Policy & OSC 7577](osc-policy.md) for OSC trust boundaries.
> Concrete wire constants, capabilities, preflight limits, and `PeerRole` authorization rules live directly in code docstrings:
> [`corvid.proto`](../../crates/corvid-protocol/proto/corvid.proto),
> [`corvid-protocol/src/lib.rs`](../../crates/corvid-protocol/src/lib.rs),
> [`framing/mod.rs`](../../crates/corvid-protocol/src/framing/mod.rs),
> [`framing/preflight.rs`](../../crates/corvid-protocol/src/framing/preflight.rs),
> [`framing/session.rs`](../../crates/corvid-protocol/src/framing/session.rs), and
> [`snapshot/mod.rs`](../../crates/corvid-protocol/src/snapshot/mod.rs).

## 1. Discovery, Authentication, and Transport Boundary

Corvid uses **same-OS-user private local IPC** plus **non-PTY SSH/WSL stdio relays** — no public TCP listener, TLS service, or gRPC/HTTP server.

- **Socket roles** (private `0700` directories, `0600` sockets/files, UID-checked via `SO_PEERCRED` on Linux / owner+PID checks on macOS / per-user ACL named pipes on Windows):
  - `client.sock` (`PeerRole::Tui`): interactive terminal writer, layout mutation, and ANSI render frames.
  - `control.sock` (`PeerRole::Control`): read-only queries, `SnapshotWatch`, `cold_snapshot.v1` policy, and shell-free `plugin_resume.v1` registration. Cannot inject PTY input, spawn terminals, or approve agent actions.
  - `upgrade.sock` (`PeerRole::Upgrade`): authenticated local daemon replacement (`daemon_upgrade.v1` / `daemon_handoff.v1`).
  - `hub.sock` (`PeerRole::Hub`): multi-host read/diff subscription (`hub.events.v1`), exact safe focus (`hub.actions.v1`), and allowlisted service bridge (`hub.services.v1`). Strictly rejects PTY input, attach, and daemon control commands.
  - `extension.sock` (`PeerRole::Extension`): out-of-process plugin ExtensionHost RPCs and `Ping` only.
- **Runtime directory safety**: Reject unexpected owners, writable parent components, and symlinks; never fall back to a world-writable `/tmp` path. On WSL, when `XDG_RUNTIME_DIR` is absent or unsafe, fall back to `~/.corvid/r-<boot_id[:23]>`.
- **SSH and WSL stdio relays**:
  - Control relay: `ssh -T <alias> corvid control --stdio` (never auto-starts a missing daemon; returns `DaemonUnavailable`).
  - Writer relay: `ssh -T <alias> corvid terminal-relay`.
  - Pass variable data strictly inside framed Protobuf over stdin — never interpolate workspace names, titles, or IDs into SSH command strings. Reject host aliases beginning with `-`, preserve user SSH host-key verification, and forward `Frame::Structured` bytes opaquely so additive fields from newer peers survive relay transit.
  - Out-of-process WASM plugins additionally communicate with `corvid-wasm-host` over a bounded length-prefixed JSON control channel defined in `crates/corvid-wasm-abi`.

## 2. `CRV1` Framing and Bounded Decoding

Every stream begins with the four-byte ASCII preamble `CRV1`, followed by length-prefixed frames:

```text
u32_be frame_length | u8 kind | payload

kind 1: Protobuf Envelope                          (all roles; max CONTROL_LIMIT = 256 KiB)
kind 2: u32_be header_length | RenderHeader | ANSI (daemon -> TUI only; max RENDER_LIMIT = 4 MiB)
kind 3: end-of-stream marker                       (length == 1)
```

Exact framing constants and error variants live in [`crates/corvid-protocol/src/framing/mod.rs`](../../crates/corvid-protocol/src/framing/mod.rs). Pre-decode validation in [`preflight.rs`](../../crates/corvid-protocol/src/framing/preflight.rs) rejects legacy groups, caps nesting depth, and enforces per-message repeated-field budgets across merged singular submessages before `prost` allocates. Framing errors never scan for the next magic value: close the connection and re-handshake.

## 3. Protocol Versioning, Capabilities, and Schema Evolution

The shared schema package is `corvid.protocol.v1` ([`corvid.proto`](../../crates/corvid-protocol/proto/corvid.proto)), compiled reproducibly with `protox` and `prost-build` (exact versions in root `Cargo.toml`) into `OUT_DIR` without hand-editing generated code.

- **Handshake & compatibility**: Every peer negotiates `PROTOCOL_MAJOR`/`PROTOCOL_MINOR`, `MIN_COMPATIBLE_DAEMON_VERSION`, `MIN_COMPATIBLE_CLIENT_VERSION`, and optional `*_CAPABILITY` strings during `Hello`/`HelloResult` before attaching or mutating state. See [`crates/corvid-protocol/src/lib.rs`](../../crates/corvid-protocol/src/lib.rs) for the authoritative capability catalog.
- **Bootstrap immutability**: `Envelope` routing headers (`1..=7`), `Hello`, `HelloResult`, `Limits`, `RpcError`, `UpgradeDaemon`, and `DaemonUpgradeReady` are permanently immutable and guarded by [`bootstrap_compat.rs`](../../crates/corvid-protocol/tests/bootstrap_compat.rs). Cross-version runtime and handoff compatibility against `MIN_COMPATIBLE_DAEMON_VERSION` is verified in CI via `tui-cross-version-compat`.
- **Evolution rules**: Reserve removed numbers/names instead of reusing them; use additive `optional` fields with explicit presence; validate raw enum numbers instead of relying on `prost` default getters; declare all messages at top level; return `UnsupportedCapability` for unrecognized request bodies and invalidate caches on unrecognized state-changing events.
- **Presentation-neutral faults**: `ProtocolFault` messages emitted by shared crates never embed CLI commands, flags, or TUI-only instructions; wire `code` values remain stable across versions. See [`framing/session.rs`](../../crates/corvid-protocol/src/framing/session.rs) and [Error Formatting and Presentation Boundaries](../contributing/presentation-ux.md#error-formatting-and-presentation-boundaries).
- **Daemon upgrade channel**: Automatically started daemons advertise `daemon_upgrade.v1` on a separate authenticated upgrade socket, pausing admission, preparing live terminal-host handoff (`daemon_handoff.v1`), and flushing metadata before shutdown.

## 4. Major Protocol Surfaces

- **Control queries & policy**: `GetHost`, `GetCapabilities`, `GetConnectionStatus`, `ListClients`, `ListWorkspaces`, `GetSnapshot`, `SnapshotWatch`, `GetSnapshotPolicy`, `SetSnapshotPolicy`, `ClearSnapshots` (`cold_snapshot.v1`), `ControlRegisterPaneResume`, `ControlClearPaneResume` (`plugin_resume.v1`), `FocusViewTerminal`, `Ping`.
- **Interactive TUI/Desktop stream**: `Attach`, `InputChunk`, `PasteBegin`/`PasteChunk`/`PasteEnd`, `ResizeViewport`, `SelectView`, `CreateView` (including `launch` and `plugin_pane`), `CloseView`, `RenameView`, `ReorderTab`, `MoveTab`, `UpdatePluginPane` (`plugin_panes.v1`), `RestoreAgents`, `RestartTerminal`, `FrameApplied`, `Detach`, plus daemon events (`Attached`, `ViewChanged`, `RenderFrame`, `TerminalImage`, `TerminalDndRequest`, `TerminalNotification`, `ProtocolError`).
- **Hub Event Bus & Service Bridge**: `SubscribeHubEvents`, `HubEventBatch`, `ListHubHosts`, `ListHubTerminals`, `HubFocusTerminal`, `HubActionResult`, plus allowlisted `hub.services.v1` calls/events.
- **ExtensionHost & Multi-Host Mediation**: `RegisterPlugin`, `RetirePlugin`, `InvokePluginAction`, `FocusDesktopTarget`, `extension_service_bus.v1`, `extension_plugin_panes.v1`, `extension_config_read.v1`, `corvid.workspace_mediation.v1`, `corvid.remote_service_bus.v1`, and `remote_service_events.v1`.

Snapshots carry host/epoch/sequence, workspace trees, terminal metadata, client leases, and capabilities — never raw PTY bytes, prompts, answers, credentials, or `OSC7577_TOKEN`. Validation invariants live in [`snapshot/mod.rs`](../../crates/corvid-protocol/src/snapshot/mod.rs).

## 5. Atomic Snapshot and Watch Barrier

Each `ServerEpoch` publishes a strictly monotonic `u64` public sequence starting at `0`. `SnapshotWatch` captures an immutable snapshot at sequence `S` and registers the subscriber's bounded delta queue in the same coordinator critical section:

```text
client -> daemon: SnapshotWatch(request_id=q1)
coordinator: capture immutable snapshot S=40; install bounded delta queue atomically
encoder -> client: SnapshotBegin(epoch=E, seq=40)
coordinator: commit seq=41; enqueue delta(41)
encoder -> client: SnapshotChunk(0..n) from immutable state at 40
coordinator: commit seq=42; enqueue delta(42)
encoder -> client: SnapshotEnd(seq=40)
watch -> client: Delta(41), Delta(42), WatchReady(through_seq=42)
client: validate epoch, references, and contiguous sequence; atomically swap cache; mark Ready
```

- **Overflow and gaps**: If a delta queue fills during transfer or a sequence gap occurs, abort with `ResyncRequired` and request a fresh full snapshot. Never expose a partial snapshot as ready, and never hold PTY parsing or the global reducer for a slow watcher.
- **Epoch changes**: Any epoch change discards staged data and invalidates all live references.
- **Reconnection is not revalidation**: During `Connecting`/`Syncing`/`Offline`, keep last-known state labeled uncertain. A healthy control link or snapshot proves transport and cache consistency, not unobserved child-process history.
