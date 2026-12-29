# Plugin Workspace, Distribution, and Release Decoupling

> Status: **Implemented (Phases 1–4)** (tracked in [#1131](https://github.com/DosangGu/corvid/issues/1131)).
> Post-merge operational step: trigger `.github/workflows/plugin-release.yml` (`workflow_dispatch`, `plugins=all`) to publish the initial `plugin-<slug>-v<ver>` releases and deploy `registry.json` via GitHub Pages.
> See [Plugin Access Architecture and Multi-Host Routing](plugins.md) for the security and capability model, [Plugin Panes (`ui.pane`)](plugin-panes.md) for offscreen pane compositing, [Plugins & SDK Guide](../guides/plugins.md) for manifest syntax and `corvid-plugin-sdk`, and [Release Distribution, Installation, and Updates](../guides/release-and-install.md) for core release mechanics.

This document defines the target architecture and phased roadmap for decoupling Corvid's first-party plugins (`corvid.ai-agents`, `corvid.agent-deck`, `corvid.code-guide`, and `corvid.code-reader`) from the core Corvid application's Cargo workspace, release bundles, and CI pipelines—while keeping source development inside the single `DosangGu/corvid` repository on `main` and preserving a clean future path to splitting plugins into a separate repository.

Sections explicitly distinguish **Implemented Baseline** from **Proposed / Target Architecture**.

## 1. Current State and Remaining Couplings (Implemented Baseline)

Significant plugin distribution and capability foundations are already **Implemented**:

- **Uniform capability model (`#1128`, `v0.24.5`)**: `PluginTrust` no longer gates capabilities such as `contributions.companion_panes` or remote daemon UI/pane rejection; structural permissions are automatically inferred from `kind`, `provides`, `requires`, and `contributions`, and `plugin.json` manifests no longer declare `"trust": "bundled"`.
- **Installer & hot reload (`corvid-extension-host`)**: SHA-256 verification, bounded `.tar.gz`/`.zip` extraction, `corvid plugin` CLI (`list`, `install`, `install-stdin`, `enable`, `disable`, `remove`), Desktop `Corvid Plugins` management window, and `PluginSupervisor` hot reload are implemented.
- **Remote streaming**: Desktop can stream verified plugin archives over SSH/WSL stdin to `corvid plugin install-stdin --sha256 <hex>` so remote hosts do not require outbound internet access.

The following couplings still bind first-party plugins to the core release cycle:

1. **Cargo workspace & version lockstep**: Root `Cargo.toml` includes all four plugins with `version.workspace = true`, and `deploy/release.py` enforces exact `={version}` lockstep across workspace path crates and `v*` tags. Fifteen crates (`tree-sitter`, 12 language grammars, `cosmic-text`, `taffy`, `tiny-skia`) are used exclusively by `plugins/code-reader` yet live in the root `Cargo.lock`, and root `deny.toml` carries GPL-3.0 exceptions for all four plugins.
2. **Internal crate imports & bundled CLI**: Plugins still import internal core crates (`corvid-core`, `corvid-protocol`, `corvid-async`, `corvid-client`) alongside `corvid-plugin-sdk`, and `plugins/code-guide` produces a standalone `corvid-guide` CLI binary copied into top-level release archives alongside `corvid mcp`.
3. **App & remote bundling**: `deploy/package.py`, `deploy/macos_package.py`, `deploy/windows/CorvidSetup.iss`, `.github/workflows/native.yml`, and `.github/workflows/package.yml` build and bundle all four plugins—plus five target architectures of remote `ai-agents` and `code-guide` archives under `daemon/<target>/plugins/`—into every core release.
4. **Catalog & trust restrictions**: `crates/corvid-extension-host/src/registry/catalog.rs` assumes one plugin per repository (`/releases/latest`), currently restricts installs and registries to `DosangGu/*`, and `PluginStoreState` (`state.json`) does not persist install sources for plugin updates.
5. **Coupled CI**: Core `checks-release.yml`, `native.yml`, and `package.yml` trigger on `plugins/**` and run `agent-deck` UI suites on core PRs and releases.

## 2. Repository and Cargo Workspace Architecture (Proposed)

### 2.1 Single Repository, Single `main` Branch

First-party plugins remain under `plugins/` in `DosangGu/corvid` with **no dedicated release or registry branches** (`main` remains the single default branch). Because `plugins/` becomes a self-contained Cargo workspace backed by published SDK releases and a URL-addressed catalog, moving `plugins/` into a dedicated repository (for example `DosangGu/corvid-plugins`) later requires no breaking changes to Corvid clients or plugin consumers.

### 2.2 Separate `plugins/Cargo.toml` Workspace

```text
Cargo.toml                  # exclude = ["plugins", "tools/ghostty-bindgen"]
Cargo.lock                  # Core crates only (Apache-2.0 + corvid-plugin-sdk)
deny.toml                   # Core advisories/licenses (no plugin GPL exceptions)
crates/                     # Core CLI, daemon, Desktop, ExtensionHost, SDK

plugins/
 ├── Cargo.toml             # Independent Cargo workspace for first-party plugins
 ├── Cargo.lock             # Plugin-only dependency graph (tree-sitter, etc.)
 ├── deny.toml              # Plugin license/advisory policy (GPL-3.0-or-later)
 ├── ai-agents/             # Independent SemVer (Cargo.toml + plugin.json)
 ├── agent-deck/            # Independent SemVer (Cargo.toml + plugin.json)
 ├── code-guide/            # Independent SemVer (Cargo.toml + plugin.json)
 └── code-reader/           # Independent SemVer (Cargo.toml + plugin.json)
```

Key rules for the separated workspace:

- **Independent SemVer**: Each plugin owns its own version in both `plugins/<name>/Cargo.toml` and `plugins/<name>/plugin.json`, decoupled from core `Cargo.toml`.
- **Published SDK dependency by default**: Committed `plugins/*/Cargo.toml` manifests depend on published `crates.io` versions of `corvid-plugin-sdk` (and `corvid-extension-host` in `dev-dependencies`, or a `corvid-plugin-sdk` test-harness feature). This guarantees that unreleased SDK changes on `main` never contaminate an independent plugin release cut from `main`.
- **Local co-development override**: When developing a core SDK change alongside a plugin locally, override the published crate on the command line without editing committed manifests:

  ```bash
  cargo test --manifest-path plugins/Cargo.toml \
    --config 'patch.crates-io.corvid-plugin-sdk.path="../crates/corvid-plugin-sdk"'
  ```

- **Strict SDK boundary**: Remove direct plugin dependencies on `corvid-core`, `corvid-protocol`, `corvid-client`, and `corvid-async`. Any genuinely shared helper needed by plugins (for example title sanitization or protocol types) is exposed cleanly through `corvid-plugin-sdk` or owned directly by the plugin.
- **Retire `corvid-guide` CLI**: Remove the standalone `corvid-guide` binary from `plugins/code-guide` and consolidate MCP/CLI usage on core `corvid mcp`, eliminating `code-guide`'s dependency on `corvid-client` and top-level PATH bundling.
- **Inter-plugin service DTOs**: Avoid creating extra intermediate `*-protocol` crates unless a concrete need arises. Either let consumer plugins (`agent-deck`, `code-reader`) own their deserialized wire DTOs with `#[serde(default)]` and JSON roundtrip compatibility tests (full compile-time independence), or keep direct workspace path dependencies on the lightweight provider crates (`ai-agents`, `code-guide`) while preserving additive-only JSON contracts for cross-version runtime compatibility (`ai.agents.v1`, `code.guide.v1`).
- **Production-parity local development**: Develop and test local plugins using the same user-plugin directory layout (`CORVID_PLUGINS_DIR`) used in production rather than relying on bundled `<workspace>/target/debug` sibling discovery.

## 3. Open Ecosystem, Uniform Trust, and Third-Party Registration (Proposed)

### 3.1 Uniform Capability and Sandbox Model (No Central Gatekeeping)

Once all four first-party plugins are unbundled, every installed plugin—first-party or third-party—lives in the user plugins directory under the exact same runtime rules:

- **No privileged first-party tier**: Capabilities (including `contributions.companion_panes`, `ui.pane`, `ui.surface`, `service.provide`, and workspace-sandboxed RPCs) never require repository-owner approval or cryptographic signing. Any developer can build plugins with the same capabilities as `corvid.code-guide` + `corvid.code-reader`.
- **Uniform `FailClosed` sandboxing and lifecycle**: All installed plugins run under `SandboxFallback::FailClosed` and support enable, disable, uninstall, and independent upgrade without `Bundled` lock-in.

### 3.2 User-Owned Third-Party Installation and Security Boundary

Remove the temporary `DosangGu/*`-only restriction in `catalog.rs` and support two open installation sources:

1. **Direct GitHub repository URL** (`owner/repo` or `https://github.com/<owner>/<repo>`): Fetches the repository's release archive and `SHA256SUMS` (or per-asset `.sha256`), inspects `plugin.json`, and installs after user approval.
2. **Registry catalog URL (`registry.json`)**: Corvid ships with the official `DosangGu/corvid` catalog URL configured by default, and users may register additional third-party or team `registry.json` URLs.

Corvid explicitly places third-party plugin trust and security decisions with the user while preserving core defense-in-depth invariants:

- **Install disclosure & consent**: Before installing from any source, Desktop and CLI display the source URL/repository, archive SHA-256 digest, requested permissions, an origin label (`First-party` vs `External`), and an explicit disclaimer that third-party plugins are not audited or warranted by Corvid.
- **Permission-escalation re-approval on update**: Updating a plugin whose new `plugin.json` requests permissions not previously granted requires explicit re-approval before activation.
- **Preserved core invariants**: OS `FailClosed` sandboxing, per-plugin host/workspace `grants` scoping, bounded archive extraction, and protocol-level exclusions (`no pty.write`, `no agent.approve`, `no raw PTY bytes`, `no direct daemon sockets`) remain enforced for every plugin.

### 3.3 Persisted Install Sources (`state.json`)

Extend `PluginStoreState` (`crates/corvid-extension-host/src/registry/state.rs`) to persist:

- Per-plugin install source metadata (`registry` URL + `plugin_id`, or `github_repo` slug + last installed tag, or manual/local), plus previously approved permission sets for upgrade-diff checks.
- Optional user-configured extra registry URLs.

This allows `corvid plugin update [--all]` and the Desktop `Plugins` window to check and apply updates uniformly across both catalog-installed and direct-repo plugins.

## 4. Decoupled Release Lifecycle and Zero-Branch Catalog (Proposed)

### 4.1 Hyphenated Release Tags and Flexible Triggers

- **Tag naming**: Use hyphenated tags `plugin-<slug>-v<semver>` (for example `plugin-ai-agents-v0.1.0`, `plugin-agent-deck-v0.1.0`, `plugin-code-guide-v0.1.0`, `plugin-code-reader-v0.1.0`).
  - Matches existing non-core tag conventions (`crates-io-v*`).
  - Avoids `/` path-splitting and `%2F` URL-encoding issues in GitHub REST API endpoints and download URLs, and remains compatible with `valid_release_tag` in `catalog.rs`.
  - Automatically ignored by `deploy/release.py`'s `published_stable_versions()` (which scans only `v*` core tags).
- **`--latest=false` invariant**: Every plugin release MUST be created/edited with `--latest=false` so `GET /repos/DosangGu/corvid/releases/latest` always resolves to the latest stable core Corvid release (`corvid-update`, `deploy/install.sh`, `deploy/install.ps1`).
- **Flexible release modes** (`.github/workflows/plugin-release.yml`):
  - **Single plugin**: Pushing a `plugin-<slug>-v<semver>` tag builds and publishes only that plugin.
  - **Coordinated batch**: Triggering `workflow_dispatch` with a plugin list (for example `code-guide,code-reader` or `all`) builds selected plugins in parallel, creates their respective tags/releases, and updates the catalog once atomically after all releases succeed.

### 4.2 Zero-Branch `registry.json` Hosting (GitHub Pages Workflow)

To avoid maintaining an extra `gh-pages` branch, pushing automated bot commits to `main`, or conflicting with GitHub **Immutable Releases** (which forbid mutating assets on published releases), the official multi-version `registry.json` is deployed via GitHub Actions Pages (`actions/deploy-pages`):

```text
https://dosanggu.github.io/corvid/registry.json
```

- **Compatible with Immutable Releases**: Individual plugin releases (`plugin-<slug>-v<ver>`) are created as drafts, populated with all target archives and `SHA256SUMS`, and published with `--draft=false --latest=false`. `registry.json` is updated separately in the `deploy-registry` job without mutating any published GitHub Release.
- **No GitHub API rate-limit pressure**: Both `registry.json` and per-target plugin archives are fetched over HTTPS CDN URLs rather than unauthenticated `api.github.com` calls (60 requests/hour per IP).
- **Serialized atomic updates**: The `deploy-registry` job uses a dedicated `concurrency` group (`plugin-registry-pages`, `cancel-in-progress: false`) to fetch the current `registry.json`, merge the newly published release entries, validate the JSON schema, and deploy atomically via `actions/deploy-pages`.

### 4.3 Multi-Version `registry.json` Schema (v2)

Because core Corvid and plugins release independently, users on an older Corvid release must still be able to install the latest plugin version compatible with their core version. `registry.json` (schema version 2) therefore stores compatible release entries per plugin along with dependency and preset metadata:

```json
{
  "schema_version": 2,
  "plugins": [
    {
      "id": "corvid.code-reader",
      "name": "Code Reader",
      "description": "Offscreen File Viewer and Guided Code Reader plugin for Corvid",
      "publisher": "corvid",
      "homepage": "https://github.com/DosangGu/corvid/tree/main/plugins/code-reader",
      "scope": ["local"],
      "provides": [],
      "requires": ["code.guide.v1"],
      "recommended": true,
      "releases": [
        {
          "version": "0.2.0",
          "tag": "plugin-code-reader-v0.2.0",
          "min_corvid_version": "0.26.0",
          "max_corvid_version": null,
          "permissions": ["read.workspace_files", "read.workspace_git", "read.hosts"],
          "assets": {
            "x86_64-unknown-linux-gnu": {
              "url": "https://github.com/DosangGu/corvid/releases/download/plugin-code-reader-v0.2.0/corvid-code-reader-0.2.0-x86_64-unknown-linux-gnu.tar.gz",
              "sha256": "<64-hex>",
              "size": 12345678
            }
          }
        },
        {
          "version": "0.1.0",
          "tag": "plugin-code-reader-v0.1.0",
          "min_corvid_version": "0.25.0",
          "max_corvid_version": "0.25.99",
          "permissions": ["read.workspace_files", "read.workspace_git", "read.hosts"],
          "assets": {}
        }
      ]
    }
  ]
}
```

Resolution rules:

- **Compatibility selection**: Given the running Corvid version `C` and target triple `T`, pick the highest SemVer entry in `releases[]` where `min_corvid_version <= C` (and `C <= max_corvid_version` when set) and `assets[T]` exists (applying the existing Linux `-musl` → `-gnu` fallback when appropriate).
- **Dependency resolution**: When installing a plugin whose `requires` services are not provided by any installed plugin, resolve matching providers via `provides` in the catalog and offer/install them together (for example `corvid.agent-deck` → `corvid.ai-agents`, `corvid.code-reader` → `corvid.code-guide`).
- **Backward compatibility**: `catalog.rs` continues parsing schema version 1 registries while supporting schema version 2 as the default format.

## 5. Complete Unbundling, Packaging, and Remote SSH/WSL Sync (Proposed)

### 5.1 Core Package Cleanup

Remove all four plugins (`ai-agents`, `agent-deck`, `code-guide`, `code-reader`), `corvid-guide`, and embedded `daemon/<target>/plugins/` archives from:

- `deploy/package.py` (`runtime`, `package` for `tui` and `desktop`)
- `deploy/macos_package.py` (`Corvid.app/Contents/Resources/plugins/` and `Contents/Helpers/Corvid Agent Deck.app`)
- `deploy/windows/CorvidSetup.iss` and `deploy/windows/Package-Corvid.ps1`
- `deploy/macos/package-corvid.sh` and `deploy/linux/package-corvid.sh`

Core release archives contain only core binaries (`corvid`, `corvidd`, `corvid-desktop`, launchers, and remote `corvidd` runtimes).

### 5.2 Archive Extraction Mode Preservation

Update `extract_tar_stream` and `extract_zip_stream` in `crates/corvid-extension-host/src/registry/installer.rs` to preserve regular file executable bits (sanitized to owner/group/other `rwx` without setuid/setgid/sticky bits) rather than only `chmod +x`-ing a single resolved entrypoint. This ensures macOS `.app` bundles (such as `Corvid Agent Deck.app`) and helper binaries inside plugin archives install cleanly into user plugin directories.

### 5.3 Registry-Backed Remote SSH/WSL Sync

Replace bundled `read_remote_plugin_bundles` in `crates/corvid-desktop/src/connection/remote_bootstrap/mod.rs` with registry-backed streaming:

1. Identify locally installed plugins with `PluginScope::Remote` (or plugins explicitly selected for the target remote host in the `Plugins` window).
2. Resolve the matching remote target triple (`x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`, `x86_64-pc-windows-msvc`, `aarch64-pc-windows-msvc`, or `aarch64-apple-darwin`) from the plugin's recorded source (`registry.json` or GitHub repo).
3. Download and verify SHA-256 locally on the Desktop host, cache the verified archive under the local Desktop cache directory, and stream it to the remote host via the existing `corvid plugin install-stdin --sha256 <hex> --id <id> --json` command.

Remote SSH/WSL hosts continue working without outbound internet access while Desktop packages drop five architectures of embedded plugin binaries.

### 5.4 Onboarding and Upgrade Migration UX

- **First-run / empty state**: Desktop `Plugins` window and first-run onboarding offer one-click installation of recommended official plugins (also exposed as `corvid plugin install --recommended`).
- **Existing-user migration**: When upgrading from a bundled Corvid release to the first unbundled release, detect previously active bundled plugin state (for example saved settings/layouts referencing `corvid.ai-agents`, `corvid.agent-deck`, `corvid.code-guide`, or `corvid.code-reader`) and display a non-blocking banner offering one-click reinstallation from the official catalog.

## 6. Decoupled CI and Verification Strategy (Proposed)

- **Core CI (`checks-release.yml`, `native.yml`, `package.yml`)**:
  - Remove `plugins/**` from workflow `paths` allowlists and remove plugin builds, packaged `agent-deck` tests (`deck-window`, `deck-focus`, `deck-ui`, `agent-deck-macos-preview`), and plugin binaries from core staging.
- **Plugin PR CI (`checks-plugins.yml`)**:
  - Triggered on `plugins/**`, `crates/corvid-plugin-sdk/**`, and `.github/workflows/checks-plugins.yml`.
  - Runs `cargo fmt`, `cargo clippy`, `cargo test`, and `cargo deny` against `plugins/Cargo.toml`.
  - **Cross-platform UI efficiency**: Pure CPU offscreen `ui.pane` plugins (`corvid.code-reader` and future `ui.pane` plugins) run full UI/render verification on Linux alongside cross-OS compile and unit checks. OS-native `ui-surface` checks for `corvid.agent-deck` (`windows_tray`, `windows_deck`, macOS Objective-C window/tray checks) run conditionally when `plugins/agent-deck/**` native platform files change and on `agent-deck` releases.
- **Plugin Release CI (`plugin-release.yml`)**:
  - Builds only the target matrix required by each plugin's `scope`:
    - `local` + `remote` background services (`ai-agents`, `code-guide`): Linux x86_64/arm64 `musl`, Windows x86_64/arm64 `msvc`, macOS `aarch64`.
    - `local`-only UI plugins (`agent-deck`, `code-reader`): Linux x86_64/arm64 `gnu`, Windows x86_64/arm64 `msvc`, macOS `aarch64` (including ad-hoc signed `Corvid Agent Deck.app` bundle packaging on macOS).
  - Validates `Cargo.toml` version == `plugin.json` version == tag version, creates an immutable draft release, uploads assets + `SHA256SUMS`, publishes with `--latest=false`, and deploys the updated `registry.json` to GitHub Pages.

## 7. Phased Implementation Roadmap (Tracked in `#1131`)

Each phase is structured as one or more focused, independently verifiable PRs against `main`:

| Phase | Scope & Key Deliverables | Exit Criteria |
|---|---|---|
| **Phase 1 — SDK Boundary & Cleanup** | Retire standalone `corvid-guide` CLI (consolidate on `corvid mcp`); remove direct plugin imports of `corvid-core`, `corvid-protocol`, `corvid-client`, and `corvid-async`; add any missing helpers to `corvid-plugin-sdk`; remove core-to-plugin test back-references (e.g., `remote_bootstrap/tests.rs` `include_bytes!`); preserve archive file modes in `installer.rs`. | All 4 plugins compile cleanly against `corvid-plugin-sdk` without internal core crates; bundling still intact with zero user-facing regression. |
| **Phase 2 — Separate `plugins/Cargo.toml` Workspace** | Add `plugins` to root `Cargo.toml` `exclude`; create `plugins/Cargo.toml`, `plugins/Cargo.lock`, and `plugins/deny.toml`; prune 15 `code-reader`-only crates and plugin GPL exceptions from root `Cargo.toml`/`deny.toml`; move plugins to independent SemVer and published `crates.io` `corvid-plugin-sdk` versions; document `--config patch` co-dev and `CORVID_PLUGINS_DIR` dev layout; remove plugin version lockstep from `deploy/release.py`. | `cargo test --workspace` (core) and `cargo test --manifest-path plugins/Cargo.toml` pass independently; root `Cargo.lock` contains no plugin-only dependencies. |
| **Phase 3 — Multi-Version Catalog, Updater & Open Third-Party Installs** | Implement `registry.json` v2 multi-version compatibility resolution and dependency resolution (`provides`/`requires`); extend `state.json` with install sources and approved permission sets; implement `corvid plugin update` and Desktop update UI with permission-escalation re-prompt; remove `DosangGu/*` install/registry lock with explicit third-party disclaimer and origin badge; add `plugin-release.yml` with draft-then-publish immutable releases and GitHub Pages `registry.json` deployment. | Users can install and update all 4 first-party plugins by `plugin_id` from `https://dosanggu.github.io/corvid/registry.json` and install/update arbitrary third-party GitHub repo or custom registry plugins. |
| **Phase 4 — Complete Unbundling, Remote Sync & CI Split** | Remove all 4 plugins and embedded remote plugin bundles from `deploy/package.py`, `deploy/macos_package.py`, `CorvidSetup.iss`, `native.yml`, and `package.yml`; migrate `sync_remote_plugins` to registry fetch + local cache + `install-stdin`; add recommended-plugin onboarding and bundled-upgrade migration banner; add `checks-plugins.yml` and remove `plugins/**` and `agent-deck` UI jobs from core CI. | Core Desktop/TUI releases ship zero bundled plugins; remote SSH/WSL plugin sync works via local cache + `install-stdin`; core and plugin CI/release cadences operate completely independently. |

### Optional Future Step — Splitting Into a Separate Repository

Once Phases 1–4 are complete, `plugins/` has its own `Cargo.toml`, `Cargo.lock`, `deny.toml`, CI workflows, and published `crates.io` SDK dependency. If release-tab separation or repository ownership ever warrants a separate `DosangGu/corvid-plugins` repository, moving `plugins/` requires only relocating the directory, updating the default official `registry.json` URL in `corvid-extension-host`, and pointing the old `plugin-registry` URL or redirect to the new location.
