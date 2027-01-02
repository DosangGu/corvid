# Plugin Workspace, Distribution, and Release Decoupling

> Status: **Implemented (Phases 1–4)** (tracked in [#1131](https://github.com/DosangGu/corvid/issues/1131)).
> See [Plugin Access Architecture](plugins.md) for the security and capability model, [Plugin Panes (`ui.pane`)](plugin-panes.md) for offscreen pane compositing, [Plugins & SDK Guide](../guides/plugins.md) for manifest syntax and `corvid-plugin-sdk`, and [Release Distribution, Installation, and Updates](../guides/release-and-install.md) for core release mechanics.
> Concrete catalog, extraction, and install-state rules live in code docstrings:
> [`registry/catalog.rs`](../../crates/corvid-extension-host/src/registry/catalog.rs),
> [`registry/installer.rs`](../../crates/corvid-extension-host/src/registry/installer.rs), and
> [`registry/state.rs`](../../crates/corvid-extension-host/src/registry/state.rs).

First-party Corvid plugins (`corvid.ai-agents`, `corvid.agent-deck`, `corvid.code-guide`, `corvid.code-reader`, plus external-host `plugins/stream-deck`) are decoupled from the core application's Cargo workspace, release bundles, and CI pipelines while remaining in the single `DosangGu/corvid` repository on `main`.

## 1. Separate `plugins/` Cargo Workspace

```text
Cargo.toml                  # exclude = ["plugins", "tools/ghostty-bindgen"]
Cargo.lock                  # Core crates only (Apache-2.0 + corvid-plugin-sdk)
deny.toml                   # Core advisories/licenses
crates/                     # Core CLI, daemon, Desktop, ExtensionHost, WASM host, SDK

plugins/
 ├── Cargo.toml             # Independent Cargo workspace for first-party plugins
 ├── Cargo.lock             # Plugin-only dependency graph (tree-sitter, etc.)
 ├── deny.toml              # Plugin license/advisory policy (GPL-3.0-or-later)
 ├── ai-agents/             # Independent SemVer (Cargo.toml + plugin.json)
 ├── agent-deck/            # Independent SemVer (Cargo.toml + plugin.json)
 ├── code-guide/            # Independent SemVer (Cargo.toml + plugin.json)
 ├── code-reader/           # Independent SemVer (Cargo.toml + plugin.json)
 └── stream-deck/           # External Stream Deck / OpenDeck host (stream-deck-v*)
```

- **Independent SemVer**: Each plugin owns its own version in both `Cargo.toml` and `plugin.json` (`stream-deck` uses its bundle manifest).
- **Published SDK dependency by default**: Committed `plugins/*/Cargo.toml` manifests depend on published `crates.io` versions of `corvid-plugin-sdk`. For local co-development against unreleased SDK changes, override via Cargo config without editing committed manifests:

  ```bash
  cargo test --manifest-path plugins/Cargo.toml \
    --config 'patch.crates-io.corvid-plugin-sdk.path="../crates/corvid-plugin-sdk"'
  ```

- **Uniform capability model**: All plugins—first-party or third-party—run under the same user-plugin discovery layout, `FailClosed` sandbox fallback, enable/disable/uninstall, and upgrade semantics without a privileged bundled tier.

## 2. Open Third-Party Installation and Security Boundary

Plugins install from two open sources handled by [`registry/catalog.rs`](../../crates/corvid-extension-host/src/registry/catalog.rs) and [`registry/installer.rs`](../../crates/corvid-extension-host/src/registry/installer.rs):

1. **Direct GitHub repository URL** (`owner/repo` or `https://github.com/<owner>/<repo>`).
2. **Registry catalog URL (`registry.json`)**: Official `https://dosanggu.github.io/corvid/registry.json` by default (overridable via `CORVID_PLUGIN_REGISTRY_URL`), plus optional user-configured extra registry URLs persisted in `state.json`.

Security invariants:

- Install prompts disclose source URL/repo, archive SHA-256 digest, requested permissions, and origin label (`First-party` vs `External`).
- Updates that request newly added permissions require explicit re-approval before activation.
- Archive extraction enforces byte/file limits and sanitizes Unix file modes (preserving executable bits while stripping setuid/setgid/sticky bits and ensuring owner `rw`).
- Core protocol exclusions (`no pty.write`, `no agent.approve`, `no raw PTY bytes`, `no direct daemon sockets`) remain enforced for every plugin.

## 3. Decoupled Release Lifecycle and Zero-Branch `registry.json`

- **Corvid plugin releases (`plugin-<slug>-v<semver>`)**: Published via `.github/workflows/plugin-release.yml` as immutable draft-then-publish releases with **`--latest=false`** (so `releases/latest` always resolves to core Corvid). Compatible multi-version metadata is merged atomically and deployed to GitHub Pages (`https://dosanggu.github.io/corvid/registry.json`) via `actions/deploy-pages` without a `gh-pages` branch.
- **`registry.json` schema v2**: Stores per-plugin `releases[]` entries with `min_corvid_version`/`max_corvid_version`, `provides`/`requires` dependency metadata, and per-target SHA-256 checksums. Schema v1 remains accepted for backward compatibility.
- **Stream Deck releases (`stream-deck-v<semver>`)**: Hosted by Elgato Stream Deck / OpenDeck rather than `ExtensionServer`, so `.github/workflows/stream-deck-release.yml` builds and publishes `.streamDeckPlugin` archives separately outside `registry.json`. See [`plugins/stream-deck/README.md`](../../plugins/stream-deck/README.md).

## 4. Unbundled Packaging, Remote Sync, and Decoupled CI

- **Core archives**: Ship only core binaries (`corvid`, `corvidd`, `corvid-desktop`, launchers, and remote `corvidd` runtimes).
- **Registry-backed remote SSH/WSL sync**: Desktop fetches and SHA-256-verifies matching target archives locally, caches them, and streams them over stdin to `corvid plugin install-stdin --sha256 <hex> --id <id> --json` so remote hosts require no outbound internet access.
- **Decoupled CI**: `.github/workflows/checks-plugins.yml` validates `plugins/Cargo.toml` (`fmt`, `clippy`, Linux `cargo doc -D warnings`, `test`, release script tests, `cargo-deny`) independently of core `checks-release.yml` / `native.yml` / `package.yml`.

## 5. Optional Future Step — Separate Repository

Because `plugins/` already has its own `Cargo.toml`, `Cargo.lock`, `deny.toml`, CI workflow, and published `crates.io` SDK dependency, moving it into a dedicated repository later requires only relocating the directory and updating the default official `registry.json` URL.
