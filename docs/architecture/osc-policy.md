# Native Terminal OSC Policy & OSC 7577 (Program Resume Protocol)

> See [Architecture Overview](overview.md) for state ownership, [Terminal Runtime](terminal-runtime.md) for VT/PTY bounds,
> [Providers and Exact Focus](providers-and-focus.md) for passive terminal observation and `corvid.ai-agents` attention synthesis, and [Plugins & SDK](../guides/plugins.md) for Hub/ExtensionHost permissions.
> Authoritative parsing, MAC verification, and ownership invariants live in code docstrings:
> [`crates/corvid-vt/src/lib.rs`](../../crates/corvid-vt/src/lib.rs),
> [`crates/corvid-vt/src/sgr/mod.rs`](../../crates/corvid-vt/src/sgr/mod.rs),
> [`crates/corvid-vt/src/sgr/program_resume.rs`](../../crates/corvid-vt/src/sgr/program_resume.rs), and
> [`crates/corvid-vt/src/sgr/program_status.rs`](../../crates/corvid-vt/src/sgr/program_status.rs).

## 1. Core Architectural Policy

Corvid treats terminal OSC (Operating System Command) sequences as a **native runtime responsibility**:

1. **Native-only ingestion**: All OSC parsing, framing, bounding, sanitization, cryptographic verification, and process-ownership checks live exclusively inside `corvid-vt` (`libghostty-vt 1.1.0` native callbacks and `UNKNOWN_SEQUENCE` for SGR colon-RGB, `OSC 7501`, `OSC 9;4`, `OSC 52`, `OSC 133`, `OSC 633`, `OSC 7577`, and `RIS`; slim residual sidecars only for C-ABI-unexposed `OSC 22` stack, `OSC 99`, `OSC 3008`, `OSC 72`, `OSC 1337` `SetUserVar`/`SetMark`/`AddAnnotation`, `CSI # P/Q/R` color stack, and the `OSC 7501` `session=`/`session_b64=` extension hint) and `corvid-daemon` (per-PTY workers and coordinator reducers).
2. **No plugin-side OSC parsing**: Plugins never attach to `client.sock` or `control.sock`, never see raw PTY byte streams, never parse OSC escape sequences, and never receive per-PTY authentication secrets (`OSC7577_TOKEN`).
3. **Normalized plugin consumption**: The daemon projects bounded, secret-free, typed OSC state into `Snapshot` (`TerminalState` and `LayoutNodeState.resume_info`). `corvid-hub` extracts and diffs that projection onto `HubTopic::Terminals` (`ListHubTerminals`), `corvid-extension-host` enforces manifest permissions (`read.terminals`, `read.user_vars`, `read.terminal_process`, `action.restore_session`, `action.register_resume`), and `corvid-plugin-sdk` + `corvid hub` expose typed DTOs to bundled and user plugins.

## 2. Four-Tier OSC Trust Model

Every supported OSC sequence belongs to one of four trust tiers that define what effects it may trigger:

| Tier | Name | Trust Level | Allowed Effects | Forbidden Effects |
|---|---|---|---|---|
| **Tier 0** | Display-Only | Untrusted terminal text | Pane/tab title, hyperlinks, terminal color palette | Side effects, persistence, notifications, control actions |
| **Tier 1** | Observation & Hints | Untrusted metadata | Activity badges, attention alerts, CWD hints, command-boundary anchors, execution-context stack, user vars | Arbitrary command execution, keystroke injection, approvals, host control |
| **Tier 2** | Interactive Host Mediation | Writer-gated local policy | Clipboard write (`OSC 52`), drag-and-drop mediation (`OSC 72`) scoped to the active writer route and client policy | Background/detached host mutation, clipboard read, arbitrary file access |
| **Tier 3** | Token-Authenticated Control | Cryptographically authenticated per-PTY (`OSC7577_TOKEN` + SHA-256 MAC + monotonic `time` + UID/local checks) | Persisting a shell-free resume record (`argv` + `cwd`) for explicit pane/workspace restoration (`OSC 7577`) | Live execution without user/client restore action, keystroke injection, approvals, root/remote persistence |

## 3. Complete Supported OSC Inventory

