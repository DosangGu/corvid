# `corvid-plugin-sdk`

Out-of-process plugin SDK for [Corvid](https://github.com/DosangGu/corvid), providing both synchronous and runtime-agnostic async APIs for building Corvid plugins in Rust.

## Overview

- **`HostClient`**: Connects to the Corvid ExtensionHost (`CORVID_EXTENSION_RUNTIME_DIR` + `CORVID_PLUGIN_AUTH_TOKEN` via `HostClient::connect_from_env`), registers dynamic Command Palette entries, launches validated panes, manages isolated plugin storage, emits native notifications, and receives host lifecycle/action/service-bus events.
- **`HubClient`**: Connects to the local Corvid Hub (`HubClient::connect_default` or `HubClient::connect`) to query multi-host terminal metadata, subscribe to live diffs, invoke safe focus actions, and call/subscribe to allowlisted `hub.services.v1` services.
- **`PaneSurface`**: Framework-neutral offscreen `ui.pane` API backed by double-buffered RAM shared memory (`BGRA8`) for embedding plugin-rendered UIs directly inside Corvid Desktop panes.
- **WebAssembly Support (`feature = "wasm"`)**: `WasmHostClient` and `PluginGuest` expose the Corvid plugin ABI for `wasm32-unknown-unknown` guests hosted by `corvid-wasm-host`.
- **Sync and Async Support**: Exposes blocking methods alongside `*_async` variants backed by an internal I/O worker and `async-channel`, compatible with `tokio`, `compio`, `smol`, and `gpui`.

See the [Corvid Plugins & `corvid-plugin-sdk` guide](https://github.com/DosangGu/corvid/blob/main/docs/guides/plugins.md) for manifest fields, permissions, sandbox profiles, and packaging details.

## License and Philosophy

`corvid-plugin-sdk` is licensed under the [GNU General Public License v3.0 or later (`GPL-3.0-or-later`)](https://github.com/DosangGu/corvid/blob/main/LICENSE-GPL-3.0).

Corvid's plugin philosophy is that **users must be able to inspect how the plugins running on their machine work**. Under GPLv3, plugins that link `corvid-plugin-sdk` and are distributed to users must make their corresponding source code available under GPLv3-compatible terms. Permissive GPLv3-compatible open-source licenses (such as `MIT` and `Apache-2.0`) are compatible when distributing source; closed-source plugin binaries are not permitted.

Corvid's core crates and binaries remain licensed under `Apache-2.0`.
