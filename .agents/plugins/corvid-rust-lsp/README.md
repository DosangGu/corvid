# Corvid Rust LSP Plugin

Provides an on-demand `rust-analyzer` MCP bridge (`mcpls`) for AI coding agents working in the Corvid workspace.

## Prerequisites

1. Install the `rust-analyzer` component for the toolchain pinned in `rust-toolchain.toml` (check `rust-toolchain.toml` for the exact channel):

   ```sh
   rustup component add rust-analyzer
   ```

2. Install `mcpls` (`v0.11.0` or later) and ensure it is available on `PATH`:
   - Prebuilt release binaries: <https://github.com/bug-ops/mcpls/releases>
   - Or build from source with Cargo:

     ```sh
     cargo install mcpls
     ```

## Configuration and Lifecycle

- All agent integrations share the root [`mcpls.toml`](../../../mcpls.toml) configuration:
  - Antigravity: `.agents/plugins/corvid-rust-lsp/mcp_config.json`
  - Claude Code / generic MCP clients: `.mcp.json`
  - Codex CLI (when the repository is trusted): `.codex/config.toml`
- `mcpls.toml` sets `start = "on_demand"` and `idle_stop_seconds = 600` (10 minutes), so `rust-analyzer` starts only when an LSP tool is called and stops automatically after idle periods.

## Verification

Run `doctor` from the repository root to verify that `mcpls` parses `mcpls.toml` and initializes `rust-analyzer`:

```sh
mcpls --config mcpls.toml doctor
```