| OSC | Name / Purpose | Tier | Bounds & Validation | `RIS` (`ESC c`) Behavior | Runtime / Snapshot / Hub Surface |
|---|---|---|---|---|---|
| `OSC 0`, `OSC 2` | Window / pane title | Tier 0 | 4 KiB control string; sanitized with `clean_title` | Cleared | `LayoutNodeState.title`, `HubTerminalRecord.pane_title` |
| `OSC 4`, `10–12`, `104–112` | Color palette & dynamic defaults | Tier 0 | VT engine bounds | Reset to defaults | Rendered frame state only |
| `OSC 21`, `OSC 30001/30101` (+ `CSI [Ps] # P/Q/R`) | Kitty Color Protocol & color stack | Tier 0 | `foreground`, `background`, `cursor`, `0..=255`; batch queries/updates/resets; 10-slot color stack | Stack cleared & colors reset to defaults (preserved on `DECSTR`) | Rendered frame state only (`effective_colors`, `cursor.color`) |
| `OSC 8` | Hyperlinks | Tier 0 | Bounded URI/ID in VT engine | Cleared | Rendered frame / Desktop link clicks |
| `OSC 7` | Working directory (`file://host/path`) | Tier 1 | 4 KiB; host/path validated; cross-checked against OS namespace | Cleared | `TerminalState.reported_directory`, `HubTerminalRecord.reported_directory` |
| `OSC 9;9` | ConEmu / Windows Terminal CWD | Tier 1 | 4 KiB; absolute path validated | Cleared | `TerminalState.reported_directory`, `HubTerminalRecord.reported_directory` |
| `OSC 9;4` | ConEmu progress indicator | Tier 1 | State `0..=4`, progress `0..=100`; fallback when `OSC 7501` inactive | Cleared (restores fallback eligibility) | `TerminalState.program_status`, `HubTerminalRecord.program_status` |
| `OSC 9`, `OSC 777;notify`, `OSC 99` | Terminal notifications | Tier 1 | 4 KiB; sanitized & rate-limited | Cleared | `terminal_notifications.v1`, `TerminalState.last_notification`, `HubTerminalRecord.last_notification` |
| `OSC 133`, `OSC 633` | Shell integration & command boundaries | Tier 1 | Up to 256 anchors on primary screen; `633;P;Cwd` accepted; untrusted `633;E` & arbitrary `633;P` discarded | Cleared | `command_history.v1`, `reported_directory` |
| `OSC 1337;SetUserVar` | Key/value user variables | Tier 1 | Bounded map; base64 value decoded & UTF-8 validated | Cleared | `TerminalState.user_vars`, `HubTerminalRecord.user_vars` (gated by `read.user_vars`); consumed by `corvid.ai-agents` for AI session hints |
| `OSC 3008` | Execution context stack (SSH, container, sudo) | Tier 1 | Bounded context stack in `corvid-vt` | Cleared | `TerminalState.execution_context`, `HubTerminalRecord.execution_context`; suppresses nested-remote `OSC 7577` |
| `OSC 7501` | Program Status Protocol | Tier 1 | 4 KiB; structured `state`, `kind`, `app`, `message`, `session` | Cleared | `TerminalState.program_status`, `HubTerminalRecord.program_status`; consumed by `corvid.ai-agents` for attention synthesis and AI session tracking |
| `OSC 52` | Clipboard write | Tier 2 | Up to 64 KiB decoded UTF-8; write-only (read disabled); active writer route + client policy | Transient | `clipboard_write.v1` interactive stream event |
| `OSC 72` | Kitty drag-and-drop | Tier 2 | Registrations `t=a`/`t=A`; payload up to 16 MiB | Cleared | `kitty_dnd.v1` interactive stream events |
| `OSC 7577` | Program Resume Protocol (rev 0.6) | Tier 3 | 4096 B raw payload; max 64 `argv` items; SHA-256 MAC + ±60 s monotonic `time` + same UID + non-root + non-remote | **Immune** (token & authenticated records survive `RIS`) | `TerminalState.program_resume`, `LayoutNodeState.resume_info`, `HubTerminalRecord.program_resume`, `state.json` `program_resumes` |

## 4. Plugin Surface & Permission Enforcement

Plugins consume normalized OSC state through `HubTopic::Terminals` and `ListHubTerminals` (keyed by `HubTerminalKey { host_id, epoch, pane_id }`):

