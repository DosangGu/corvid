# Corvid Plugins & `corvid-plugin-sdk`

Corvid supports out-of-process plugins that extend Desktop and the daemon TUI with Settings entries, Command Palette actions, offscreen `ui.pane` views, and independent surface windows while keeping `corvidd` as the sole authority over PTYs, terminal state, and input leases.

## Security Boundary

Plugins **never** connect directly to `client.sock` or `control.sock`. Instead they communicate through two permission-gated local channels:

1. **Hub (`hub.sock` / Windows `corvid-hub-v1`, `PeerRole::Hub`)** — Read multi-host state (`hosts`, `terminals`), subscribe to live diffs, invoke safe focus actions (`focus_terminal`), and access allowlisted `hub.services.v1` plugin services (used by external integrations such as Stream Deck).
2. **ExtensionHost (`extension.sock` / Windows `corvid-extension-host-v1`, `PeerRole::Extension`)** — Register manifest permissions, proxy permission-gated Hub queries/subscriptions, receive `InvokePluginAction` / `RetirePlugin`, dynamically register Command Palette commands, mount offscreen `ui.pane` surfaces, and request `LaunchPluginPane`, `FocusDesktopTarget`, `RequestSessionRestore`, `SendPluginNotification`, or `DismissPluginNotification`.

Forbidden capabilities (`pty.write`, `agent.approve`, `terminal.spawn`) do not exist in the protocol or permission schema. Plugins never parse raw PTY OSC sequences directly; see [Native OSC Policy & OSC 7577](../architecture/osc-policy.md). For the two-axis scope/capability model, runtimes, and multi-host routing, see [Plugin Access Architecture](../architecture/plugins.md).

## License and Open-Source Philosophy

`corvid-plugin-sdk` and Corvid's first-party plugins (`corvid.agent-deck`, `corvid.ai-agents`, `corvid.code-guide`, `corvid.code-reader`, and `plugins/stream-deck` in the separate `plugins/Cargo.toml` workspace) are licensed under **`GPL-3.0-or-later`** ([GNU General Public License v3.0 or later](../../LICENSE-GPL-3.0)).

- **SDK-linked plugins**: Plugins that link `corvid-plugin-sdk` and are distributed to users must provide their corresponding source code under GPLv3-compatible terms (`MIT`/`Apache-2.0` are compatible when distributing source).
- **Core and CLI boundary**: Core Corvid crates and binaries remain licensed under [`Apache-2.0`](../../LICENSE). External out-of-process tools using only the CLI bridge (`corvid hub`) without linking `corvid-plugin-sdk` remain separate programs.

## Plugin Manifest (`plugin.json`)

Place user plugins under `$XDG_CONFIG_HOME/corvid/plugins/<plugin-name>/plugin.json` (or `%APPDATA%\corvid\plugins\<plugin-name>\plugin.json` on Windows):

```json
{
  "schema_version": 1,
  "id": "community.needs-input-badge",
  "name": "Needs Input Badge",
  "version": "0.1.0",
  "publisher": "community",
  "kind": ["background-service"],
  "runtime": "native",
  "min_corvid_version": "0.26.0",
  "entrypoint": {
    "unix": "needs-input-badge",
    "windows": "needs-input-badge.exe",
    "args": []
  },
  "permissions": ["read.terminals", "ui.commands"]
}
```

- `kind`: `"background-service"`, `"pane"` (offscreen `ui.pane`), and `"ui-surface"` (started lazily on activation).
- `runtime`: `"native"` (default, OS-sandboxed subprocess via `corvid-sandbox`) or `"wasm"` (`entrypoint.wasm`, hosted in the multi-tenant `corvid-wasm-host` `wasmi` worker using `corvid-plugin-sdk` with `features = ["wasm"]`).
- Structural permissions (`service.provide`, `service.consume`, `ui.settings`, `ui.commands` for static `contributions.commands`, `ui.surface`, `ui.pane`) are inferred from `provides`, `requires`, `kind`, and `contributions`.
- `scope`: `["local"]`, `["remote"]`, or `["local", "remote"]`.
- `trust` is derived strictly from the installation directory (`bundled` vs `user`); user manifests cannot elevate trust.
- Authoritative field limits and permission rules live in [`spec/manifest.rs`](../../crates/corvid-extension-host/src/spec/manifest.rs) and [`spec/permissions.rs`](../../crates/corvid-extension-host/src/spec/permissions.rs).

