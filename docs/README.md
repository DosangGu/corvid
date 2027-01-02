# Corvid Documentation

Welcome to the Corvid documentation. Guides are organized by audience and purpose.

## User & Operator Guides

- [Daemon Guide](guides/daemon.md) — Local Linux/Windows daemon usage, session restoration, systemd setup, and SSH notifications
- [Corvid Desktop Guide](guides/desktop.md) — Linux, Windows, and macOS Desktop setup, SSH connections, native OS notifications, and terminal preferences
- [Corvid Agent Deck](guides/agent-deck.md) — Agents window, layouts, slot queue, and tray/menu-bar status icons
- [Corvid Plugins & SDK](guides/plugins.md) — Out-of-process `plugin.json` manifests, `corvid-plugin-sdk` (sync + runtime-agnostic async), and `corvid hub --json` CLI bridge
- [Terminal OSC Agent Integration](guides/providers.md) — Native terminal OSC observation (`OSC 7501`, `OSC 9;4`, notifications)
- [Release Distribution, Installation, and Updates](guides/release-and-install.md) — Installers, Cargo install, macOS DMG, Windows Setup, updates, and publishing

## Architecture & Specifications

- [Architecture Overview](architecture/overview.md) — Product boundary, locked decisions, state ownership, identity, slots, persistence, and roadmap
- [IPC, Protocol, and Snapshot Consistency](architecture/protocol.md) — Discovery, SSH transport, Public Protocol v1, framing, schema evolution, and atomic barriers
- [Terminal Runtime, Rendering, and Input](architecture/terminal-runtime.md) — PTY/screen pipeline, writer ownership, input protocols, and overload bounds
- [Native OSC Policy & OSC 7577](architecture/osc-policy.md) — Four-tier OSC trust model, native-vs-plugin boundary, `HubTopic::Terminals`, and Program Resume Protocol (`OSC 7577`)
- [Plugin Access Architecture and Multi-Host Routing](architecture/plugins.md) — Two-axis plugin access model, security boundaries, and Desktop multi-host routing
- [Plugin Workspace, Distribution, and Release Decoupling](architecture/plugin-distribution.md) — Separate `plugins/` Cargo workspace, open third-party registration, zero-branch `registry.json` catalog, unbundling, and decoupled CI/release architecture
- [Plugin Panes (`ui.pane`)](architecture/plugin-panes.md) — `PaneContent::Plugin` layout, `plugin_panes.v1` protocol, writer-lease fencing, TUI fallback, and offscreen surface compositing
- [Provider Adapters and Exact Focus](architecture/providers-and-focus.md) — OSC observation contract, provenance boundaries, and Desktop/TUI focus routing

## Contributors & AI Agents

- [Repository Guidelines (`AGENTS.md`)](../AGENTS.md) — Always-on contributor/agent rules (coding style, testing, workflow/PR/TODO rules, architecture/security invariants), workspace map, build/lint commands, and task router
- [Coding and Testing Guidelines](contributing/coding-and-testing.md) — Acceptance Matrix (A1–A32), pointer to `AGENTS.md` style/testing rules, and optional local Rust LSP/MCP tip
- [Workflow, PRs, and TODOs](contributing/workflow-and-prs.md) — `feature/*` and `release/*` branch procedures, external PR security review and prompt-injection defense, TODO-to-issue automation details, and GitHub Release titles
- [Presentation UX](contributing/presentation-ux.md) — Domain compatibility, shared core keybindings, and independent Desktop vs. headless TUI presentation rules
- [Continuous Integration and Validation](contributing/ci-and-validation.md) — PR/release CI coverage, local UI/TTY/SSH reproduction, WSL 2 checks, and flaky CI tracking

## Qualification & Benchmarks

- [Terminal Qualification](qualification/terminal.md) — Phase 0 terminal benchmarks, `libghostty-vt` runtime measurements, and Kitty graphics notes
- [Daemon and Runtime Qualification](qualification/daemon-and-runtime.md) — Compio runtime benchmarks, backpressure/latency measurements, and daemon verification logs
- [Provider Qualification](qualification/providers.md) — Captured provider traces, working-activity qualification, and local reproduction scripts
- [Platform Verification and Qualification](qualification/platforms.md) — Desktop/Agent Deck verification, ARM64/release boundaries, macOS validation, and remaining device qualification

## Where to Place Documentation

Corvid uses a docstring-first, four-tier documentation layout (see [`AGENTS.md`](../AGENTS.md#coding-style-and-testing)):

1. **Code docstrings (`//!`, `///`, Python docstrings, `.proto` comments)**: Primary home for crate/module contracts, invariants, public APIs, capability semantics, error-formatting boundaries, and concrete numeric limits. Apply to both public APIs and private/`pub(crate)` modules and items with non-obvious contracts, without boilerplate on trivial helpers.
2. **Project-scoped `docs/` or `README.md`** (under `crates/<name>/`, `plugins/<name>/`, `deploy/`, or `spikes/<name>/`): Retained for single-crate/plugin READMEs, local packaging/setup guides, and subproject-local design notes (for example [`crates/corvid-plugin-sdk/README.md`](../crates/corvid-plugin-sdk/README.md), [`crates/corvid-ghostty-vt/README.md`](../crates/corvid-ghostty-vt/README.md), and [`plugins/stream-deck/README.md`](../plugins/stream-deck/README.md)). Link broadly relevant local docs from `docs/README.md`, and exclude large or non-package docs/assets from published `crates.io` crates via `Cargo.toml`.
3. **Root `docs/`**: Reserved for product-wide and cross-cutting documentation worth maintaining separately — user guides (`guides/`), multi-crate system architecture and active proposals (`architecture/`), contributor and CI guidelines (`contributing/`), qualification records (`qualification/`), and shared visual assets (`images/`, `screenshots/`). Reference authoritative crates/symbols rather than duplicating code-level contracts.
4. **Inline comments (`//`, `#`)**: Use only when strictly necessary for non-obvious *why* explanations, uppercase `// SAFETY:` justifications on `unsafe` blocks, and tracked `// TODO:` comments.
