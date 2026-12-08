// The mailbox tools: send to a session, list, read a page or one
// message, and acknowledge, with the bridge's renderings of a send and
// an acknowledgement error. Does not own resolving a session reference
// (session_tools.rs). New file, split from delegation_mcp.rs.

use crate::delegation_mcp::arguments::{
    insert_optional_string, optional_string, required_path_identifier, required_string,
    required_u64,
};
use crate::delegation_mcp::bridge::TermalDelegationMcpBridge;
use crate::delegation_mcp::http::TermalDelegationResponseError;
use crate::delegation_mcp::projection::mcp_mailbox_messages;
use crate::delegation_mcp::timeouts::{
    DelegationLongCall, termal_delegation_outcome_is_unknown, termal_delegation_unknown_outcome,
};
use crate::mailbox_test_request::{MailboxTestRequest, validate_mailbox_test_request};
use crate::mailboxes::{MailboxAppendReceipt, MailboxReadResponse, MailboxSummary};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

impl TermalDelegationMcpBridge {
    pub(crate) fn tool_send_to_session(&self, arguments: Value) -> Result<Value> {
        // Keep both id and name forms within the same conservative identifier grammar.
        // A session NAME containing `/`, `\`, `?`, `#` or `%` is rejected here rather than
        // resolved; callers target such a session by its id (termal_list_sessions shows it).
        let session_ref = required_path_identifier(arguments.get("sessionId"), "sessionId")?;
        let message = required_string(arguments.get("message"), "message")?;
        let idempotency_key = required_string(arguments.get("idempotencyKey"), "idempotencyKey")?;
        if idempotency_key.len() > 256 {
            bail!("idempotencyKey exceeds 256 bytes");
        }
        // Decode before discovery or delivery. A typed request is never silently
        // downgraded to an ordinary message, including explicit null input.
        let test_request = arguments
            .get("testRequest")
            .map(|value| {
                let request: MailboxTestRequest =
                    serde_json::from_value(value.clone()).context("invalid testRequest")?;
                validate_mailbox_test_request(&request)
                    .map_err(|err| anyhow::anyhow!(err.message))?;
                Ok::<_, anyhow::Error>(request)
            })
            .transpose()?;
        // Agents routinely pass a session NAME here ("LegalCodex") rather than a TermAl id,
        // so resolve a name to its id before delivering. A value that already looks like a
        // TermAl id ("session-…") is used directly.
        let session_id = self.resolve_session_reference(&session_ref)?;
        let mut body = serde_json::Map::new();
        body.insert(
            "targetSessionId".to_owned(),
            Value::String(session_id.clone()),
        );
        body.insert("message".to_owned(), Value::String(message));
        body.insert("idempotencyKey".to_owned(), Value::String(idempotency_key));
        if let Some(test_request) = test_request {
            body.insert(
                "testRequest".to_owned(),
                serde_json::to_value(test_request)?,
            );
        }
        insert_optional_string(&mut body, "topic", arguments.get("topic"));
        insert_optional_string(&mut body, "stateStamp", arguments.get("stateStamp"));
        if let Some(class) = optional_string(arguments.get("class")) {
            body.insert("class".to_owned(), Value::String(class));
        }
        let path = format!("/api/sessions/{}/mailboxes/send", self.serving_session_id);
        let response = self
            .post_json_with_safe_replay_within(
                &path,
                &Value::Object(body),
                self.allowance(DelegationLongCall::MailboxSend),
            )
            .map_err(mailbox_send_bridge_error)?;
        let receipt =
            serde_json::from_value::<MailboxAppendReceipt>(response).map_err(|source| {
                mailbox_send_bridge_error(
                    TermalDelegationResponseError {
                        method: "POST",
                        path: path.clone(),
                        message: format!("mailbox send response shape was invalid: {source}"),
                    }
                    .into(),
                )
            })?;
        // The host's receipt carries its line (`receiptNote`), passed on as is.
        // An older host sends none, and its exact read has no current status
        // for a line to point to, so none is made up here.
        let mut response = serde_json::to_value(receipt)
            .context("failed to encode validated mailbox send receipt")?;
        let object = response
            .as_object_mut()
            .expect("serialized mailbox receipt should be an object");
        object.insert("sessionId".to_owned(), Value::String(session_id));
        object.insert("resolvedFrom".to_owned(), Value::String(session_ref));
        Ok(response)
    }

    pub(crate) fn tool_list_mailboxes(&self, _arguments: Value) -> Result<Value> {
        let mailboxes = self.get_json_with_safe_replay(&format!(
            "/api/sessions/{}/mailboxes?includeRelayAvailability=true",
            self.serving_session_id
        ))?;
        // Older hosts return the legacy array; new hosts explicitly separate
        // unavailable remote homes without inventing unread counts/history.
        if mailboxes.is_array() {
            Ok(json!({ "mailboxes": mailboxes }))
        } else {
            Ok(mailboxes)
        }
    }

