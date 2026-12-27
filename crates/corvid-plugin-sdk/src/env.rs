use std::path::PathBuf;

use corvid_extension_host::{
    ENV_EXTENSION_RUNTIME_DIR, ENV_PLUGIN_AUTH_TOKEN, ENV_PLUGIN_ID, ENV_PLUGIN_VERSION,
};

use crate::error::SdkError;

pub const ENV_HOST_LIFETIME_STDIN: &str = "CORVID_HOST_LIFETIME_STDIN";
pub const ENV_HOST_PID: &str = "CORVID_HOST_PID";
pub const ENV_HOST_START_TIME: &str = "CORVID_HOST_START_TIME";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginEnv {
    pub plugin_id: String,
    pub plugin_version: String,
    pub extension_runtime_dir: PathBuf,
    pub auth_token: Option<String>,
}

impl PluginEnv {
    pub fn from_env() -> Result<Self, SdkError> {
        let plugin_id = std::env::var(ENV_PLUGIN_ID)
            .ok()
            .filter(|v| !v.is_empty())
            .ok_or(SdkError::MissingEnv(ENV_PLUGIN_ID))?;
        let plugin_version = std::env::var(ENV_PLUGIN_VERSION)
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "0.1.0".to_owned());
        let extension_runtime_dir = std::env::var_os(ENV_EXTENSION_RUNTIME_DIR)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .ok_or(SdkError::MissingEnv(ENV_EXTENSION_RUNTIME_DIR))?;
        let auth_token = std::env::var(ENV_PLUGIN_AUTH_TOKEN)
            .ok()
            .filter(|v| !v.is_empty());
        Ok(Self {
            plugin_id,
            plugin_version,
            extension_runtime_dir,
            auth_token,
        })
    }
}
