// Telegram relay payloads: the UI-owned configuration, the relay's
// lifecycle and status response, the update-config request, and the test
// request and response. New file, split from wire.rs.

use crate::wire::deserialize_nullable_marker_field;
use serde::{Deserialize, Serialize};

/// UI-owned Telegram relay configuration committed through app preferences.
///
/// App preferences are the sole configuration source. Runtime JSON contains
/// only relay state; tokens are accepted by the dedicated settings request
/// and stored only in the OS credential store.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct TelegramUiConfig {
    #[serde(default)]
    pub(crate) enabled: bool,
    #[serde(default)]
    pub(crate) forward_assistant_replies: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) subscribed_project_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) default_project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) default_session_id: Option<String>,
}

pub(crate) fn telegram_ui_config_is_default(config: &TelegramUiConfig) -> bool {
    config == &TelegramUiConfig::default()
}

/// UI-visible Telegram relay lifecycle.
///
/// The current relay always runs in the backend process.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum TelegramLifecycle {
    InProcess,
}

/// Represents the Telegram settings response payload.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TelegramStatusResponse {
    pub(crate) configured: bool,
    pub(crate) enabled: bool,
    pub(crate) forward_assistant_replies: bool,
    pub(crate) running: bool,
    pub(crate) lifecycle: TelegramLifecycle,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) linked_chat_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) bot_token_masked: Option<String>,
    #[serde(default)]
    pub(crate) subscribed_project_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) default_project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) default_session_id: Option<String>,
}

/// Represents the update Telegram settings request payload.
///
/// String fields that use `deserialize_nullable_marker_field` follow the same
/// tri-state PATCH convention as marker fields elsewhere in the API: omitted
/// means "leave unchanged", `null` means "clear the saved value", and a string
/// means "replace with this value". `subscribed_project_ids` is a list field:
/// omitted or `null` leaves it unchanged, while an array replaces the list.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UpdateTelegramConfigRequest {
    pub(crate) enabled: Option<bool>,
    pub(crate) forward_assistant_replies: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_nullable_marker_field")]
    pub(crate) bot_token: Option<Option<String>>,
    pub(crate) subscribed_project_ids: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable_marker_field")]
    pub(crate) default_project_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable_marker_field")]
    pub(crate) default_session_id: Option<Option<String>>,
}

/// Represents the Telegram connection test request payload.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TelegramTestRequest {
    #[serde(default, deserialize_with = "deserialize_nullable_marker_field")]
    pub(crate) bot_token: Option<Option<String>>,
    #[serde(default)]
    pub(crate) use_saved_token: bool,
}

/// Represents the Telegram connection test response payload.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TelegramTestResponse {
    pub(crate) bot_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) bot_username: Option<String>,
}
