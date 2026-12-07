// Conversation markers: the marker with its kind and author, the create
// and update requests with their kind deserializers, and the marker
// responses. Does not own the nullable-field deserializer the update
// request names (mod.rs). New file, split from wire.rs.

use crate::wire::{deserialize_nonempty_server_instance_id, deserialize_nullable_marker_field};
use anyhow::Result;
use serde::{Deserialize, Serialize};

/// Enumerates conversation marker categories.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ConversationMarkerKind {
    Checkpoint,
    Decision,
    Review,
    Bug,
    Question,
    Handoff,
    #[serde(other)]
    Custom,
}

/// Enumerates conversation marker authors.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ConversationMarkerAuthor {
    User,
    Agent,
    System,
}

/// Represents a user or system marker anchored to a conversation message.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConversationMarker {
    pub(crate) id: String,
    pub(crate) session_id: String,
    pub(crate) kind: ConversationMarkerKind,
    pub(crate) name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) body: Option<String>,
    pub(crate) color: String,
    pub(crate) message_id: String,
    pub(crate) message_index_hint: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) end_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) end_message_index_hint: Option<usize>,
    pub(crate) created_at: String,
    pub(crate) updated_at: String,
    pub(crate) created_by: ConversationMarkerAuthor,
}

fn parse_conversation_marker_kind_request<E>(value: &str) -> Result<ConversationMarkerKind, E>
where
    E: serde::de::Error,
{
    match value {
        "checkpoint" => Ok(ConversationMarkerKind::Checkpoint),
        "decision" => Ok(ConversationMarkerKind::Decision),
        "review" => Ok(ConversationMarkerKind::Review),
        "bug" => Ok(ConversationMarkerKind::Bug),
        "question" => Ok(ConversationMarkerKind::Question),
        "handoff" => Ok(ConversationMarkerKind::Handoff),
        "custom" => Ok(ConversationMarkerKind::Custom),
        _ => Err(E::custom(format!(
            "unsupported conversation marker kind `{value}`"
        ))),
    }
}

fn deserialize_conversation_marker_kind_request<'de, D>(
    deserializer: D,
) -> Result<ConversationMarkerKind, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = <String as serde::Deserialize>::deserialize(deserializer)?;
    parse_conversation_marker_kind_request(&value)
}

fn deserialize_optional_conversation_marker_kind_request<'de, D>(
    deserializer: D,
) -> Result<Option<ConversationMarkerKind>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let Some(value) = <Option<String> as serde::Deserialize>::deserialize(deserializer)? else {
        return Ok(None);
    };
    parse_conversation_marker_kind_request(&value).map(Some)
}

/// Request to create a conversation marker.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateConversationMarkerRequest {
    #[serde(deserialize_with = "deserialize_conversation_marker_kind_request")]
    pub(crate) kind: ConversationMarkerKind,
    pub(crate) name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) body: Option<String>,
    pub(crate) color: String,
    pub(crate) message_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) end_message_id: Option<String>,
}

/// Request to patch a conversation marker.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UpdateConversationMarkerRequest {
    #[serde(
        default,
        deserialize_with = "deserialize_optional_conversation_marker_kind_request",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) kind: Option<ConversationMarkerKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_nullable_marker_field",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) body: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) message_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_nullable_marker_field",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) end_message_id: Option<Option<String>>,
}

/// Response containing all conversation markers for one session.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConversationMarkersResponse {
    pub(crate) markers: Vec<ConversationMarker>,
    pub(crate) revision: u64,
    #[serde(deserialize_with = "deserialize_nonempty_server_instance_id")]
    pub(crate) server_instance_id: String,
}

/// Response containing one conversation marker mutation.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConversationMarkerResponse {
    pub(crate) marker: ConversationMarker,
    pub(crate) revision: u64,
    #[serde(deserialize_with = "deserialize_nonempty_server_instance_id")]
    pub(crate) server_instance_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) session_mutation_stamp: Option<u64>,
}

/// Response containing one deleted conversation marker mutation.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeleteConversationMarkerResponse {
    pub(crate) marker_id: String,
    pub(crate) revision: u64,
    #[serde(deserialize_with = "deserialize_nonempty_server_instance_id")]
    pub(crate) server_instance_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) session_mutation_stamp: Option<u64>,
}
