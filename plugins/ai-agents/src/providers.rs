use std::path::Path;

pub use corvid_core::agent::ResolvedResumeSpec;
use corvid_core::agent::{
    ProviderCatalog as CoreCatalog, ProviderDescriptor, ProviderId, ResumeSpecError,
};
use corvid_plugin_sdk::LauncherItem;

pub type ProviderCatalogEntry = ProviderDescriptor;

#[derive(Clone, Debug, Default)]
pub struct ProviderCatalog(CoreCatalog);

impl ProviderCatalog {
    pub fn builtin() -> Self {
        Self(CoreCatalog::builtin())
    }

    pub fn load_default() -> Self {
        Self(CoreCatalog::load_default())
    }

    pub fn load_from_dir(dir: &Path) -> Self {
        Self(CoreCatalog::load_from_dir(dir))
    }

    pub fn all(&self) -> &[ProviderCatalogEntry] {
        self.0.all()
    }

    pub fn launchable(&self) -> Vec<&ProviderCatalogEntry> {
        self.0.launchable()
    }

    pub fn launcher_items(&self) -> Vec<LauncherItem> {
        self.launchable()
            .into_iter()
            .filter_map(|entry| {
                let program = entry.command_names.first()?.clone();
                let mut argv = Vec::with_capacity(1 + entry.launch_args.len());
                argv.push(program);
                argv.extend(entry.launch_args.iter().cloned());
                let detail = Some(argv.join(" "));
                Some(LauncherItem {
                    id: entry.id.as_str().to_owned(),
                    label: entry.display_name.clone(),
                    detail,
                    argv,
                    provider_id: entry.id.as_str().to_owned(),
                })
            })
            .collect()
    }

    pub fn resumable(&self) -> Vec<&ProviderCatalogEntry> {
        self.0.resumable()
    }

    pub fn contains_id(&self, id: &ProviderId) -> bool {
        self.0.contains_id(id)
    }

    pub fn supports_resume(&self, id: &ProviderId) -> bool {
        self.0.supports_resume(id)
    }

    pub fn launch_program(&self, id: &ProviderId) -> Option<&str> {
        self.0.launch_program(id)
    }

    pub fn resolve_osc_app(&self, app: &str) -> (corvid_core::agent::Provider, Option<ProviderId>) {
        self.0.resolve_osc_app(app)
    }

    pub fn resolve_resume_spec(
        &self,
        provider_id: &ProviderId,
        session_id: &str,
    ) -> Result<ResolvedResumeSpec, (&'static str, String)> {
        self.0
            .resolve_resume_spec(provider_id, session_id)
            .map_err(|err| match err {
                ResumeSpecError::InvalidSessionId => (
                    "InvalidArgument",
                    "invalid saved session identifier".to_owned(),
                ),
                ResumeSpecError::UnsupportedProvider => (
                    "ResumeUnsupported",
                    format!(
                        "provider '{}' does not support native resume",
                        provider_id.as_str()
                    ),
                ),
            })
    }
}
