# Terminal Runtime, Rendering, and Input

> Cross-cutting PTY, rendering, writer-ownership, exit-lifecycle, and input-fencing architecture.
> See [Architecture Overview](overview.md) for system ownership, [Native OSC Policy & OSC 7577](osc-policy.md) for OSC trust tiers, and [Terminal Qualification](../qualification/terminal.md) for runtime evidence.
> Concrete numeric limits and engine invariants live in code docstrings:
> [`corvid-core/src/lib.rs`](../../crates/corvid-core/src/lib.rs),
> [`corvid-protocol/src/lib.rs`](../../crates/corvid-protocol/src/lib.rs),
> [`corvid-vt/src/lib.rs`](../../crates/corvid-vt/src/lib.rs), and
> [`corvid-vt/src/ghostty/mod.rs`](../../crates/corvid-vt/src/ghostty/mod.rs).

## 1. PTY and Screen Pipeline

```text
PTY ordered bytes
  -> corvid-vt (libghostty-vt + slim residual OSC/CSI sidecars)
  -> terminal screen + modes + cursor + bounded scrollback
  -> per-client layout composition & frame comparison
  -> CRV1 kind-2 framed ANSI output (plus capability-gated Kitty image/DnD events)
  -> client outer terminal / Desktop GPUI renderer
```

`corvid-vt` wraps `libghostty-vt` for screen state, modes, query replies, reflow, scrollback, and cold scrollback compression, supplemented by slim residual sidecars in `crates/corvid-vt/src/sgr/`.

- **Child queries**: DSR/DA and similar queries are answered from the child's own emulated terminal state through its PTY write queue rather than forwarded indiscriminately to the outer terminal.
- **Child environment**: PTYs run with `TERM=xterm-256color` for universal SSH/container terminfo compatibility. When `kitty_graphics.v1` is negotiated, `XTVERSION` reports `ghostty 1.0.1 (corvid <version>)` and `TERM_PROGRAM=ghostty` without injecting `SendEnv`/`SetEnv` into `DirectSsh` arguments.
- **Capability-gated extensions**:
  - `clipboard_write.v1`: write-only `OSC 52` events scoped to the active writer route and client policy (clipboard read and window-control requests remain disabled).
  - `terminal_notifications.v1`: sanitized, rate-limited `OSC 9` (excluding `9;4`/`9;9`), `OSC 777;notify`, and `OSC 99` events on the active writer route.
  - `command_history.v1`: bounded `OSC 133`/`633` command boundaries across reflow/scrollback; untrusted `633;E` command lines and arbitrary `633;P` properties are discarded.
  - `kitty_graphics.v1`: coalesced visible placements and bounded PNG payloads; nested remote `OSC 3008` contexts automatically downgrade file-transfer mode to direct transfers only.
  - `kitty_dnd.v1`: `OSC 72` drop-accept tracking and `TerminalDndRequest` forwarding, falling back to shell-escaped path paste when unregistered.
  - `program_resume.v1`: token-authenticated `OSC 7577` resume records surviving `RIS` (`ESC c`) and transferring privately across `live_migrate.v1` upgrades.
- **Opt-in cold scrollback snapshots (`cold_snapshot.v1`)**: Disabled by default and locked off for root, Direct Mode, `--no-persist-snapshots`, or `CORVID_PERSIST_SNAPSHOTS=off`. Checkpoints write owner-private `CVDSNAP1` blobs (`state_dir/snapshots/<pane_uuid>.csnp`) verified by `host_id`, `pane_id`, owner UID, TTL, `ghostty_compat_version`, and SHA-256. Kitty image records are stripped by default (`crates/corvid-vt/src/ghostty/cold_snapshot.rs`), and restored panes emit an explicit historical divider before child output.

## 2. Rendering and Slow-Consumer Recovery

Each attached `ClientId` owns an independent renderer, viewport, previous frame, render generation, frame IDs, and bounded transmit queue.

1. On attach, reconnect, viewport resize, render generation change, terminal mode reset, or frame mismatch, invalidate the prior frame, re-establish known outer-terminal state, and emit a full composed frame.
2. Accept `FrameApplied` only after the client has written the complete frame to its TTY or renderer.
3. Disconnect stalled render clients and require a full redraw on reattach. Never drop half an ANSI frame and continue applying diffs, and never replay buffered input after reconnect.

## 3. Writer Ownership, Canonical Sizes, and Runtime Exits

