//! Control-channel protocol types shared between `corvid-extension-host` and
//! `corvid-wasm-host`.
//!
//! Keeping these types in `corvid-wasm-abi` (zero OS or `wasmi` dependencies)
//! lets the supervisor orchestrate the worker process without linking `wasmi`
//! into `corvid-extension-host` or creating a crate cycle.

use serde::{Deserialize, Serialize};

/// Environment variable pointing the worker at its private supervisor control directory.
pub const ENV_WASM_HOST_CONTROL_DIR: &str = "CORVID_WASM_HOST_CONTROL_DIR";
/// Environment variable carrying the per-worker control-channel auth token.
pub const ENV_WASM_HOST_AUTH_TOKEN: &str = "CORVID_WASM_HOST_AUTH_TOKEN";
/// Environment variable pointing the worker at the `ExtensionServer` runtime directory.
pub const ENV_EXTENSION_RUNTIME_DIR: &str = "CORVID_EXTENSION_RUNTIME_DIR";

/// Maximum accepted `.wasm` module size in bytes (16 MiB).
pub const MAX_WASM_MODULE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum serialized JSON control frame size in bytes (24 MiB, accommodates base64 module).
pub const MAX_CONTROL_FRAME_BYTES: usize = 24 * 1024 * 1024;

/// Default linear memory cap per WASM plugin instance (32 MiB).
pub const DEFAULT_MAX_MEMORY_BYTES: usize = 32 * 1024 * 1024;
/// Default table element cap per WASM plugin instance.
pub const DEFAULT_MAX_TABLE_ELEMENTS: usize = 10_000;
/// Default `wasmi` fuel budget refilled before each guest init/event call.
pub const DEFAULT_FUEL_PER_CALL: u64 = 20_000_000;
/// Default cap on simultaneously scheduled timers per plugin instance.
pub const DEFAULT_MAX_PENDING_TIMERS: usize = 32;

/// Resource limits enforced on a single `wasmi` plugin instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WasmInstanceLimits {
    pub max_memory_bytes: usize,
    pub max_table_elements: usize,
    pub fuel_per_call: u64,
    pub max_pending_timers: usize,
}

impl Default for WasmInstanceLimits {
    fn default() -> Self {
        Self {
            max_memory_bytes: DEFAULT_MAX_MEMORY_BYTES,
            max_table_elements: DEFAULT_MAX_TABLE_ELEMENTS,
            fuel_per_call: DEFAULT_FUEL_PER_CALL,
            max_pending_timers: DEFAULT_MAX_PENDING_TIMERS,
        }
    }
}

/// First frame sent by `corvid-wasm-host` after connecting to the supervisor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WasmHostHello {
    pub auth_token: String,
}

/// Command sent from the supervisor to `corvid-wasm-host`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WasmHostCommand {
    LoadPlugin {
        plugin_id: String,
        plugin_version: String,
        #[serde(default)]
        auth_token: Option<String>,
        #[serde(default)]
        requested_permissions: Vec<String>,
        wasm_bytes_b64: String,
        #[serde(default)]
        limits: Option<WasmInstanceLimits>,
    },
    UnloadPlugin {
        plugin_id: String,
    },
    Shutdown,
}

/// Event sent from `corvid-wasm-host` back to the supervisor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WasmHostEvent {
    Ready,
    PluginLoaded {
        plugin_id: String,
    },
    PluginLoadFailed {
        plugin_id: String,
        error: String,
    },
    PluginExited {
        plugin_id: String,
        reason: String,
        clean: bool,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_messages_round_trip_json() {
        let hello = WasmHostHello {
            auth_token: "tok-123".into(),
        };
        let decoded_hello: WasmHostHello =
            serde_json::from_slice(&serde_json::to_vec(&hello).unwrap()).unwrap();
        assert_eq!(decoded_hello, hello);

        let cmd = WasmHostCommand::LoadPlugin {
            plugin_id: "corvid.sample".into(),
            plugin_version: "0.1.0".into(),
            auth_token: Some("abc".into()),
            requested_permissions: vec!["storage.private".into()],
            wasm_bytes_b64: "AGFzbQEAAAA=".into(),
            limits: Some(WasmInstanceLimits::default()),
        };
        let decoded_cmd: WasmHostCommand =
            serde_json::from_slice(&serde_json::to_vec(&cmd).unwrap()).unwrap();
        assert_eq!(decoded_cmd, cmd);

        let ev = WasmHostEvent::PluginExited {
            plugin_id: "corvid.sample".into(),
            reason: "out of fuel".into(),
            clean: false,
        };
        let decoded_ev: WasmHostEvent =
            serde_json::from_slice(&serde_json::to_vec(&ev).unwrap()).unwrap();
        assert_eq!(decoded_ev, ev);
    }
}
