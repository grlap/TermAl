// The coordination board tools: list, get and set, with the correlation
// of a set's receipt to its request, the rendering of a set error and
// the transport-safety shape check of a board key. Does not own the
// store's key grammar or write authorization (src/coordination/board.rs,
// src/coordination/board_routes.rs). New file, split from delegation_mcp.rs.

use crate::coordination::board::{COORDINATION_BOARD_MAX_KEY_BYTES, CoordinationBoardSetReceipt};
use crate::delegation_mcp::arguments::{optional_nonempty_string, required_string, required_u64};
use crate::delegation_mcp::bridge::TermalDelegationMcpBridge;
use crate::delegation_mcp::http::TermalDelegationResponseError;
use crate::delegation_mcp::timeouts::termal_delegation_outcome_is_unknown;
use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};

impl TermalDelegationMcpBridge {
    pub(super) fn tool_board_list(&self, arguments: Value) -> Result<Value> {
        let mut query_pairs = Vec::new();
        if let Some(after_key) = arguments.get("afterKey") {
            let after_key = required_board_key_shaped(Some(after_key), "afterKey")?;
            query_pairs.push(format!("afterKey={after_key}"));
        }
        for field in ["limit", "snapshotGeneration", "knownGeneration"] {
            if let Some(value) = arguments.get(field) {
                let value = required_u64(Some(value), field)?;
                query_pairs.push(format!("{field}={value}"));
            }
        }
        let query = if query_pairs.is_empty() {
            String::new()
        } else {
            format!("?{}", query_pairs.join("&"))
        };
        self.get_json_with_safe_replay(&format!(
            "/api/sessions/{}/board{query}",
            self.serving_session_id
        ))
    }

    pub(super) fn tool_board_get(&self, arguments: Value) -> Result<Value> {
        let key = required_board_key_shaped(arguments.get("key"), "key")?;
        self.get_json_with_safe_replay(&format!(
            "/api/sessions/{}/board/keys/{key}",
            self.serving_session_id
        ))
    }

    pub(super) fn tool_board_set(&self, arguments: Value) -> Result<Value> {
        let key = required_board_key_shaped(arguments.get("key"), "key")?;
        let expected_revision =
            required_u64(arguments.get("expectedRevision"), "expectedRevision")?;
        let idempotency_key = required_string(arguments.get("idempotencyKey"), "idempotencyKey")?;
        let state_stamp = optional_nonempty_string(arguments.get("stateStamp"), "stateStamp")?;
        let correlation = BoardSetCorrelation {
            key: key.clone(),
            expected_revision,
            author_session_id: self.serving_session_id.clone(),
            value: arguments.get("value").cloned(),
            delete: arguments
                .get("delete")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            state_stamp: state_stamp.clone(),
        };
        let mut body = serde_json::Map::new();
        body.insert("key".to_owned(), Value::String(key));
        body.insert("expectedRevision".to_owned(), json!(expected_revision));
        body.insert("idempotencyKey".to_owned(), Value::String(idempotency_key));
        // The value/delete discriminator is forwarded verbatim; the backend
        // owns the mutual-exclusion rule and the store owns all content
        // validation, so their error messages surface unaltered.
        if let Some(value) = arguments.get("value") {
            body.insert("value".to_owned(), value.clone());
        }
        if let Some(delete) = arguments.get("delete") {
            body.insert("delete".to_owned(), delete.clone());
        }
        if let Some(state_stamp) = state_stamp {
            body.insert("stateStamp".to_owned(), Value::String(state_stamp));
        }
        let response = self
            .post_json_with_safe_replay(
                &format!("/api/sessions/{}/board/set", self.serving_session_id),
                &Value::Object(body),
            )
            .map_err(board_set_bridge_error)?;
        // Validate the receipt shape AND correlate it with the request: a
        // structurally valid 2xx for the wrong key/intent proves nothing
        // about the requested mutation, so a mismatch is treated exactly
        // like a malformed body — outcome unknown, retry same key (review,
        // mailbox #236-3).
        let path = format!("/api/sessions/{}/board/set", self.serving_session_id);
        let receipt =
            serde_json::from_value::<CoordinationBoardSetReceipt>(response).map_err(|source| {
                board_set_bridge_error(
                    TermalDelegationResponseError {
                        method: "POST",
                        path: path.clone(),
                        message: format!("failed to decode coordination board receipt: {source}"),
                    }
                    .into(),
                )
            })?;
        if let Err(mismatch) = correlate_board_receipt(&receipt, &correlation) {
            return Err(board_set_bridge_error(
                TermalDelegationResponseError {
                    method: "POST",
                    path,
                    message: format!(
                        "coordination board receipt does not correlate with the request ({mismatch})"
                    ),
                }
                .into(),
            ));
        }
        serde_json::to_value(&receipt).context("failed to re-encode coordination board receipt")
    }
}

