pub mod discovery;
pub mod host;
pub mod manifest;
pub mod permissions;
pub mod server;
pub mod supervisor;
pub mod surface;

pub use discovery::{DiscoveredPlugin, default_plugin_dirs, discover_in_dirs};
pub use host::{CommandEntryState, ExtensionRegistry, SettingsEntryState, ToolbarItemState};
pub use manifest::{
    CommandContribution, MAX_MANIFEST_BYTES, MAX_PLUGINS, PluginContributions, PluginEntrypoint,
    PluginKind, PluginManifest, PluginTrust, SCHEMA_VERSION, SettingsContribution,
    ToolbarContribution,
};
pub use permissions::PluginPermission;
pub use server::{
    ExtensionClientStream, ExtensionHostEvent, ExtensionServer, ExtensionServerHandle,
    ExtensionServerStream, connect_extension,
};
pub use supervisor::{
    ENV_EXTENSION_RUNTIME_DIR, ENV_HUB_RUNTIME_DIR, ENV_PLUGIN_ID, ENV_PLUGIN_VERSION,
    PluginSupervisor,
};
pub use surface::{
    AGENT_DECK_OPEN_ACTION, AGENT_DECK_PLUGIN_ID, AGENT_DECK_TOOLBAR_ITEM_ID,
    ExtensionHostSettings, FocusRequest, PluginSurfaceJob, builtin_agent_deck_manifest,
};