### Notable Permissions

- `ui.settings`, `ui.commands`, `ui.surface`, `ui.pane`, `action.launch_pane`
- `ui.notifications`: host-mediated OS notifications (rate-limited at 10 per 10 s, namespaced `plugin:<plugin_id>:<id>`, gated by **Settings → Notifications → Plugin notifications**).
- `read.terminals`: normalized per-pane OSC state (`program_status`, sanitized `program_resume`, `reported_directory`, `execution_context`) for both live and empty rebooted panes.
- `read.user_vars`: required *in addition to* `read.terminals` to receive `OSC 1337;SetUserVar`.
- `read.terminal_process`: required *in addition to* `read.terminals` to receive foreground process metadata (`TerminalInfo.process`).
- `action.register_resume`: registers or clears a shell-free pane resume command for a live pane in the current epoch (takes precedence over `OSC 7577`).
- `storage.private`: isolated per-plugin private key-value persistence.

## Installing & Managing Plugins (Desktop & CLI)

### Top-Level `Corvid Plugins` Window
Open `⋯ → Plugins…` (or `Ctrl+]` → `Plugins`) to manage plugins independently from `Settings…`:

- **Target Host Selector**: Switch between `Local` and connected `SSH` / `WSL` hosts.
- **Installed**: View provenance, scope, and permissions; enable, disable, update, or remove plugins with live hot reload.
- **Browse**: Search the official `registry.json` v2 catalog (`https://dosanggu.github.io/corvid/registry.json`), configure additional custom registry URLs, or enter any GitHub `owner/repo`. Installs disclose source, SHA-256 digest, origin (`First-party` vs `External`), and requested permissions; updates that add new permissions require explicit re-approval.
- **Remote SSH/WSL Installs**: Desktop downloads and SHA-256-verifies target archives locally, then streams them over stdin to `corvid plugin install-stdin --sha256 <hex>` so remote hosts need no outbound internet access.

### CLI (`corvid plugin`)
```bash
corvid plugin list [--json]
corvid plugin install <owner/repo> [--version <tag>] [--yes] [--json]
corvid plugin update [--all] [--yes] [--json]
corvid plugin enable <plugin-id> [--json]
corvid plugin disable <plugin-id> [--json]
corvid plugin remove <plugin-id> [--json]
```

## Spawn Environment Variables

When `PluginSupervisor` launches a native plugin, it injects:

- `CORVID_PLUGIN_ID`
- `CORVID_PLUGIN_VERSION`
- `CORVID_EXTENSION_RUNTIME_DIR`
- `CORVID_PLUGIN_DATA_DIR`
- `CORVID_PLUGIN_AUTH_TOKEN`

## Rust SDK (`corvid-plugin-sdk`)

[`crates/corvid-plugin-sdk`](../../crates/corvid-plugin-sdk/README.md) hides internal `prost` / `compio` details behind `serde` DTOs and exposes **both synchronous and runtime-agnostic `*_async` methods** (safe inside `tokio`, `compio`, `smol`, or `gpui`):

- `HostClient::connect_from_env(&[...])` — ExtensionHost RPCs, dynamic commands, storage, notifications, and ServiceBus.
- `HubClient::connect_default("my-plugin")` — Direct Hub queries, diffs, safe focus, and `hub.services.v1` calls/subscriptions.
- `PaneSurface` — Framework-neutral offscreen `ui.pane` double-buffered SHM surface API.
- `WasmHostClient` / `PluginGuest` (`features = ["wasm"]`) — Guest SDK for `wasm32-unknown-unknown` plugins hosted by `corvid-wasm-host`.

## Language-Agnostic CLI Bridge (`corvid hub`)

Non-Rust plugins (Python, Node/Bun, Go, Shell) can consume the same Hub DTOs over JSON/NDJSON:

```bash
corvid hub hosts --json
corvid hub terminals --json
corvid hub events --topics hosts,terminals --json
corvid hub focus --host <UUID> --epoch <UUID> --terminal <UUID>
```
