# Corvid Plugins & `corvid-plugin-sdk`

Corvid supports out-of-process plugins that extend Desktop and the daemon TUI with Settings entries, command palette actions, and independent surface windows while keeping `corvidd` as the sole authority over PTYs, terminal state, and input leases.

## Security Boundary

Plugins **never** connect directly to `client.sock` or `control.sock`. Instead they connect only to two permission-gated local channels:

1. **Hub (`hub.sock` / Windows `corvid-hub-v1`, `PeerRole::Hub`)** — Read multi-host state (`hosts`, `terminals`), subscribe to live diffs, and invoke safe focus actions (`focus_terminal`).
2. **ExtensionHost (`extension.sock` / Windows `corvid-extension-host-v1`, `PeerRole::Extension`)** — Register manifest permissions, proxy permission-gated Hub queries/subscriptions, receive `InvokePluginAction` / `RetirePlugin`, dynamically register Command Palette commands (`RegisterPluginCommands`), and request `LaunchPluginPane`, `FocusDesktopTarget`, `RequestSessionRestore`, `SendPluginNotification`, or `DismissPluginNotification`.

Forbidden capabilities (`pty.write`, `agent.approve`, `terminal.spawn`) do not exist in the protocol or permission schema. Plugins never parse raw PTY OSC sequences directly; see [Native OSC Policy & OSC 7577](../architecture/osc-policy.md). For the two-axis scope/capability model, security boundaries, and multi-host routing architecture, see [Plugin Access Architecture](../architecture/plugins.md).

## License and Open-Source Philosophy

`corvid-plugin-sdk` and Corvid's bundled first-party plugins (`corvid.agent-deck` in `plugins/agent-deck` and `corvid.ai-agents` in `plugins/ai-agents`) are licensed under **`GPL-3.0-or-later`** ([GNU General Public License v3.0 or later](../../LICENSE-GPL-3.0)). Corvid's philosophy is that **plugin users must be able to inspect how the plugins running on their machine work**.

