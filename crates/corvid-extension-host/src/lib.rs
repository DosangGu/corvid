pub mod discovery;
pub mod host;
pub mod manifest;
pub mod permissions;

pub use discovery::{DiscoveredPlugin, default_plugin_dirs, discover_in_dirs};
pub use host::{CommandEntryState, ExtensionRegistry, SettingsEntryState, ToolbarItemState};
pub use manifest::{
    CommandContribution, MAX_MANIFEST_BYTES, MAX_PLUGINS, PluginContributions, PluginEntrypoint,
    PluginKind, PluginManifest, PluginTrust, SCHEMA_VERSION, SettingsContribution,
    ToolbarContribution,
};
pub use permissions::PluginPermission;
