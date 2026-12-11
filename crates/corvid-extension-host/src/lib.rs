pub mod builtin;
#[cfg(feature = "installer")]
pub mod catalog;
pub mod discovery;
pub mod env;
#[cfg(feature = "plugin-runtime")]
pub mod host;
#[cfg(feature = "plugin-runtime")]
pub mod http_proxy;
#[cfg(feature = "installer")]
pub mod installer;
pub mod manifest;
pub mod permissions;
#[cfg(feature = "plugin-runtime")]
pub mod server;
pub mod state;
#[cfg(feature = "plugin-runtime")]
pub mod storage;
#[cfg(feature = "plugin-runtime")]
pub mod supervisor;
#[cfg(feature = "host-runtime")]
pub mod surface;

pub use builtin::{
    AGENT_DECK_OPEN_ACTION, AGENT_DECK_PLUGIN_ID, AGENT_DECK_TOOLBAR_ITEM_ID,
    AI_AGENTS_LAUNCH_ACTION, AI_AGENTS_PLUGIN_ID, AI_AGENTS_SERVICE_ID, AI_SESSIONS_SERVICE_ID,
    builtin_agent_deck_manifest, builtin_ai_agents_manifest,
};
#[cfg(feature = "installer")]
pub use catalog::{
    CatalogPluginEntry, DEFAULT_REGISTRY_URL, ENV_REGISTRY_URL, FIRST_PARTY_GITHUB_OWNER,
    GitHubRelease, ParsedGitHubRepo, PreparedPluginPackage, RegistryIndex, ReleaseAsset,
    current_plugin_target, download_and_verify_release, ensure_first_party_github_repo,
    ensure_first_party_registry_url, fetch_github_release, fetch_registry,
    is_first_party_github_owner, parse_github_repo, search_github_plugins, select_release_asset,
    validate_github_repo,
};
#[cfg(feature = "plugin-runtime")]
pub use corvid_sandbox::{SandboxEnforceMode, SandboxStatus};
pub use discovery::{
    DiscoveredPlugin, ENV_PLUGINS_DIR, default_plugin_dirs, discover_in_dirs,
    primary_user_plugins_dir, resolve_entrypoint,
};
pub use env::{
    ENV_EXTENSION_RUNTIME_DIR, ENV_HUB_RUNTIME_DIR, ENV_PLUGIN_AUTH_TOKEN, ENV_PLUGIN_DATA_DIR,
    ENV_PLUGIN_ID, ENV_PLUGIN_VERSION,
};
#[cfg(feature = "plugin-runtime")]
pub use host::{
    ActionOrigin, CommandEntryState, DependencyPlan, ExtensionRegistry, SettingsEntryState,
    ToolbarItemState,
};
#[cfg(feature = "installer")]
pub use installer::{
    ArchiveFormat, MAX_ARCHIVE_FILES, MAX_EXTRACTED_BYTES, MAX_PLUGIN_ARCHIVE_BYTES,
    PluginInventoryRecord, detect_archive_format, enabled_dependents_of, inspect_archive_manifest,
    install_verified_archive, list_installed_plugins, parse_sha256sums, sha256_hex,
    uninstall_plugin, validate_sha256_hex,
};
pub use manifest::{
    CommandContribution, MAX_MANIFEST_BYTES, MAX_PLUGINS, PluginContributions, PluginEntrypoint,
    PluginKind, PluginManifest, PluginScope, PluginTrust, SCHEMA_VERSION, SandboxConfig,
    SandboxProfile, SettingsContribution, ToolbarContribution,
};
pub use permissions::PluginPermission;
#[cfg(feature = "plugin-runtime")]
pub use server::{
    ExtensionClientStream, ExtensionHostEvent, ExtensionHostMediator, ExtensionServer,
    ExtensionServerHandle, ExtensionServerStream, PluginLauncherItemState, PluginLauncherState,
    SessionRestoreRequest, UnavailableMediator, connect_extension,
};
pub use state::{PluginStoreState, STATE_SCHEMA_VERSION};
#[cfg(feature = "plugin-runtime")]
pub use supervisor::{
    BlockingRunner, DEFAULT_GRACEFUL_STOP_TIMEOUT, DEFAULT_RECONCILE_INTERVAL,
    ExecutableFingerprint, FINGERPRINT_HASH_LIMIT_BYTES, PluginFingerprint, PluginSupervisor,
    ReconcileMode, StoreFingerprint, executable_fingerprint, reconcile_registry_update,
    retire_and_shutdown, run_reconcile_loop, store_fingerprint,
};
#[cfg(feature = "host-runtime")]
pub use surface::{ExtensionHostSettings, FocusRequest, PluginSurfaceJob};
