# Host-Rendered Plugin Panes (`ui.pane`)

> Status: **Partially Implemented** (PR 1 of [#1079](https://github.com/DosangGu/corvid/issues/1079)).
> See [Architecture Overview](overview.md) for layout ownership, [Plugin Access Architecture](plugins.md) for the security model,
> and [IPC, Protocol, and Snapshot Consistency](protocol.md) for framing and capability negotiation.

Host-rendered Plugin Panes allow out-of-process, OS-sandboxed Corvid plugins to occupy a pane inside Corvid's `Workspace → Tab → Split Tree → Pane` layout alongside ordinary terminals, without spawning a PTY or opening a separate OS window.

## 1. Status Breakdown

| Layer | Scope | Status |
|---|---|---|
| **PR 1 (Core, Protocol, Daemon, TUI)** | `PaneContent::Plugin`, `plugin_panes.v1`, `CreateView.plugin_pane`, `UpdatePluginPane`, writer-lease fencing, non-exclusive multi-viewer access, persistence, and TUI fallback placeholder | **Implemented** |
| **PR 2 (ExtensionHost & SDK)** | `PluginPermission::UiPane`, `PluginKind::Pane`, `contributions.panes`, lazy-spawn `AttachPluginPane` / `DetachPluginPane`, `UpsertPaneView`, chunked `UpsertPaneBuffer`, `PaneInteractionEvent` | Planned |
| **PR 3 (Desktop Mount & Core Widgets)** | GPUI mounting inside `WorkspaceView::panes`, core declarative widgets (`Split`, `Stack`, `Tabs`, `Toolbar`, `Banner`, `Button`, `Toggle`, `Select`, `TextInput`, `ListTree`, `Markdown`, `EmptyState`), missing-plugin placeholder | Planned |
| **PR 4 (Virtualized Code/Diff Canvases)** | Virtualized GPUI `CodeCanvas` and `DiffCanvas`, `SyntaxPalette`, spotlighting/dimming, collapsible inline callouts, drag line-range selection | Planned |

## 2. Implemented Architecture (`plugin_panes.v1`)

### Domain Layout (`corvid-core`)

`Node::Pane` carries a backward-compatible `#[serde(default)] content: PaneContent` field:

- `PaneContent::Terminal` (default; omitted when serializing `state.json` so terminal-only layouts remain unchanged).
- `PaneContent::Plugin(PluginPaneSpec)` with:
  - `plugin_id` (`<= 64` bytes, ASCII lowercase/digits/`.``-``_`, no `..` or leading `.`/`-`)
  - `view_kind` (same identifier rules as `plugin_id`)
  - `title` (optional, `<= 128` bytes, sanitized against control and bidi format characters)
  - `state_json` (optional, `<= 4096` bytes, no NUL bytes, non-secret binding/restore state only)

`Layout::validate()` rejects `last_cwd` on plugin panes. Tab and pane display titles resolve in order: explicit pane title override → `spec.title` → `spec.view_kind` → `Pane N`.

### Wire Protocol (`corvid-protocol`)

Advertised via `PLUGIN_PANES_CAPABILITY = "plugin_panes.v1"`:

- `LayoutNodeState.plugin_pane` (`PluginPaneState`, tag `7`): carries `plugin_id`, `view_kind`, and optional `state_json`. Snapshots reject `plugin_pane` on split nodes, reject `resume_info` / `saved_snapshot_unix_secs` on plugin panes, and reject live `TerminalState` entries targeting a plugin pane.
- `CreateView.plugin_pane` (`PluginPaneCreate`, tag `11`): mutually exclusive with `launch`. Supported on `TabLabel`, `SplitAxis`, and `SplitPane` targets; rejected on workspace creation and `OpenPane`.
- `UpdatePluginPane` (tag `159`) / `PluginPaneUpdated` (tag `160`): updates or clears a plugin pane's persisted `title` and/or `state_json`, gated on `plugin_panes.v1` and `expected_view_revision`.

### Daemon State Machine & Writer-Lease Fencing (`corvid-daemon`)

`corvid_core::InputRoute` remains terminal-only (`terminal_id: Uuid`), preserving compile-time isolation for PTY workers. The daemon session layer tracks `ClientRoute { ..., terminal_id: Option<Uuid> }` and `ActiveTarget::{Terminal, Plugin}`:

- **No PTY allocated**: Creating or attaching a plugin pane allocates no `TerminalId`, no `Slot`, and no child process.
- **Terminal → Plugin**: Fences the client's previous PTY `InputRoute`, releases all `pane_claims` belonging to that client, bumps `view_revision`, and emits `ViewChanged` with an empty `RouteToken.terminal_id`. Sibling live terminals in the same tab remain alive and eligible for `pane_stream` live previews. Stale `InputChunk` frames carrying the retired terminal route are rejected with `StaleRoute`.
- **Non-exclusive multi-viewer**: Clients viewing a plugin pane emit `ClientState.pane_writer_view = None` and hold no `pane_claims`, allowing multiple clients to view the same plugin pane simultaneously without writer conflicts.
- **Workspace control**: An attached client actively viewing a plugin pane in workspace `W` may still execute layout operations (`CreateView`, `CloseView`, `RenameView`, `ReorderTab`, `UpdatePluginPane`, `MoveTab`, `DisconnectWorkspaceClients`) in `W`, subject to `check_pane_available` so other clients' claimed terminals cannot be disturbed.
- **Close & restart semantics**: Closing a terminal pane next to a plugin pane transitions `plugin_panes.v1`-capable clients to the plugin pane (and vice versa). `restore_workspace` and startup `auto_restore_on_startup` skip plugin panes. `restart_terminal` rejects plugin panes.
- **Legacy client compatibility**: Clients that do not advertise `plugin_panes.v1` skip plugin panes during default attach/tab/pane/close resolution and receive `UnsupportedCapability` if they explicitly target or create one.

### TUI Fallback (`corvid-daemon`)

For terminal clients (`!workspace_ui`) attached to a plugin pane, `Composition::paint` renders a centered placeholder displaying the pane title, `plugin_id · view_kind`, `"Plugin pane · rendered in Corvid Desktop"`, and shortcut hints (`Ctrl+] p`, `Ctrl+] t`, `Ctrl+] q`). Sibling terminal panes in the same split tab continue rendering normally. Ordinary keystrokes are discarded without leaking into any PTY; minimal leader-key navigation (`Ctrl+]` followed by `q`, `n`, `p`, `]`/`[`/`Tab`, `x`, `c`) remains available.

## 3. Planned Extension & Rendering Contract (PRs 2–4)

- **Strict sandbox**: `ui.pane` plugins will run under `SandboxProfile::Strict` with zero direct workspace disk, raw network, credential, or display-server access.
- **Bounded host-rendered frames**: Widget trees (`<= 16` depth, `<= 512` nodes) and decoupled chunked `CodeBuffer` / `DiffBuffer` patches (`<= 192 KiB` per chunk within `CONTROL_LIMIT`, `<= 2 MiB` assembled per buffer) will be rendered natively in GPUI by `corvid-desktop`.
- **Locked invariants**: Preserves `#700` invariants (`no pty.write`, `no agent.approve`, `no raw PTY bytes`).
