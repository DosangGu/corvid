//! Plugin discovery, manifest validation, two-axis permission enforcement,
//! OS-sandboxed supervision, cross-platform RAM SHM offscreen surfaces, and
//! registry/installer lifecycle for native and WebAssembly Corvid plugins.
//!
//! Keep feature-gated module references in backticks rather than intra-doc
//! links so `--no-default-features` rustdoc builds stay warning-free.

#[cfg(not(target_arch = "wasm32"))]
mod registry;
#[cfg(feature = "plugin-runtime")]
pub mod server;
mod spec;
#[cfg(feature = "plugin-runtime")]
pub mod supervisor;
#[cfg(not(target_arch = "wasm32"))]
pub mod surface_shm;

#[cfg(feature = "installer")]
pub use catalog::{
    AvailablePluginUpdate, CatalogPluginEntry, CatalogReleaseAsset, CatalogReleaseEntry,
    DEFAULT_REGISTRY_URL, DEFAULT_STREAM_DECK_REPO, ENV_REGISTRY_URL, FIRST_PARTY_GITHUB_OWNER,
    GitHubRelease, ParsedGitHubRepo, PluginOrigin, PreparedPluginPackage, PreparedStreamDeckBundle,
    RegistryIndex, ReleaseAsset, STREAM_DECK_ASSET_PREFIX, STREAM_DECK_ASSET_SUFFIX,
    STREAM_DECK_BUNDLE_UUID, STREAM_DECK_MANIFEST_ENTRY, STREAM_DECK_TAG_PREFIX,
    check_plugin_update, classify_github_owner, current_plugin_target,
    download_and_verify_catalog_release, download_and_verify_release,
    download_and_verify_stream_deck_release, effective_registry_url,
    ensure_first_party_github_repo, ensure_first_party_registry_url, fetch_github_release,
    fetch_registry, is_first_party_github_owner, is_first_party_registry_url, parse_github_repo,
    resolve_catalog_dependencies, search_github_plugins, select_compatible_release,
    select_latest_stream_deck_release, select_release_asset, validate_registry_url,
    verify_stream_deck_archive,
};
#[cfg(feature = "plugin-runtime")]
pub use corvid_sandbox::{SandboxEnforceMode, SandboxStatus};
#[cfg(not(target_arch = "wasm32"))]
pub use discovery::{
    DiscoveredPlugin, ENV_PLUGINS_DIR, default_plugin_dirs, discover_in_dirs,
    primary_user_plugins_dir, resolve_entrypoint, resolve_wasm_entrypoint,
};
pub use env::{
    ENV_EXTENSION_RUNTIME_DIR, ENV_PLUGIN_AUTH_TOKEN, ENV_PLUGIN_DATA_DIR, ENV_PLUGIN_ID,
    ENV_PLUGIN_VERSION,
};
#[cfg(feature = "plugin-runtime")]
pub use host::{
    ActionOrigin, CommandEntryState, DependencyPlan, ExtensionRegistry, SettingsEntryState,
};
#[cfg(feature = "installer")]
pub use installer::{
    ArchiveFormat, MAX_ARCHIVE_FILES, MAX_EXTRACTED_BYTES, MAX_PLUGIN_ARCHIVE_BYTES,
    PluginInventoryRecord, detect_archive_format, enabled_dependents_of, inspect_archive_manifest,
    install_verified_archive, install_verified_archive_with_metadata, list_installed_plugins,
    parse_sha256sums, sha256_hex, uninstall_plugin, validate_sha256_hex,
};
pub use manifest::{
    CommandContribution, CompanionPaneTarget, MAX_MANIFEST_BYTES, MAX_PANES_PER_PLUGIN_MANIFEST,
    MAX_PLUGINS, PaneContribution, PluginContributions, PluginEntrypoint, PluginKind,
    PluginManifest, PluginRuntime, PluginScope, PluginTrust, SCHEMA_VERSION, SandboxConfig,
    SandboxProfile, SettingsContribution,
};
pub use permissions::{CapabilityBoundary, PermissionTargetScope, PluginPermission};
#[cfg(feature = "plugin-runtime")]
pub use registry::host;
#[cfg(feature = "installer")]
pub use registry::{catalog, installer};
#[cfg(not(target_arch = "wasm32"))]
pub use registry::{discovery, state};
#[cfg(feature = "plugin-runtime")]
pub use server::{
    ExtensionClientStream, ExtensionHostEvent, ExtensionHostMediator, ExtensionServer,
    ExtensionServerHandle, ExtensionServerStream, MountedPaneState, PluginLaunchTarget,
    PluginNotificationDismissRequest, PluginNotificationFocus, PluginNotificationRequest,
    PluginPaneLaunchState, ServiceEventReceiver, ServiceStreamItem, SessionRestoreRequest,
    UnavailableMediator, connect_extension,
};
#[cfg(feature = "plugin-runtime")]
pub use server::{http_proxy, storage};
pub use spec::{FILE_VIEWER_VIEW_KIND, FileViewerState, env, manifest, permissions};
#[cfg(not(target_arch = "wasm32"))]
pub use state::{PluginGrantScope, PluginInstallSource, PluginStoreState, STATE_SCHEMA_VERSION};
#[cfg(feature = "plugin-runtime")]
pub use supervisor::{
    BlockingRunner, DEFAULT_GRACEFUL_STOP_TIMEOUT, DEFAULT_RECONCILE_INTERVAL,
    ExecutableFingerprint, FINGERPRINT_HASH_LIMIT_BYTES, PluginFingerprint, PluginSupervisor,
    ReconcileMode, StoreFingerprint, executable_fingerprint, reconcile_registry_update,
    retire_and_shutdown, run_reconcile_loop, run_watch_reconcile_loop, store_fingerprint,
};
#[cfg(not(target_arch = "wasm32"))]
pub use surface_shm::{HostSurfaceShm, PluginSurfaceShm, SURFACE_BYTES_PER_PIXEL, SurfaceLayout};
