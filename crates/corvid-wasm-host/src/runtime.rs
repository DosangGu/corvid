//! Multi-tenant `wasmi` runtime sharing a single `Engine` across plugins.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Result, bail};
use corvid_wasm_abi::control::{MAX_WASM_MODULE_BYTES, WasmHostEvent};
use wasmi::{Config, Engine};

use crate::instance::{RunningInstance, WasmLoadSpec, spawn_instance};

/// Shared WebAssembly runtime managing isolated per-plugin `wasmi::Store` instances.
pub struct WasmHostRuntime {
    engine: Arc<Engine>,
    extension_runtime_dir: PathBuf,
    instances: HashMap<String, RunningInstance>,
    event_tx: async_channel::Sender<WasmHostEvent>,
    event_rx: async_channel::Receiver<WasmHostEvent>,
}

impl WasmHostRuntime {
    pub fn new(extension_runtime_dir: PathBuf) -> Result<Self> {
        let mut config = Config::default();
        config.consume_fuel(true);
        let engine = Arc::new(Engine::new(&config));
        let (event_tx, event_rx) = async_channel::bounded(128);
        Ok(Self {
            engine,
            extension_runtime_dir,
            instances: HashMap::new(),
            event_tx,
            event_rx,
        })
    }

    pub fn events(&self) -> &async_channel::Receiver<WasmHostEvent> {
        &self.event_rx
    }

    pub fn load_plugin(&mut self, spec: WasmLoadSpec) -> Result<()> {
        if spec.wasm_bytes.len() > MAX_WASM_MODULE_BYTES {
            bail!(
                "WASM module for '{}' exceeds {} bytes",
                spec.plugin_id,
                MAX_WASM_MODULE_BYTES
            );
        }
        if self.instances.contains_key(&spec.plugin_id) {
            self.unload_plugin(&spec.plugin_id);
        }
        let plugin_id = spec.plugin_id.clone();
        let instance = spawn_instance(
            Arc::clone(&self.engine),
            self.extension_runtime_dir.clone(),
            spec,
            self.event_tx.clone(),
        )?;
        self.instances.insert(plugin_id, instance);
        Ok(())
    }

    pub fn unload_plugin(&mut self, plugin_id: &str) {
        if let Some(mut instance) = self.instances.remove(plugin_id) {
            instance.request_unload();
            instance.join();
        }
    }

    pub fn shutdown_all(&mut self) {
        let ids: Vec<String> = self.instances.keys().cloned().collect();
        for id in ids {
            self.unload_plugin(&id);
        }
    }
}

impl Drop for WasmHostRuntime {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}
