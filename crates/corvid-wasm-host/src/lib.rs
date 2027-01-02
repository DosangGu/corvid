//! Multi-tenant `wasmi` WebAssembly plugin host for Corvid.

mod bridge;
pub mod framing;
mod instance;
mod runtime;

pub use corvid_wasm_abi::control::{
    DEFAULT_FUEL_PER_CALL, DEFAULT_MAX_MEMORY_BYTES, DEFAULT_MAX_PENDING_TIMERS,
    DEFAULT_MAX_TABLE_ELEMENTS, ENV_EXTENSION_RUNTIME_DIR, ENV_WASM_HOST_AUTH_TOKEN,
    ENV_WASM_HOST_CONTROL_DIR, MAX_CONTROL_FRAME_BYTES, MAX_WASM_MODULE_BYTES, WasmHostCommand,
    WasmHostEvent, WasmHostHello, WasmInstanceLimits,
};
pub use instance::WasmLoadSpec;
pub use runtime::WasmHostRuntime;