- **Live and empty resumable panes**: `HubTerminalRecord` covers both live PTYs (`is_live = true`, `terminal_id = Some(...)`) and empty panes retaining persisted resume metadata after daemon restart or OS reboot (`is_live = false`, `terminal_id = None`, populated from `LayoutNodeState.resume_info`).
- **Manifest permission gates** (enforced in `corvid-extension-host`):
  - `read.terminals`: Required for `ListHubTerminals` and `SubscribeHubEvents([HubTopic::Terminals])`.
  - `read.user_vars`: Required *in addition to* `read.terminals` to receive `OSC 1337;SetUserVar` entries. When a plugin holds `read.terminals` without `read.user_vars`, `ExtensionServer` strips `user_vars` from both query responses and replay/live `TerminalUpserted` event batches.
  - `read.terminal_process`: Required *in addition to* `read.terminals` to receive foreground process metadata (`TerminalInfo.process` with `pid`, `executable`, bounded `argv`, and `cwd`). Without `read.terminal_process`, `ExtensionServer` strips `process` from both queries and event batches.
  - `storage.private`: Grants isolated per-plugin private key-value persistence on `ExtensionServer` without exposing filesystem paths outside the host store.
  - `action.restore_session`: Allows a plugin (such as `corvid.ai-agents`) to ask Desktop to invoke `RestoreAgents` for a `(workspace_id, pane_id?, mode)` without ever learning or supplying raw `argv`.
  - `action.register_resume`: Allows a plugin to register or clear a validated, shell-free resume command (`RegisterPaneResume` / `ClearPaneResume`) for a live terminal pane in the current `ServerEpoch`.
- **First-party `corvid.ai-agents` service (`ai.sessions.v1`)**: Subscribes to `HubTopic::Terminals` with `read.terminals` + `read.user_vars` and uses `storage.private` to maintain AI-agent `SavedSession` records (`OSC 7501 session=` and `SetUserVar corvid_session_id` / `agent_session_id` / `corvid_provider_id`) and provider `resume_args` templates completely outside `corvidd`. Exposes `list_resumable_sessions` (combining native `OSC 7577` panes with verified `SavedSession` fallbacks), `list_saved_sessions`, `resolve_pane_resume`, `resolve_resume_spec`, and `forget_saved_session` so UI surfaces can inspect live and post-reboot sessions uniformly.
- **Secret-free projection invariant**: Neither `Snapshot`, `corvid-hub`, nor `corvid-plugin-sdk` ever expose `OSC7577_TOKEN` or raw `OSC 7577` `argv` strings. Only the sanitized `ProgramResumeInfo` summary (`program` executable basename/display token, `cwd`, `reported_unix_secs`, `arg_count`, `osc_7577`, `source_plugin_id`) crosses IPC boundaries.

## 5. OSC 7577 (Program Resume Protocol, rev 0.6) Contract

Corvid implements the Program Resume Protocol (`OSC 7577`, rev 0.6) natively across `corvid-vt`, `corvid-daemon`, `corvid-protocol`, `corvid-hub`, `corvid-tui`, and `corvid-desktop` (advertised via `program_resume.v1`).

### 5.1 Per-PTY Token Issuance & Isolation

- On PTY creation inside `corvid-daemon`, the terminal host generates a fresh 256-bit CSPRNG secret encoded as 43-character URL-safe base64 without padding and injects it into that child PTY as `OSC7577_TOKEN`, while registering the same secret on its `TerminalScreen`.
- **Root exclusion**: On Unix, when `geteuid() == 0`, no token is issued and any inherited `OSC7577_TOKEN` is removed.
- **Environment scrubbing**: `OSC7577_TOKEN` is explicitly removed from Direct Mode sessions (`DirectLocal`, `DirectSsh`, `DirectWsl`), daemon shell/helper environment probes (`helper_environment`, `merge_agent_environment`), and sandboxed plugin processes (`env_clear()`).
- **Planned upgrade handoff**: During Unix `live_migrate.v1` daemon upgrades, the per-PTY token and active `OSC 7577` parser state (`records`, per-PID monotonic `last_times`) transfer privately over the local `TerminalHandoffWire` channel so running programs remain authenticated without re-spawning. The token is never written to `state.json`, snapshots, Hub messages, or routine logs.

### 5.2 Parsing & Cryptographic Verification (`corvid-vt`)

- Framed with a bounded 4096-byte `OscFramer`; payloads exceeding 4096 bytes are discarded silently without clearing existing records.
- Parses colon-separated `key=value` pairs after `7577;` (`pid`, `time`, `argv`, `cwd`, `clear`, `need`, `mac`). Unknown keys are ignored for forward compatibility (unless demanded via `need=`); duplicate keys, malformed standard base64 (optional `=` padding permitted), invalid UTF-8, or ASCII control characters in decoded values are rejected. `argv` is comma-separated base64 per argument, capped at 64 entries and non-empty when not clearing; `cwd` must be a valid POSIX or Windows absolute path.
- **Verification order**:
  1. Constant-time verification of `mac == hex(SHA-256(head + ":" + token))` (where `head` is the raw payload up to the final `:mac=...` separator). Missing token or MAC mismatch returns `Ignored` with zero state mutation.
  2. Clock & replay verification: `time` must be within ±60 seconds of current Unix time and strictly non-decreasing (`>=` previous accepted `time` for that `pid`). Failure emits `Rejected(pid)`, clearing only that PID's active record.
