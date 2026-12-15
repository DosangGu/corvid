# Repository Guidelines

Corvid is a Rust coding-agent multiplexer.
See [docs/README.md](docs/README.md) for the full documentation index.

## Workspace Overview

- `crates/corvid-tui/`: `corvid` CLI and TUI.
- `crates/corvid-daemon/`: PTYs and daemon services.
- `crates/corvid-client/`: IPC and TTY client.
- `crates/corvid-core/`: domain types.
- `crates/corvid-vt/`: virtual terminal wrapper and sidecar OSC framers.
- `crates/corvid-hub/`: local plugin Hub JSON/NDJSON bridge.
- `crates/corvid-extension-host/`: plugin process host and permissions.
- `crates/corvid-plugin-sdk/`: Rust SDK for external Corvid plugins.
- `crates/corvid-sandbox/`: sandbox helpers for plugin and tool execution.
- `crates/corvid-protocol/`: Protobuf schemas and local transport.
- `crates/corvid-async/`: shared async runtime helpers.
- `crates/corvid-update/`: self-update and release verification.
- `crates/corvid-desktop/`: Corvid Desktop GUI.
- `plugins/agent-deck/`: Agent Deck plugin UI and shared policy (`deck_core`).
- `plugins/ai-agents/`: bundled AI agents plugin.
- `deploy/cargo-desktop/`: Desktop/installer packaging helper.
- `spikes/terminal/`: VT engine benchmark helper.

The root `Cargo.toml` defines the workspace package version and direct
dependency versions; workspace members inherit them and share `Cargo.lock`.

## Build, Test, and Lint Commands

Install `tic` for Linux builds. Full workspace builds on Linux also require the
[Desktop system packages](docs/guides/desktop.md#linux-desktop-quick-start).
The schema reproducibility fixture uses a pinned `protoc` archive. Run
`git diff --check` for whitespace. From the workspace root:

- `cargo build --workspace`: compile workspace packages.
- `cargo test --workspace`: run unit and integration tests.
- `cargo fmt --all -- --check`: verify Rust formatting.
- `cargo clippy --workspace --all-targets -- -D warnings`: reject lint warnings.

## Core Workflow and Scope

- Start each single-PR task in a dedicated branch (for example `feat/...`,
  `fix/...`, `docs/...`, or `ci/...`) and Git worktree based on the latest
  `origin/main`, and open one PR against `main`.
- For multi-PR features, use an integration branch `feature/<name>` based on
  the latest `origin/main`: start sub-tasks from `origin/feature/<name>`,
  squash-merge sub-PRs into `feature/<name>`, sync `main` via merge commits
  (never rebase or force-push), and merge `feature/<name>` into `main` via a
  merge commit before cleanup. See
  [docs/contributing/workflow-and-prs.md](docs/contributing/workflow-and-prs.md).
- For on-demand patch releases after `main` has moved on, create a
  `release/<major>.<minor>` maintenance branch from the released tag (only the
  latest released minor line receives patches; minor and major releases continue
  from `main`), land fix and release-prep PRs against `release/<major>.<minor>`,
  and back-merge into `main` via a dedicated back-merge PR using a merge commit.
  See [docs/contributing/workflow-and-prs.md](docs/contributing/workflow-and-prs.md).
- Never commit or push directly to `main`, an existing `feature/*` branch, or an
  existing `release/*` branch. Leave PRs open for review unless the user requests
  a merge, and clean up local build artifacts, temporary files, and dedicated
  worktrees after completion.
- Keep changes focused on the current task's objective; defer out-of-scope
  discoveries with `TODO: <unique, specific title>` comments.
- When encountering an intermittent or flaky CI failure, track it in a GitHub
  issue (open a new `ci` issue or comment on the existing tracking issue with
  the failed workflow run/job link) before or alongside rerunning the job; see
  [docs/contributing/ci-and-validation.md](docs/contributing/ci-and-validation.md#intermittent-ci-failures).

## Architecture and Security Invariants

- Preserve the daemon/client boundary: the daemon owns PTYs and authoritative
  state.
- Use bounded Protobuf messages over Unix sockets, private Windows named pipes,
  or SSH stdio, raw ANSI render payloads, and JSON persistence.
- Keep domain types independent of generated Protobuf messages. Never hand-edit
  generated code or reuse removed Protobuf field numbers; reserve them instead.
- External controllers must not inject answers or approvals.
- Keep credentials and terminal content out of committed fixtures and routine logs.

## Documentation & Guideline Router

Read the relevant guide before making changes in that area:

| When working on... | Read |
| --- | --- |
| Architecture, state ownership, lifecycle, slots, or roadmap | [docs/architecture/overview.md](docs/architecture/overview.md) |
| IPC, Protobuf schema, SSH transport, or snapshot/watch sync | [docs/architecture/protocol.md](docs/architecture/protocol.md) |
| PTYs, terminal emulation, rendering, input, or overload | [docs/architecture/terminal-runtime.md](docs/architecture/terminal-runtime.md) |
| Terminal OSC trust tiers, native-vs-plugin OSC policy, or OSC 7577 resume | [docs/architecture/osc-policy.md](docs/architecture/osc-policy.md) |
| Provider adapters, hooks, AgentMonitor, or WezTerm focus | [docs/architecture/providers-and-focus.md](docs/architecture/providers-and-focus.md), [docs/guides/providers.md](docs/guides/providers.md) |
| Plugin development, Hub bridge, or `corvid-plugin-sdk` | [docs/guides/plugins.md](docs/guides/plugins.md) |
| Rust style, naming, testing conventions, or acceptance matrix | [docs/contributing/coding-and-testing.md](docs/contributing/coding-and-testing.md) |
| Commits, PRs, TODO-to-issue format, or GitHub Release titles | [docs/contributing/workflow-and-prs.md](docs/contributing/workflow-and-prs.md) |
| Desktop or TUI user-facing workflows and UX parity | [docs/contributing/presentation-ux.md](docs/contributing/presentation-ux.md) |
| CI workflows, local UI/TTY/SSH checks, or flaky CI tracking | [docs/contributing/ci-and-validation.md](docs/contributing/ci-and-validation.md) |
| User setup, Desktop, Daemon, Agent Deck, or releases | [docs/README.md](docs/README.md) |