    pub(crate) fn tool_read_mailbox(&self, arguments: Value) -> Result<Value> {
        let mailbox_id = required_path_identifier(arguments.get("mailboxId"), "mailboxId")?;
        let after_sequence = arguments
            .get("afterSequence")
            .map(|value| required_u64(Some(value), "afterSequence"))
            .transpose()?;
        let limit = arguments
            .get("limit")
            .map(|value| required_u64(Some(value), "limit"))
            .transpose()?
            .unwrap_or(50);
        // Transport-owned: model arguments cannot turn an agent read into UI preview.
        let mut body = json!({ "limit": limit, "issueReceipt": true });
        if let Some(read_key) = arguments.get("readKey") {
            body["readKey"] = json!(required_string(Some(read_key), "readKey")?);
        }
        if let Some(after_sequence) = after_sequence {
            body["afterSequence"] = json!(after_sequence);
        }
        let response = self.post_json_with_safe_replay(
            &format!(
                "/api/sessions/{}/mailboxes/{}/read",
                self.serving_session_id, mailbox_id
            ),
            &body,
        )?;
        let range: MailboxReadResponse =
            serde_json::from_value(response).context("mailbox read response shape was invalid")?;
        let mut result = json!({
            "mailboxId": mailbox_id,
            "messages": mcp_mailbox_messages(&range.messages, range.reader_session_id.as_deref().unwrap_or(&self.serving_session_id))?,
            "afterSequence": range.after_sequence,
            "processedThrough": range.processed_through,
            "receipt": range.receipt,
            "hasMore": range.has_more,
            "nextAfterSequence": range.next_after_sequence
        });
        if let Some(state) = range.receipt_state {
            result["receiptState"] = json!(state);
        }
        if let Some(key) = range.read_key {
            result["readKey"] = json!(key);
        }
        if let Some(id) = range.page_id {
            result["pageId"] = json!(id);
        }
        if let Some(generation) = range.cursor_generation {
            result["cursorGeneration"] = json!(generation);
        }
        Ok(result)
    }

    pub(crate) fn tool_read_mailbox_message(&self, arguments: Value) -> Result<Value> {
        let message_id = required_path_identifier(arguments.get("messageId"), "messageId")?;
        self.get_json_with_safe_replay(&format!(
            "/api/sessions/{}/mailbox-messages/{}",
            self.serving_session_id, message_id
        ))
    }

    pub(crate) fn tool_acknowledge_mailbox(&self, arguments: Value) -> Result<Value> {
        let mailbox_id = required_path_identifier(arguments.get("mailboxId"), "mailboxId")?;
        let no_continuation = arguments
            .get("noContinuation")
            .map(|value| {
                value
                    .as_bool()
                    .ok_or_else(|| anyhow!("noContinuation must be a boolean"))
            })
            .transpose()?
            .unwrap_or(false);
        if no_continuation && arguments.get("receipt").is_none() {
            bail!("noContinuation requires a receipt acknowledgement");
        }
        let mut body = if arguments.get("receipt").is_some() {
            if arguments.get("expectedProcessedThrough").is_some()
                || arguments.get("processedThrough").is_some()
            {
                bail!("Supply receipt OR both expectedProcessedThrough and processedThrough");
            }
            json!({"receipt": required_path_identifier(arguments.get("receipt"), "receipt")?})
        } else {
            let expected_processed_through = required_u64(
                arguments.get("expectedProcessedThrough"),
                "expectedProcessedThrough",
            )?;
            let processed_through =
                required_u64(arguments.get("processedThrough"), "processedThrough")?;
            json!({"expectedProcessedThrough": expected_processed_through, "processedThrough": processed_through})
        };
        if no_continuation {
            body["noContinuation"] = json!(true);
        }
        let path = format!(
            "/api/sessions/{}/mailboxes/{}/acknowledge",
            self.serving_session_id, mailbox_id
        );
        let response = self
            .post_json_with_safe_replay(&path, &body)
            .map_err(mailbox_acknowledgement_bridge_error)?;
        let summary = serde_json::from_value::<MailboxSummary>(response).map_err(|source| {
            mailbox_acknowledgement_bridge_error(
                TermalDelegationResponseError {
                    method: "POST",
                    path,
                    message: format!(
                        "mailbox acknowledgement response shape was invalid: {source}"
                    ),
                }
                .into(),
            )
        })?;
        serde_json::to_value(summary).context("failed to encode validated mailbox summary")
    }
}

pub(crate) fn mailbox_send_bridge_error(err: anyhow::Error) -> anyhow::Error {
    if termal_delegation_outcome_is_unknown(&err) {
        let message = format!(
            "mailbox send receipt was not received; the append outcome is unknown. Retry with the \
             same idempotencyKey to recover the original receipt safely: {err}"
        );
        return termal_delegation_unknown_outcome(&err, message);
    }
    err
}

/// An acknowledgement whose outcome is unknown keeps the host's status when
/// the host itself reported it, so the MCP client gets the typed result.
fn mailbox_acknowledgement_bridge_error(err: anyhow::Error) -> anyhow::Error {
    if termal_delegation_outcome_is_unknown(&err) {
        let message = format!(
            "mailbox acknowledgement response was not received; the cursor outcome is unknown. \
             For receipt acknowledgement, retry the same receipt unchanged. \
             Legacy numeric clients: call termal_read_mailbox with afterSequence omitted, \
             reconcile unread bodies, then use read.processedThrough as expectedProcessedThrough: {err}"
        );
        return termal_delegation_unknown_outcome(&err, message);
    }
    err
}