- `RIS` (`ESC c`) resets display/status/notification state without clearing the `OSC7577_TOKEN` or active `OSC 7577` records.

### 5.3 Ownership, Precedence, and `clear=1` Semantics (`corvid-daemon`)

- **Nested remote suppression**: If `OSC 3008` indicates the PTY is inside a remote context (e.g., `ssh`, `container`), `OSC 7577` reports are ignored so remote commands are never persisted for local host execution.
- **UID & process-tree ownership**: On Unix, `inspect_program_owner(pid)` verifies the emitting PID's UID matches the daemon's UID. When multiple PIDs report in one PTY, the daemon prefers the highest valid process-tree ancestor (or most recent report when unrelated). If `cwd` is omitted in the OSC report, the daemon falls back to OS process `cwd` inspection.
- **Liveness sweep & clean exit**: A 1-second sweep checks owner PID liveness with a 2-second grace window so exec/wrapper handoffs do not drop valid records. A clean PTY exit (`ExitStatus::success()`) clears persisted `OSC 7577` state for that pane; an unplanned daemon crash or OS reboot leaves `state.json` intact for recovery.
- **Priority & `clear=1` synchronization with plugins**:
  - Native daemon recovery (`corvidd` `state.json`, startup auto-restore, and `RestoreAgents`) supports both plugin-registered resume records (`RegisterPaneResume` / `plugin_resumes[pane]`) and authenticated `OSC 7577` (`program_resumes[pane]`). When both exist for the same pane, **plugin-registered resume records take precedence**, with `OSC 7577` serving as the automatic fallback when no plugin record is registered or after `ClearPaneResume` / `owner_pid` exit.
  - Clean PTY exit (`ExitStatus::success()`), pane removal, or a live `OSC 7577` `clear=1` transition clears both `program_resumes[pane]` and `plugin_resumes[pane]` (and `corvid.ai-agents` clears the plugin-side `SavedSession` for that pane as well). If `RegisterPaneResume` provides `owner_pid`, `corvidd` also sweeps and clears the plugin record after the 2-second grace window once that process exits.
  - Legacy `state.json` files carrying a pre-migration `resumes` field load cleanly and ignore it.
  - Inside `corvid.ai-agents`, authenticated `OSC 7577` (`program_resume.osc_7577 = true`) takes precedence over plugin-tracked `SavedSession` metadata in `list_resumable_sessions` and `resolve_pane_resume`.

### 5.4 Persistence & Shell-Free Restoration

- Persisted in `state.json` under the backward-compatible schema v5 `program_resumes` and `plugin_resumes` maps (`argv`, `cwd`, `cwd_required`, `owner_uid`, `reported_unix_secs`, plus `plugin_id` on `plugin_resumes`), alongside `auto_restore_guards` for crash-loop protection.
- **Daemon startup auto-restore**: On unplanned daemon restart or OS reboot (whenever panes are empty after `handoff::recover`), `corvidd` automatically attempts to restore eligible empty panes holding a valid effective resume record (`plugin_resumes` > `program_resumes`) in bounded concurrent batches (4 at a time):
  - **Policy control**: `CORVID_AUTO_RESTORE` accepts `osc7577` (default; `all`, `1`, `true`, `on` are accepted as backward-compatible aliases) or `off`; `corvid daemon --no-auto-restore` / `corvidd --no-auto-restore` disables startup auto-restore while keeping client on-demand recovery active.
  - **Crash-loop circuit breaker**: Before spawning any child process, the daemon flushes `auto_restore_guards` (`last_attempt_unix_secs`, `consecutive_attempts`) to `state.json`. If a pane is auto-restored more than 2 times within 60 seconds, automatic launch pauses with `AutoRestorePaused` until fresh session metadata arrives or the user triggers an explicit Retry (`corvid restore --retry` or Desktop **Retry**).
- Restored via startup auto-restore or the existing interactive restore protocol (`RestoreAgents` / `attach.recovery.v1`), `corvid restore`, Desktop empty-pane restore buttons, or plugin `action.restore_session`:
  - Rejects mismatched `owner_uid` or root execution.
  - Enforces `cwd_required` (`need=cwd`): if the saved directory no longer exists, restoration fails cleanly with `ResumeDirectoryUnavailable` instead of falling back to another directory.
  - Executes `argv[0]` directly with `argv[1..]` **without invoking a shell** (`/bin/sh -c` is never used). Bare command names resolve via the user's probed shell `PATH` (`Launch.use_shell_env`) so arguments containing shell metacharacters are always passed literally.