- **SDK-linked plugins**: Plugins that link `corvid-plugin-sdk` and are distributed to users must provide their corresponding source code under GPLv3-compatible terms. Permissive open-source licenses such as `MIT` and `Apache-2.0` are GPLv3-compatible when distributing source; closed-source plugin binaries are not permitted.
- **Core and CLI boundary**: Core Corvid crates and binaries remain licensed under [`Apache-2.0`](../../LICENSE). External out-of-process tools that interact solely through the language-agnostic CLI bridge (`corvid hub`) without linking `corvid-plugin-sdk` remain separate programs under GPLv3; technical provenance and distribution checks for third-party plugins are tracked separately.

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
  "min_corvid_version": "0.14.0",
  "entrypoint": {
    "unix": "needs-input-badge",
    "windows": "needs-input-badge.exe",
    "args": []
  },
  "permissions": ["read.terminals", "ui.commands"]
}
```

- `kind` supports `"background-service"` (started automatically with Desktop), `"pane"`, and `"ui-surface"` (started lazily on settings/command activation).
- Optional `"trust"` is derived from the installation directory (`bundled` vs `user` plugins directory) and can be omitted from `plugin.json`.
- Structural permissions (`service.provide`, `service.consume`, `ui.settings`, `ui.commands` for static `contributions.commands`, `ui.surface`, and `ui.pane`) are automatically implied from `provides`, `requires`, `kind`, and `contributions`.
- `contributions.companion_panes` works identically for bundled and user/remote-installed plugins.
- Optional `"scope"` supports `["local"]`, `["remote"]`, or `["local", "remote"]` to indicate whether the plugin is intended for local Desktop hosts, remote SSH/WSL daemon hosts, or both.
- Bundled plugins shipped with Corvid cannot be shadowed by user plugins with the same `id`.
- High-trust permissions such as `read.workspace_files`, `read.workspace_git`, and `net.http` are authorized when the user installs or enables the plugin.
- **UI and notification permissions**:
  - `ui.settings`: Registers a category card under Desktop **Settings**.
  - `ui.commands`: Registers static (`contributions.commands`) or dynamic (`HostClient::register_commands` / `HostClient::register_commands_async`) Command Palette entries (`Ctrl+Shift+P` / `Cmd+Shift+P` on Desktop, `Ctrl+] ?` in TUI).
  - `action.launch_pane`: Allows a plugin to request launching a validated command directly into a new tab or split pane (`HostClient::launch_pane` / `HostClient::launch_pane_async`).
  - `ui.surface`: Allows a plugin to open an independent surface window and focus Desktop targets.
  - `ui.notifications`: Allows a plugin to request host-mediated native OS notifications (`HostClient::notify`, `HostClient::notify_async`) and dismissals (`HostClient::dismiss_notification`, `HostClient::dismiss_notification_async`) via `PluginNotification` and `PluginNotificationAction` (`FocusTerminal` or `InvokeAction`). Corvid Desktop namespaces notification IDs per plugin (`plugin:<plugin_id>:<id>`), enforces permission, validation, and rate limits (10 notifications per 10 seconds) in `ExtensionServer`, and gates delivery through **Settings → Notifications → Plugin notifications**.
- **Native OSC terminal state & resume permissions**:
  - `read.terminals`: Grants `list_terminals` / `HubTopic::Terminals`, exposing normalized per-pane native OSC state (`program_status`, sanitized `program_resume`, `reported_directory`, `execution_context`) for both live terminals and empty rebooted panes carrying persisted resume metadata (`is_live = false`, `terminal_id = null`).
  - `read.user_vars`: Required *in addition to* `read.terminals` to receive `OSC 1337;SetUserVar` entries; otherwise `ExtensionServer` strips `user_vars` on both queries and event streams.
  - `read.terminal_process`: Required *in addition to* `read.terminals` to receive foreground process metadata (`TerminalInfo.process`); otherwise `ExtensionServer` strips `process` on both queries and event streams.
  - `action.register_resume`: Allows a plugin to register or clear a validated, shell-free resume command (`HostClient::register_pane_resume` / `clear_pane_resume`) for a live pane in the current epoch, taking priority over `OSC 7577`.
  - `sandbox.read_home_subdirs`: Optional manifest `sandbox` list of bounded relative subdirectories under `$HOME` (`%USERPROFILE%` on Windows) mounted read-only (rejecting `..`, absolute paths, and sensitive credential directories such as `.ssh`, `.gnupg`, `.aws`).
  - `storage.private`: Grants isolated per-plugin private persistence via `HostClient::storage_get` / `storage_set` / `storage_delete`.
  - Bundled `corvid.ai-agents` uses `read.terminals`, `read.user_vars`, and `storage.private` to track/persist AI-agent `SavedSession` records (`OSC 7501 session=` and `SetUserVar`) and expose unified `list_resumable_sessions`, `list_saved_sessions`, `resolve_pane_resume`, and `forget_saved_session` on `ai.sessions.v1`.

## Installing & Managing Plugins (Desktop & CLI)

### Top-Level `Corvid Plugins` Window
Open `⋯ → Plugins…` (or `Ctrl+]` → `Plugins`) to manage plugins independently from `Settings…`:

- **Target Host Selector**: Switch between `Local` and connected `SSH` / `WSL` hosts.
- **Installed**: View Bundled/User plugins, scope, and permissions; enable, disable, or remove user plugins with live hot reload (no Desktop restart required).
- **Browse**: Search the curated `registry.json` index or enter any GitHub `owner/repo` directly, review the requested permissions and SHA-256 fingerprint, and install.
- **Remote SSH/WSL Installs**: Desktop downloads and verifies the target OS/arch release archive + `SHA256SUMS` locally, then streams the verified archive over SSH/WSL stdin to `corvid plugin install-stdin --sha256 <hex>` so remote hosts do not need outbound internet access.

### CLI (`corvid plugin`)
```bash
corvid plugin list [--json]
corvid plugin install <owner/repo> [--version <tag>] [--yes] [--json]
corvid plugin enable <plugin-id> [--json]
corvid plugin disable <plugin-id> [--json]
corvid plugin remove <plugin-id> [--json]
```

## Spawn Environment Variables

When `PluginSupervisor` launches a plugin, it injects:

- `CORVID_PLUGIN_ID`
- `CORVID_PLUGIN_VERSION`
- `CORVID_EXTENSION_RUNTIME_DIR`
- `CORVID_PLUGIN_DATA_DIR`
- `CORVID_PLUGIN_AUTH_TOKEN`

Plugins access Hub queries and event streams through `ExtensionHost` RPCs (`ExtensionServer`) rather than connecting to `hub.sock` directly.

## Rust SDK (`corvid-plugin-sdk`)

`crates/corvid-plugin-sdk` hides internal `prost` / `compio` details behind `serde`-serializable domain DTOs and an internal I/O worker + `async-channel`, exposing **both synchronous methods and runtime-agnostic `*_async` methods** (safe inside `tokio`, `compio`, `smol`, or `gpui`):

- `HostClient::connect_from_env(&[...])`
- `HostClient::register_commands(&[...])` / `register_commands_async(&[...])`
- `HostClient::launch_pane(...)` / `launch_pane_async(...)`
- `HubClient::connect_default("my-plugin")`

## Language-Agnostic CLI Bridge (`corvid hub`)

Non-Rust plugins (Python, Node/Bun, Go, Shell) can consume the exact same Hub DTOs over JSON/NDJSON:

```bash
corvid hub hosts --json
corvid hub terminals --json
corvid hub events --topics hosts,terminals --json
corvid hub focus --host <UUID> --epoch <UUID> --terminal <UUID>
```
