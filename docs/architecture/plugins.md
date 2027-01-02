# Plugin Access Architecture and Multi-Host Routing

> Cross-cutting topology, security model, execution runtimes, and multi-host routing for Corvid plugins.
> See [Architecture Overview](overview.md) for system state ownership, [IPC, Protocol, and Snapshot Consistency](protocol.md) for daemon transport,
> [Native OSC Policy & OSC 7577](osc-policy.md) for native-vs-plugin terminal ingestion, [Plugin Workspace, Distribution, and Release Decoupling](plugin-distribution.md) for the separated `plugins/` workspace and release architecture, and [Plugins & SDK Guide](../guides/plugins.md) for manifest syntax and `corvid-plugin-sdk` usage.
> Concrete rules and permission definitions live in code docstrings:
> [`corvid-hub`](../../crates/corvid-hub/src/lib.rs),
> [`corvid-extension-host`](../../crates/corvid-extension-host/src/lib.rs),
> [`permissions.rs`](../../crates/corvid-extension-host/src/spec/permissions.rs),
> [`corvid-sandbox`](../../crates/corvid-sandbox/src/lib.rs),
> [`corvid-wasm-abi`](../../crates/corvid-wasm-abi/src/lib.rs), and
> [`host_registry.rs`](../../crates/corvid-desktop/src/host_registry.rs).

## 1. Topology and Cardinality (Implemented Invariant)

Corvid enforces **`1 Host (per OS user) = 1 Daemon (corvidd)`** ownership, with many-to-many client/daemon connections (`1 Daemon <- N Clients`, `1 Desktop -> M Daemons`):

```text
Corvid Desktop (1 process, N windows)
  ├── Local / SSH / WSL connections (M daemons)
  ├── corvid-hub (hub.sock) ──────────────► Fleet aggregation, safe actions, hub.services.v1
  └── corvid-extension-host (extension.sock)
        ├── PluginRuntime::Native (corvid-sandbox subprocesses)
        └── PluginRuntime::Wasm (corvid-wasm-host multi-tenant wasmi worker)
```

Plugins **never** connect directly to `client.sock`, `control.sock`, or SSH/WSL transports, and never receive raw terminal byte streams or credentials.

## 2. Two-Axis Plugin Access Model

Permissions are classified along two orthogonal axes defined in [`permissions.rs`](../../crates/corvid-extension-host/src/spec/permissions.rs): **Target Scope** and **Capability Boundary**.

### Axis A — Target Scope

| Scope | Addressing Key | Purpose & Typical Operations | Status |
|---|---|---|---|
| **Client-local** | Local process / window | Desktop UI (`ui.surface`, `ui.pane`, `ui.settings`, `ui.commands`), OS notifications (`ui.notifications`), `storage.private`, allowlisted `net.http` | Implemented |
| **Pane / Terminal** | `(host_id, epoch, pane_id \| terminal_id)` | Focus routing, normalized OSC/`user_vars` observation, session resume | Implemented |
| **Workspace** | `(host_id, workspace_id)` | Workspace file read (`read.workspace_files`), directory listing, git queries (`read.workspace_git`), session restore, pane launch | Implemented |
| **Host (`= Daemon`)** | `host_id` | Single-daemon status, remote plugin execution (`PluginScope::Remote`) | Partial (host state implemented; host reconnect RPCs proposed) |
| **Fleet (Multi-Host)** | `host_id = None` | Cross-host aggregation across local and connected SSH/WSL daemons (`corvid.ai-agents`, `corvid.agent-deck`) | Implemented (`DesktopHostRegistry`) |

### Axis B — Capability Boundary

`PluginTrust` (derived strictly from the scan directory) governs packaging provenance and fallback sandboxing rather than gating capabilities. All plugins share one uniform capability model across:

1. **Control-plane**: host/terminal metadata, `read.user_vars`/`read.terminal_process` gated fields, exact focus, pane launch, `action.register_resume`, and session restore through `HubServer` and `ExtensionServer`.
2. **Workspace-sandboxed**: mediated file, directory, and git RPCs confined strictly to the target workspace root via `ExtensionHostMediator` (`DesktopMediator` / `DaemonMediator`).

