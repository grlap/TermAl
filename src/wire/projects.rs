// Projects on the wire: `Project`, the client snapshot that adds Engram
// declaration status when projects are serialized, and the create-project
// and pick-root payloads. Does not own a project's Engram settings request
// (settings.rs). New file, split from wire.rs.

use crate::engram::host_adapter::EngramProjectSettings;
use crate::project_environment::ProjectEnvironment;
use crate::turns::{LOCAL_REMOTE_ID, default_local_remote_id};
use crate::wire::state::StateResponse;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path as FsPath;

/// Represents project.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Project {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) root_path: String,
    pub(crate) remote_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) remote_project_id: Option<String>,
    /// Host-local project settings. Client projections remove the values.
    #[serde(default, skip_serializing_if = "ProjectEnvironment::is_empty")]
    pub(crate) environment: ProjectEnvironment,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) engram: Option<EngramProjectSettings>,
    /// Durable, redacted operator warning for Engram cleanup that completed
    /// only partially. Stored on the project so the condition remains visible
    /// even when the project has no local sessions to receive a transcript
    /// notice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) engram_cleanup_warning: Option<String>,
}

/// Serializes projects with repository-declaration and operator-veto status
/// derived at snapshot time, while hiding host-private Engram store identity.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ClientProjectSnapshot {
    #[serde(flatten)]
    project: Project,
    engram_declared: bool,
    engram_operator_disabled: bool,
}

pub(crate) fn serialize_client_projects_with_engram_status<S>(
    projects: &[Project],
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    let sanitized = projects
        .iter()
        .cloned()
        .map(|mut project| {
            project.environment = ProjectEnvironment::default();
            let engram_declared = project.remote_id == LOCAL_REMOTE_ID
                && fs::metadata(FsPath::new(&project.root_path).join(".engram-project"))
                    .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0);
            let engram_operator_disabled = engram_declared
                && project
                    .engram
                    .as_ref()
                    .is_some_and(|settings| !settings.enabled);
            if let Some(settings) = project.engram.as_mut() {
                settings.authority_store_key = None;
            }
            ClientProjectSnapshot {
                project,
                engram_declared,
                engram_operator_disabled,
            }
        })
        .collect::<Vec<_>>();
    sanitized.serialize(serializer)
}

/// Represents the create project request payload.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateProjectRequest {
    pub(crate) name: Option<String>,
    pub(crate) root_path: String,
    #[serde(default = "default_local_remote_id")]
    pub(crate) remote_id: String,
}

/// Represents the create project response payload.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateProjectResponse {
    pub(crate) project_id: String,
    pub(crate) state: StateResponse,
}

/// Represents the pick project root response payload.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PickProjectRootResponse {
    pub(crate) path: Option<String>,
}
