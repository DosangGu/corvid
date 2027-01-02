# Plugin Panes (`ui.pane`)

> Status: **Implemented** (PRs 1–3 of [#1079](https://github.com/DosangGu/corvid/issues/1079)).
> See [Architecture Overview](overview.md) for layout ownership, [Plugin Access Architecture](plugins.md) for the security model,
> and [IPC, Protocol, and Snapshot Consistency](protocol.md) for framing and capability negotiation.
> Concrete bounds and contracts live in code docstrings:
> [`corvid-core/src/layout.rs`](../../crates/corvid-core/src/layout.rs),
> [`corvid-sandbox/src/lib.rs`](../../crates/corvid-sandbox/src/lib.rs), and
> [`corvid-extension-host/src/surface_shm.rs`](../../crates/corvid-extension-host/src/surface_shm.rs).

Plugin Panes allow out-of-process, OS-sandboxed Corvid plugins to occupy a pane inside Corvid's `Workspace -> Tab -> Split Tree -> Pane` layout alongside ordinary terminals, without spawning a PTY or opening a separate OS window.

## 1. Layer Breakdown (Implemented)

| Layer | Scope |
|---|---|
| **Core, Protocol, Daemon, TUI (`plugin_panes.v1`)** | `PaneContent::Plugin`, `CreateView.plugin_pane`, `UpdatePluginPane`, writer-lease fencing, non-exclusive multi-viewer access, persistence, and TUI fallback placeholder |
| **Offscreen Surface, RAM SHM, Sandbox, ExtensionHost & SDK (`extension_plugin_panes.v1`)** | `SandboxProfile::OffscreenPane`, cross-platform RAM double-buffered BGRA8 SHM, `ConfigurePaneSurface` / `PresentPaneFrame` / `PaneFrameAck` / `PaneInputEvent` / `PaneHostRequest`, and framework-neutral `corvid-plugin-sdk::pane::PaneSurface` |
| **Desktop GPUI Compositor & Input/IME Bridge** | `PluginPaneView` mounting inside `WorkspaceView::panes`, `dirty_rects` -> `Arc<gpui::RenderImage>` -> `window.paint_image` / `drop_image` (zero Airspace bugs), `PaneFrameAck` pacing, global shortcut & `Ctrl+]` leader interception, pointer/key/clipboard/IME (`InputHandler` + `ime_cursor_rect`) bridge, theme/DPI sync, missing/crashed placeholder cards, and TUI `status_summary` display |

## 2. Core Layout and Daemon Invariants

- **No PTY allocated**: Creating or attaching a plugin pane allocates no `TerminalId`, no PTY, and no child process. `corvid_core::InputRoute` remains terminal-only (`terminal_id: Uuid`) for compile-time PTY worker isolation.
- **Terminal -> Plugin fencing**: Switching from a terminal pane to a plugin pane fences the previous PTY `InputRoute`, releases the client's `pane_claims`, bumps `view_revision`, and emits `ViewChanged` with an empty `RouteToken.terminal_id`. Stale `InputChunk` frames return `StaleRoute`.
- **Non-exclusive multi-viewer**: Clients viewing a plugin pane emit `ClientState.pane_writer_view = None` and hold no `pane_claims`, allowing multiple clients to view the same plugin pane concurrently.
- **Legacy client compatibility**: Clients without `plugin_panes.v1` skip plugin panes during default attach/tab/pane/close resolution and receive `UnsupportedCapability` if they explicitly target or create one.
- **TUI fallback**: Terminal clients attached to a plugin pane render a centered placeholder with the pane title, `plugin_id · view_kind`, `status_summary`, and leader-key navigation hints; ordinary keystrokes are discarded without leaking to any PTY.
- **Layout validation & wire caps**: See [`crates/corvid-core/src/layout.rs`](../../crates/corvid-core/src/layout.rs) (`MAX_PLUGIN_PANE_*`) and [`crates/corvid-protocol/src/schema/extension.rs`](../../crates/corvid-protocol/src/schema/extension.rs).

## 3. Offscreen Surface & Compositing Contract (Implemented)

- **Framework-neutral rendering**: Plugins render with any UI framework into premultiplied BGRA8 pixel buffers composited natively by Corvid Desktop (`window.paint_image`), avoiding Airspace / z-order bugs without imposing a host-defined widget tree.
- **Sandbox tier (`SandboxProfile::OffscreenPane`)**: Strictly between `Strict` and `UiSurface` — permits read-only fonts, RAM SHM, and optional headless GPU render nodes while denying display sockets, arbitrary disk, direct network, credentials, and daemon sockets ([`crates/corvid-sandbox/src/lib.rs`](../../crates/corvid-sandbox/src/lib.rs)).
- **Cross-platform RAM double-buffered SHM**: Zero SSD writes with `SIGBUS`-safe Linux `pread` reads, immediate `shm_unlink` on Linux/macOS, and owner-only DACL `CreateFileMappingW` on Windows ([`crates/corvid-extension-host/src/surface_shm.rs`](../../crates/corvid-extension-host/src/surface_shm.rs)). Transport enum starts with `ShmDoubleBufferBgra8` and reserves future zero-copy GPU transports (`Iosurface`, `Dmabuf`, `Dxgi`).
- **Bounded pacing & IME**: Double-buffered `PresentPaneFrame` / `PaneFrameAck` limits in-flight frames to 1 (0% CPU when idle), global Corvid shortcuts and `Ctrl+]` leader keys are intercepted before forwarding, and GPUI `InputHandler` forwards `ImePreedit` / `ImeCommit` / `ImeCancel` using the plugin-reported `ime_cursor_rect`.
- **Locked invariants**: Preserves `no pty.write`, `no agent.approve`, and `no raw PTY bytes`.
