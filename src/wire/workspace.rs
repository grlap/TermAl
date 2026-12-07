// Workspace layouts: the layout document with its control-panel side and
// theme mode, the layout and layouts responses, and the put-layout and
// patch-label requests. New file, split from wire.rs.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Defines the workspace control panel side variants.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum WorkspaceControlPanelSide {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum WorkspaceThemeMode {
    Light,
    Dark,
    Auto,
}

/// Represents the workspace layout document.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkspaceLayoutDocument {
    pub(crate) id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) label: Option<String>,
    pub(crate) revision: u64,
    pub(crate) updated_at: String,
    pub(crate) control_panel_side: WorkspaceControlPanelSide,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) light_theme_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) dark_theme_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) theme_mode: Option<WorkspaceThemeMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) style_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) font_size_px: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) editor_font_size_px: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) density_percent: Option<u32>,
    pub(crate) workspace: Value,
}

/// Represents the workspace layout response payload.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkspaceLayoutResponse {
    pub(crate) layout: WorkspaceLayoutDocument,
}

/// Summarizes workspace layout.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkspaceLayoutSummary {
    pub(crate) id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) label: Option<String>,
    pub(crate) revision: u64,
    pub(crate) updated_at: String,
    pub(crate) control_panel_side: WorkspaceControlPanelSide,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) light_theme_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) dark_theme_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) theme_mode: Option<WorkspaceThemeMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) style_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) font_size_px: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) editor_font_size_px: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) density_percent: Option<u32>,
}

/// Represents the workspace layouts response payload.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkspaceLayoutsResponse {
    pub(crate) workspaces: Vec<WorkspaceLayoutSummary>,
}

#[derive(Deserialize)]
pub(crate) struct PatchWorkspaceLabelRequest {
    pub(crate) label: String,
}

/// Represents the put workspace layout request payload.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PutWorkspaceLayoutRequest {
    pub(crate) control_panel_side: WorkspaceControlPanelSide,
    #[serde(default)]
    pub(crate) light_theme_id: Option<String>,
    #[serde(default)]
    pub(crate) dark_theme_id: Option<String>,
    #[serde(default)]
    pub(crate) theme_mode: Option<WorkspaceThemeMode>,
    #[serde(default)]
    pub(crate) style_id: Option<String>,
    #[serde(default)]
    pub(crate) font_size_px: Option<u32>,
    #[serde(default)]
    pub(crate) editor_font_size_px: Option<u32>,
    #[serde(default)]
    pub(crate) density_percent: Option<u32>,
    pub(crate) workspace: Value,
}
