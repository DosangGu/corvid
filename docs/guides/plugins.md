# Corvid Plugins & `corvid-plugin-sdk`

Corvid supports out-of-process plugins that extend Desktop with toolbar items, Settings entries, command palette actions, and independent surface windows while keeping `corvidd` as the sole authority over PTYs, terminal state, and input leases.

## Security Boundary

Plugins **never** connect directly to `client.sock` or `control.sock`. Instead they connect only to two permission-gated local channels:

1. **Hub (`hub.sock` / Windows `corvid-hub-v1`, `PeerRole::Hub`)** — Read multi-host state (`hosts`, `agents`, `attention`, `terminals`), subscribe to live diffs, and invoke safe actions (`focus_agent`, `acknowledge_attention`).
2. **ExtensionHost (`extension.sock` / Windows `corvid-extension-host-v1`, `PeerRole::Extension`)** — Register manifest permissions, proxy permission-gated Hub queries/subscriptions, contribute Tier 1 Desktop toolbar items, receive `InvokePluginAction` / `OpenPluginSurface` / `RetirePlugin`, and request `FocusDesktopTarget` or `RequestSessionRestore`.

Forbidden capabilities (`pty.write`, `agent.approve`, `terminal.spawn`) do not exist in the protocol or permission schema. Plugins never parse raw PTY OSC sequences directly; see [Native OSC Policy & OSC 7577](../architecture/osc-policy.md).

## Plugin Manifest (`plugin.json`)

Place user plugins under `$XDG_CONFIG_HOME/corvid/plugins/<plugin-name>/plugin.json` (or `%APPDATA%\corvid\plugins\<plugin-name>\plugin.json` on Windows):

```json
{
  "schema_version": 1,
  "id": "community.needs-input-badge",
  "name": "Needs Input Badge",
  "version": "0.1.0",
  "publisher": "community",
  "trust": "user",
  "kind": ["background-service"],
  "min_corvid_version": "0.14.0",
  "entrypoint": {
    "unix": "needs-input-badge",
    "windows": "needs-input-badge.exe",
    "args": []
  },
  "permissions": ["read.agents", "ui.toolbar"]
}
```

- `kind` supports `"background-service"` (started automatically with Desktop) and `"ui-surface"` (started lazily on toolbar/settings/command activation).
- Optional `"scope"` supports `["local"]`, `["remote"]`, or `["local", "remote"]` to indicate whether the plugin is intended for local Desktop hosts, remote SSH/WSL daemon hosts, or both.
- Bundled plugins shipped with Corvid cannot be shadowed by user plugins with the same `id`.
- High-trust permissions such as `read.workspace_files`, `read.workspace_git`, `scm.pr.read`, `scm.pr.write`, and `net.http` are authorized when the user installs or enables the plugin; `scm.pr.write` lets an enabled plugin execute `gh pr comment` when `ScmPrQueryRequest.confirmed` is set as a plugin-side safety latch (no per-call host confirmation popup is shown).
- **Native OSC terminal state permissions**:
  - `read.terminals`: Grants `list_terminals` / `HubTopic::Terminals`, exposing normalized per-pane native OSC state (`program_status`, sanitized `program_resume`, `reported_directory`, `execution_context`) for both live terminals and empty rebooted panes carrying persisted resume metadata (`is_live = false`, `terminal_id = null`).
  - `read.user_vars`: Required *in addition to* `read.terminals` to receive `OSC 1337;SetUserVar` entries; otherwise `ExtensionServer` strips `user_vars` on both queries and event streams.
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
- `HubClient::connect_default("my-plugin")`
- See `crates/corvid-plugin-sdk/examples/needs_input_badge.rs` for a complete example.

## Language-Agnostic CLI Bridge (`corvid hub`)

Non-Rust plugins (Python, Node/Bun, Go, Shell) can consume the exact same Hub DTOs over JSON/NDJSON:

```bash
corvid hub hosts --json
corvid hub agents --json
corvid hub attention --json
corvid hub terminals --json
corvid hub events --topics hosts,agents,attention,terminals --json
corvid hub focus --host <UUID> --epoch <UUID> --run <UUID>
corvid hub ack --host <UUID> --epoch <UUID> --run <UUID> --attention <ID>
```
