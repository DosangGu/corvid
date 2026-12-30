# Plugin Access Architecture and Multi-Host Routing

> See [Architecture Overview](overview.md) for system state ownership, [IPC, Protocol, and Snapshot Consistency](protocol.md) for daemon transport and snapshot barriers,
> [Native OSC Policy & OSC 7577](osc-policy.md) for native-vs-plugin terminal ingestion, [Plugin Workspace, Distribution, and Release Decoupling](plugin-distribution.md) for the proposed unbundling and independent release architecture, and [Plugins & SDK Guide](../guides/plugins.md) for manifest syntax and `corvid-plugin-sdk` usage.

This document defines Corvid's plugin access model, security boundaries, and multi-host routing architecture. Sections explicitly distinguish **Implemented** behavior from **Proposed / Target Architecture**.

## 1. Topology and Cardinality (Implemented Invariant)

Corvid enforces a **`1 Host (per OS user) = 1 Daemon (corvidd)`** ownership boundary ([Architecture Overview](overview.md#2-locked-decisions-and-their-conditions)). Between clients and daemons, connections are **many-to-many (`N : M`)**:

- **`1 Daemon <- N Clients`**: A single `corvidd` instance serves multiple attached Desktop windows, TUI `corvid attach` clients, and control watchers concurrently.
- **`1 Desktop -> M Daemons`**: A single Corvid Desktop process connects concurrently to the local daemon, multiple SSH remote daemons, and WSL distributions.

```text
Corvid Desktop (1 process, N windows)
  ├── Local / SSH / WSL connections (M daemons)
  ├── corvid-hub (hub.sock) ──────────────► Fleet aggregation & safe Hub actions
  └── corvid-extension-host (extension.sock)
        ├── PluginTrust::Bundled (1st-party)
        └── PluginTrust::User (3rd-party)
```

### Isolation Invariant

Plugins **never** connect directly to `client.sock`, `control.sock`, or SSH/WSL transports, and never receive raw terminal byte streams or credentials. All daemon and workspace interactions are mediated through `corvid-hub` (`hub.sock`) and `corvid-extension-host` (`extension.sock`).

## 2. Two-Axis Plugin Access Model

Plugin capabilities are classified along two orthogonal axes: **Target Scope** (what entity is addressed) and **Capability Boundary** (what resource tier is accessed).

### Axis A — Target Scope (Addressing)

| Scope | Addressing Key | Purpose & Typical Operations | Status |
|---|---|---|---|
| **Client-local** | Local process / window | Desktop UI (`ui.surface`, `ui.settings`, `ui.commands`), OS notifications (`ui.notifications`), `storage.private`, allowlisted `net.http` | Implemented |
| **Pane / Terminal** | `(host_id, epoch, pane_id \| terminal_id)` | Focus routing, normalized OSC/`user_vars` observation, session resume | Implemented |
| **Workspace** | `(host_id, workspace_id)` | Workspace file read (`read.workspace_files`), directory listing, git queries (`read.workspace_git`), session restore, pane launch | Implemented |
| **Host (`= Daemon`)** | `host_id` | Single-daemon status, remote plugin execution (`PluginScope::Remote`), host-scoped control actions such as reconnect | Partial (host state implemented; host-scoped control actions such as reconnect proposed) |
| **Fleet (Multi-Host)** | `host_id = None` | Cross-host aggregation across local and all connected SSH/WSL daemons (`corvid.ai-agents`, `corvid.agent-deck`, cross-host attention) | Target architecture tracked in `#938` |

### Axis B — Capability Boundary (Resource Tier)

`PluginTrust` (`Bundled` vs `User`, derived from the scan directory) governs packaging lifecycle and OS sandbox fallback policy rather than gating plugin capabilities such as `companion_panes`, keeping bundled, remote-synced, and future optionally-downloaded plugins on one unified capability model.

1. **Control-plane (Daemon metadata & safe actions)** — Implemented for `PluginTrust::Bundled` and `PluginTrust::User`. Exposes host records, terminal metadata (including `read.terminal_process`-gated foreground process info), exact focus, pane launch, `action.register_resume` (shell-free pane resume registration), and session restore through `HubServer` and `ExtensionServer`.
2. **Workspace-sandboxed** — Implemented for `PluginTrust::Bundled` and `PluginTrust::User` (high-trust authorization at install/enable time). Mediated by `ExtensionHostMediator` (`DesktopMediator` / `DaemonMediator`), strictly confined to the target workspace root (`workspace_read_file`, `workspace_list_dir`, `workspace_git_query`). Path traversal or access outside the workspace root is rejected. Plugins needing read-only access to specific home-directory tool metadata may also declare bounded relative `sandbox.read_home_subdirs` entries (rejecting `..`, absolute paths, and sensitive credential directories such as `.ssh`, `.gnupg`, `.aws`, `.kube`, `.docker`, `.pki`, `.password-store`, `.netrc`, `.git-credentials`, `.config/corvid`).

### Absolute Forbidden / Excluded Capabilities (Locked Invariant)

Across every scope and trust level, the following capabilities do not exist in `PluginPermission` or the wire protocol and must not be exposed to plugins:

- `pty.write`, `agent.approve`, arbitrary shell execution, or unsandboxed `terminal.spawn`
- Raw PTY byte streams or unparsed OSC sequences ([Native OSC Policy](osc-policy.md#1-core-architectural-policy))
- Per-PTY authentication secrets (`OSC7577_TOKEN`) or raw `OSC 7577` `argv`
- Direct `client.sock` / `control.sock` handles, SSH keys, or credentials
- Direct machine-wide / host-OS access outside workspace roots is currently excluded (deferred to §4.5)

### Scope × Capability Matrix

| Target Scope | Control-Plane | Workspace-Sandboxed |
|---|---|---|
| **Client-local** | Implemented (UI / storage / HTTP proxy) | N/A |
| **Pane / Terminal** | Implemented (`Bundled` + `User`) | N/A |
| **Workspace** | Implemented (`Bundled` + `User`) | Implemented (`Bundled` + `User`) |
| **Host (`= Daemon`)** | Implemented for state (`Bundled` + `User`); host reconnect Proposed | N/A |
| **Fleet (Multi-Host)** | Implemented in Hub/SDK (`#938` fixes Desktop sync) | N/A |

## 3. Desktop Multi-Host Registry & Unified Routing Layer (Target Architecture — Tracked in `#938`)

Downstream crates (`corvid-hub`, `corvid-ai-agents`, `plugins/agent-deck`) already support multi-host state keyed by `(host_id, epoch, ...)`. Historically, `corvid-desktop` coupled Hub publishing and endpoint maps to per-window active sessions (`PluginServices::window_hosts` in `crates/corvid-desktop/src/plugin_host.rs` and per-window `known_sessions` / `watch_host` in `crates/corvid-desktop/src/workspace/session.rs`), causing background hosts to be pruned whenever a window switched hosts or entered Direct Mode.

The target Desktop architecture replaces window-coupled state with an app-scoped registry and unified router:

```text
snapshot_hub (shared Watch stream per endpoint/host)
  │
  ├──► WorkspaceView (active Session InventoryWatch; shares SharedWatch)
  │
  └──► DesktopHostRegistry (owned by DesktopWindows; app lifetime)
         │
         ├──► HubServer (Fleet: upsert_host_snapshot / set_host_connection / remove_host)
         ├──► Switcher / Connections / Creation UI (read-only view across all windows)
         └──► HostRouter
                ├── endpoint_for_host(host_id) ──────► Focus, host reconnect / future host-scoped control RPCs
                └── endpoint_for_workspace(ws_id) ───► DesktopMediator (Workspace RPCs), Restore
```

### Key Properties of the Target Architecture

1. **App-scoped lifecycle**: `DesktopHostRegistry` lives on `DesktopWindows`, independent of individual `WorkspaceView` lifetimes (surviving single-window host switches, multi-window closes, and 0-window states on macOS).
2. **Unified `HostRouter`**: `DesktopHubActions` (focus/ack), `DesktopMediator` (workspace file/git), `SessionRestoreRequested`, and host reconnect / future host-scoped control RPCs all resolve endpoints through one shared router (`endpoint_for_host` / `endpoint_for_workspace`) instead of maintaining separate ad-hoc maps.
3. **Shared `snapshot_hub::Subscription` without teardown churn**: Active window sessions (`InventoryWatch`) and background registry watches share the underlying `SharedWatch` per `(EndpointKey, host_id)`, eliminating SSH control relay teardown and respawn when switching hosts in a window.
4. **Explicit connection status & bounded eviction**: `SnapshotUpdate` distinguishes `WatchStatus` (`Connecting`, `Ready`, `Offline`, `Incompatible`) from `manual_reconnect_required` (SSH banner semantics). `DesktopHostRegistry` retains `Offline` hosts (and their `host_endpoints` for manual reconnect/focus) until evicted under `MAX_TRACKED_HOSTS`, protecting hosts currently open in any Desktop window and evicting offline/oldest background hosts first.
5. **UI-thread drop safety & startup hydration**: `SharedWatch` drops (`thread.join()`) run on background tasks rather than the GPUI foreground thread, and `start_plugin_services` hydrates `HubServer` from `DesktopHostRegistry` immediately upon becoming ready.

Because `HostRouter` indexes both `host_id` and `workspace_id` across all connected local, SSH, and WSL daemons, host reconnect, future host-scoped control RPCs (`endpoint_for_host`), and cross-host `ServiceBus` bridging layer directly onto this infrastructure without re-architecting Desktop host management.

## 4. Deferred Extension & Boundary Topics (Proposed / Future Work)

### 4.1 Grant Scoping (Host & Workspace Permission Binding)

Currently, high-trust permissions such as `read.workspace_files` or `read.workspace_git` apply uniformly across all connected hosts and workspaces once authorized. When plugins operate across mixed environments (for example, local workstations alongside production SSH hosts), permission grants should be scopeable to specific `host_id` or `workspace_id` allowlists enforced in `ExtensionServer`.

### 4.2 Cross-Host `ServiceBus` Bridging (`PluginScope::Remote` <-> Local UI)

Implemented via `corvid.remote_service_bus.v1` (request/response `CallService`) and `remote_service_events.v1` (`SubscribeRemoteService` / `UnsubscribeRemoteService` streaming over `control.sock` for Local, SSH, and WSL transports). `corvid-desktop` bridges `(host_id, service_id)` calls and subscriptions through `DesktopMediator` and `RemoteServiceEventHub`, stamping `host_id` on every delivered `ServiceEventBatch` and `ServiceProviderChanged`, emitting `available: false` on stream drop/offline, and re-subscribing automatically when the host returns online. Remote subscriptions enforce both `can_consume_service` and `effective_grant_scope().allows_host(host_id)`.

### 4.3 Explicit Target Addressing on Workspace Actions

`WorkspaceReadFileRequest`, `WorkspaceListDirRequest`, and `WorkspaceGitQueryRequest` already identify `workspace_id`, whereas `ExtensionHostEvent::PaneLaunchRequested` relies on `last_action_window` and `SessionRestoreRequested` searches open windows. Adding optional `(host_id, workspace_id)` target fields allows background or multi-host plugins to target non-focused workspaces deterministically.

### 4.4 Direct Mode Boundary

Direct Mode (`DirectLocal`, `DirectSsh`, `DirectWsl`) runs PTYs directly in Corvid Desktop without a `corvidd` daemon (`hub_snapshot: None`). By design, Direct Mode stays outside the daemon/Hub/plugin ecosystem unless a separate synthetic-host projection is explicitly designed in the future.

### 4.5 Direct Host-OS Access (Excluded / Deferred)

Direct machine-wide / host-OS access outside workspace roots (for example, arbitrary host files or system/hardware metrics) is intentionally excluded from the current plugin model and `corvid-plugin-sdk`. Its trust boundaries, permission model, and mediation surface will be designed separately if and when concrete requirements justify it.