### Absolute Excluded Capabilities (Locked Invariant)

Across every scope, runtime, and trust tier, the following never exist in `PluginPermission` or the wire protocol:

- `pty.write`, `agent.approve`, arbitrary shell execution, or unsandboxed `terminal.spawn`
- Raw PTY byte streams or unparsed OSC sequences ([Native OSC Policy](osc-policy.md#1-core-architectural-policy))
- Per-PTY authentication secrets (`OSC7577_TOKEN`) or raw `OSC 7577` `argv`
- Direct `client.sock` / `control.sock` handles, SSH keys, or credentials
- Direct machine-wide host-OS access outside workspace roots (deferred)

## 3. Execution Runtimes & External Hub Bridges (Implemented)

- **`PluginRuntime::Native`**: Out-of-process executables supervised under OS-level sandboxing ([`corvid-sandbox`](../../crates/corvid-sandbox/src/lib.rs)): Landlock + seccomp-bpf on Linux, Seatbelt SBPL on macOS, and Restricted Token + `KILL_ON_JOB_CLOSE` Job Object on Windows.
- **`PluginRuntime::Wasm`**: Multi-tenant `wasmi` guest modules (`wasm32-unknown-unknown`) hosted inside a lazily spawned single-worker `corvid-wasm-host` sharing one `Engine` across isolated per-plugin `Store` instances with fuel and memory limits ([`corvid-wasm-abi`](../../crates/corvid-wasm-abi/src/lib.rs), [`corvid-wasm-host`](../../crates/corvid-wasm-host/src/main.rs)).
- **External allowlisted Hub bridges (`hub.services.v1`)**: External host-run integrations (such as Elgato Stream Deck / OpenDeck in [`plugins/stream-deck/README.md`](../../plugins/stream-deck/README.md)) consume allowlisted plugin services over `hub.sock` without registering as `ExtensionServer` plugins or bypassing `PeerRole::Hub` restrictions.

## 4. Desktop Multi-Host Registry & Unified Routing (Implemented)

Corvid Desktop maintains an app-scoped [`DesktopHostRegistry` and `HostRouter`](../../crates/corvid-desktop/src/host_registry.rs) (owned by `DesktopWindows`, independent of individual window lifetimes and host switches):

```text
snapshot_hub (shared Watch stream per endpoint/host)
  ├──► WorkspaceView (active Session InventoryWatch)
  └──► DesktopHostRegistry (bounded by MAX_TRACKED_HOSTS)
         ├──► HubServer (Fleet: upsert_host_snapshot / set_host_connection / remove_host)
         └──► HostRouter
                ├── endpoint_for_host(host_id)       ──► Focus & host-scoped RPCs
                └── endpoint_for_workspace(ws_id)    ──► DesktopMediator, Restore
```

Active sessions and background registry watches share the underlying `SharedWatch` per `(EndpointKey, host_id)`, keeping offline hosts visible for manual reconnect while evicting idle offline hosts first under `MAX_TRACKED_HOSTS`.

## 5. Cross-Host `ServiceBus` & Remaining Future Work

- **Cross-host `ServiceBus` (Implemented)**: `corvid.remote_service_bus.v1` (`CallService`) and `remote_service_events.v1` (`SubscribeRemoteService` / `UnsubscribeRemoteService`) bridge `(host_id, service_id)` calls and events across Local, SSH, and WSL transports via `DesktopMediator` and `RemoteServiceEventHub`, enforcing both `can_consume_service` and `effective_grant_scope().allows_host(host_id)`.
- **Grant scoping (`PluginGrantScope`)**: Persisted in `state.json` ([`registry/state.rs`](../../crates/corvid-extension-host/src/registry/state.rs)) to restrict high-trust permissions to explicit `allowed_hosts` / `allowed_workspaces` sets.
- **Direct Mode boundary**: `DirectLocal`, `DirectSsh`, and `DirectWsl` bypass `corvidd` and remain outside the Hub/plugin ecosystem by design.
- **Direct host-OS access (Excluded / Deferred)**: Machine-wide host-OS access outside workspace roots remains intentionally excluded pending concrete security design.