- **Exclusive writer per pane**: Each live terminal pane has at most one writer lease at a time. Selecting a pane held by another client returns `WorkspaceBusy` unless performing an explicit user-initiated takeover (`attach.resume.v1` / `session_clients.v1`). External focus controls never steal writer leases.
- **Canonical PTY size**: The active writer's viewport (minus chrome when `workspace_ui.v1` is negotiated) sets the child PTY's single canonical size, clamped to `corvid-core`'s `Viewport::fit_screen()` screen budget. Detached terminals keep their last valid size.
- **Takeover and resume fencing**: Before transferring a lease, reject transfer during an active paste (`InputBusy`), fence the previous input route, resize the PTY, and install a new lease generation. `writer_resume.v1` allows Desktop to reconnect to its exact prior terminal with an in-memory resume token.
- **Runtime exits vs. daemon shutdown**:
  - **Clean exit (`exit 0`, no signal)**: Automatically closes the pane, transitions an active writer to the nearest available live pane via `ViewChanged` (detaching with `TerminalExited` only if no live pane remains), and clears persisted resume state.
  - **Abnormal exit (non-zero or signal)**: Keeps the pane open read-only with final output, scrollback, and exit status (`TerminalState.exit_status` set, `is_live = false`) until explicitly closed.
  - **Daemon shutdown / upgrade**: Leaves `process_exited == false` so saved layouts and empty panes stay intact for recovery.

## 4. Input Protocols and Route Fencing

- **Byte-preserving passthrough**: `InputChunk` carries original UTF-8 / legacy VT bytes and sequence boundaries rather than lossy key enums. Ctrl-C passes through to the child PTY.
- **Modal prefix and extended keyboards**: `Ctrl-]` enters command mode (repeating it sends a literal leader). In `auto` (default) or `kitty` mode on capable outer TTYs, `tui_palette.v2` enables Kitty keyboard disambiguation (`CSI = 1 ; 1 u`) to eliminate legacy `Esc` ambiguity while downgrading back to legacy VT bytes when the inner PTY or an active TUI overlay expects it. Precedence: CLI flags > environment variables > `tui-config.json` > defaults.
- **Route fencing**: Every input and paste delivery carries `(ClientId, connection_generation, view_revision, TerminalId, writer_lease_generation, input_sequence)`. Both coordinator and terminal worker reject stale routes. Partially decoded sequences are discarded on route change.
- **Paste transactions**: Captured at `PasteBegin`, bounded by `MAX_PASTE_BYTES` and `PASTE_CAPTURE_TIMEOUT` (`crates/corvid-core/src/lib.rs`), validated against the same route at `PasteEnd`, and written as a single serialized batch. Mid-write failure reports partial delivery and prohibits automatic retry.

## 5. Bounds and Overload Principles

Authoritative numeric limits live alongside their enforcing code rather than in a duplicated table here:

- Screen cell/column budget & paste limits: [`crates/corvid-core/src/lib.rs`](../../crates/corvid-core/src/lib.rs)
- Wire frame limits (`CONTROL_LIMIT`, `RENDER_LIMIT`): [`crates/corvid-protocol/src/framing/mod.rs`](../../crates/corvid-protocol/src/framing/mod.rs)
- History, image, notification, and clipboard caps: [`crates/corvid-protocol/src/lib.rs`](../../crates/corvid-protocol/src/lib.rs)
- Snapshot cap (`MAX_SNAPSHOT_BYTES`): [`crates/corvid-protocol/src/snapshot/mod.rs`](../../crates/corvid-protocol/src/snapshot/mod.rs)
- Scrollback byte cap, cell codepoints, and idle compression cadence: [`crates/corvid-vt/src/ghostty/mod.rs`](../../crates/corvid-vt/src/ghostty/mod.rs)
- Daemon connection & watch caps (`MAX_CONTROL_CONNECTIONS`, `MAX_TUI_CONNECTIONS`, `MAX_WATCHES`): [`crates/corvid-daemon/src/lib.rs`](../../crates/corvid-daemon/src/lib.rs)

Overload invariants:

- PTY byte parsing runs independently of render cadence; coalesce screen refreshes, never raw PTY bytes.
- Apply per-PTY backpressure without stalling unrelated PTYs or the global coordinator.
- A slow watch or render consumer never backpressures PTY parsing; overflow triggers `ResyncRequired` or disconnect.
- Under global pressure, reject new terminals/subscribers and evict optional scrollback/history rather than killing existing child processes.
