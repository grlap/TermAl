// Prompt requests: sending a message with its attachments, the origin an
// explicit UI action declares, the human prompt selection, and resuming a
// queue. New file, split from wire.rs.

use crate::wire::messages::{MailboxMessageSource, PendingPrompt};
use serde::{Deserialize, Serialize};

/// Origin declared on the explicit UI action, outside agent/mailbox payloads.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ExplicitPromptOrigin {
    Human,
}

/// The UI states its origin on the request that creates the envelope. Legacy
/// bodies remain ordinary/automated; missing attribution never grants this.
#[derive(Deserialize)]
pub(crate) struct SendMessageRouteRequest {
    #[serde(flatten)]
    pub(crate) prompt: SendMessageRequest,
    #[serde(default)]
    pub(crate) origin: Option<ExplicitPromptOrigin>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HumanPromptSelection {
    pub(crate) prompt: PendingPrompt,
    pub(crate) session_mutation_stamp: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ResumeQueueRequest {
    #[serde(default)]
    pub(crate) origin: Option<ExplicitPromptOrigin>,
    #[serde(default)]
    pub(crate) human_choice: Option<HumanPromptSelection>,
}

/// Represents the ordinary internal send message request payload.
#[derive(Deserialize, Serialize)]
pub(crate) struct SendMessageRequest {
    pub(crate) text: String,
    #[serde(default, rename = "expandedText")]
    pub(crate) expanded_text: Option<String>,
    #[serde(default)]
    pub(crate) attachments: Vec<SendMessageAttachmentRequest>,
    /// Peer sender session id, set only by `termal_send_to_session`. The
    /// backend resolves it to the sender's display name at dispatch time; a
    /// missing/unknown id yields no attribution (the message stays "You").
    #[serde(default, rename = "sourceSessionId")]
    pub(crate) source_session_id: Option<String>,
    /// Internal durable-mailbox provenance for the compact wake-up prompt
    /// created by the backend after committing a peer message. The ordinary
    /// `/messages` JSON surface must not be able to forge this field.
    #[serde(default, rename = "sourceMailbox", skip_deserializing)]
    pub(crate) source_mailbox: Option<MailboxMessageSource>,
}

/// Represents the send message attachment request payload.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SendMessageAttachmentRequest {
    pub(crate) data: String,
    pub(crate) file_name: Option<String>,
    pub(crate) media_type: String,
}