/// Request-side snapshot used to correlate a board set receipt with the
/// intent that produced it (review, mailbox #236-3).
struct BoardSetCorrelation {
    key: String,
    expected_revision: u64,
    author_session_id: String,
    value: Option<Value>,
    delete: bool,
    state_stamp: Option<String>,
}

/// A receipt confirms the requested mutation only when every request-visible
/// field lines up. Duplicate replays still correlate: the durable original
/// was the identical request. Returns the first mismatch as text.
fn correlate_board_receipt(
    receipt: &CoordinationBoardSetReceipt,
    correlation: &BoardSetCorrelation,
) -> std::result::Result<(), String> {
    if receipt.key != correlation.key {
        return Err(format!(
            "receipt key `{}` != requested `{}`",
            receipt.key, correlation.key
        ));
    }
    if receipt.author_session_id != correlation.author_session_id {
        return Err(format!(
            "receipt author `{}` != caller `{}`",
            receipt.author_session_id, correlation.author_session_id
        ));
    }
    if receipt.prior_revision != correlation.expected_revision {
        return Err(format!(
            "receipt priorRevision {} != expectedRevision {}",
            receipt.prior_revision, correlation.expected_revision
        ));
    }
    // The 2xx body is untrusted input: checked_add keeps a hostile
    // priorRevision of u64::MAX a correlation mismatch instead of a
    // debug-build overflow panic (review, mailbox #239).
    if receipt
        .prior_revision
        .checked_add(1)
        .is_none_or(|successor| receipt.revision != successor)
    {
        return Err(format!(
            "receipt revision {} is not priorRevision {} + 1",
            receipt.revision, receipt.prior_revision
        ));
    }
    if receipt.deleted != correlation.delete {
        return Err(format!(
            "receipt deleted={} != requested delete={}",
            receipt.deleted, correlation.delete
        ));
    }
    if correlation.delete {
        // A tombstone receipt must carry the structurally null value; a
        // deleted:true receipt with a non-null value is not OUR delete
        // (review, mailbox #239).
        if receipt.value != Value::Null {
            return Err("receipt claims deletion but carries a non-null value".to_owned());
        }
    } else {
        let requested_value = correlation.value.as_ref().cloned().unwrap_or(Value::Null);
        if receipt.value != requested_value {
            return Err("receipt value differs from the requested value".to_owned());
        }
    }
    if receipt.state_stamp != correlation.state_stamp {
        return Err(format!(
            "receipt stateStamp {:?} != requested {:?}",
            receipt.state_stamp, correlation.state_stamp
        ));
    }
    Ok(())
}

/// Board mutations mirror mailbox sends' unknown-outcome discipline: when
/// transport fails or a 2xx body cannot be decoded, the write may or may not
/// have committed, so the caller must retry the EXACT same intent with the
/// SAME idempotencyKey — a committed original then replays as
/// `duplicate: true`, an uncommitted one applies fresh. Typed non-2xx API
/// errors (400/404/409/503) pass through unchanged: their outcome is known.
fn board_set_bridge_error(err: anyhow::Error) -> anyhow::Error {
    if termal_delegation_outcome_is_unknown(&err) {
        return anyhow!(
            "board update receipt was not received; the write outcome is unknown. Retry the \
             exact same request with the SAME idempotencyKey: a committed write replays as \
             duplicate=true, an uncommitted one applies cleanly: {err}"
        );
    }
    err
}

/// Transport-safety shape check for board keys crossing the bridge into URL
/// paths and query strings: ASCII lowercase alphanumerics plus `.`/`_`/`-`,
/// bounded by the store's shared byte limit. Deliberately LOOSER than the
/// store's segment grammar — the store remains the single validation
/// authority for structure; this only guarantees the characters cannot alter
/// the request's path or query framing (no `/`, `%`, `&`, `?`, `#`,
/// whitespace are possible). Exact `.` and `..` are rejected because URL
/// clients normalize those path segments before sending the request.
fn required_board_key_shaped(value: Option<&Value>, field: &str) -> Result<String> {
    let key = required_string(value, field)?;
    if matches!(key.as_str(), "." | "..")
        || key.len() > COORDINATION_BOARD_MAX_KEY_BYTES
        || !key.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
        })
    {
        return Err(anyhow!(
            "{field} must be 1-{} bytes of lowercase alphanumerics, `.`, `_`, or `-`, and must \
             not be `.` or `..`",
            COORDINATION_BOARD_MAX_KEY_BYTES
        ));
    }
    Ok(key)
}
