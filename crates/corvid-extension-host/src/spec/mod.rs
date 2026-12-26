pub mod env;
pub mod manifest;
pub mod permissions;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const FILE_VIEWER_VIEW_KIND: &str = "file_viewer";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileViewerState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<Uuid>,
    pub workspace_id: Uuid,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_uri: Option<String>,
}
