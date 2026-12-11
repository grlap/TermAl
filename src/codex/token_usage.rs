//! Bounded in-memory diagnostics for Codex per-turn token usage telemetry.
//!
//! Captures numeric provider-reported usage from Codex
//! `thread/tokenUsage/updated` notifications (`tokenUsage.last` — the latest
//! model-request breakdown reported for that turn, never thread-cumulative
//! `tokenUsage.total`), pairs turns with observed turn durations when
//! available, and exposes the bounded snapshot via
//! `GET /api/diagnostics/codex-token-usage` without retaining prompt content,
//! touching SQLite, or locking `StateInner`.

use crate::api::api_query_rejection;
use crate::output::encoding::Json;
use crate::state::AppState;
use crate::wire::ApiError;
use anyhow::Result;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::Mutex;

pub(crate) const CODEX_TOKEN_USAGE_DIAGNOSTICS_LIMIT: usize = 512;

/// Parsed numeric breakdown from the per-turn `tokenUsage.last` payload of a
/// Codex `thread/tokenUsage/updated` notification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ParsedCodexTurnTokenUsage {
    pub(crate) input_tokens: u64,
    pub(crate) cached_input_tokens: Option<u64>,
    pub(crate) cache_write_input_tokens: Option<u64>,
    pub(crate) output_tokens: Option<u64>,
    pub(crate) reasoning_output_tokens: Option<u64>,
    pub(crate) total_tokens: Option<u64>,
    pub(crate) model_context_window: Option<u64>,
}

/// One retained Codex turn's latest per-turn token usage snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexTurnTokenUsageRecord {
    pub(crate) session_id: String,
    pub(crate) thread_id: Option<String>,
    pub(crate) turn_id: String,
    pub(crate) input_tokens: u64,
    /// Provider-reported cached input tokens for this turn. Always serialized:
    /// `0` means the provider reported zero cached input tokens; `null` means
    /// cached-input telemetry was omitted or null in the provider payload.
    pub(crate) cached_input_tokens: Option<u64>,
    pub(crate) cache_write_input_tokens: Option<u64>,
    pub(crate) output_tokens: Option<u64>,
    pub(crate) reasoning_output_tokens: Option<u64>,
    pub(crate) total_tokens: Option<u64>,
    pub(crate) model_context_window: Option<u64>,
    pub(crate) update_count: u64,
    pub(crate) turn_duration_ms: Option<u64>,
    pub(crate) first_observed_at: String,
    pub(crate) updated_at: String,
}

/// Snapshot returned by `GET /api/diagnostics/codex-token-usage`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexTokenUsageDiagnosticsSnapshot {
    pub(crate) server_instance_id: String,
    pub(crate) limit: usize,
    pub(crate) retained_turns: usize,
    pub(crate) evicted_turns: u64,
    pub(crate) unmatched_events: u64,
    pub(crate) malformed_events: u64,
    pub(crate) reset_on_restart: bool,
    pub(crate) turns: Vec<CodexTurnTokenUsageRecord>,
}

/// Query parameters for `GET /api/diagnostics/codex-token-usage`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CodexTokenUsageQuery {
    pub(crate) session_id: Option<String>,
    pub(crate) turn_id: Option<String>,
}

struct CodexTokenUsageDiagnosticsInner {
    limit: usize,
    records: VecDeque<CodexTurnTokenUsageRecord>,
    /// Bounded cache of completed turn durations observed before a late
    /// `thread/tokenUsage/updated` notification arrives for the same turn.
    pending_turn_durations: VecDeque<(String, String, u64)>,
    evicted_turns: u64,
    unmatched_events: u64,
    malformed_events: u64,
}

/// Bounded in-memory store of per-turn Codex token-usage diagnostics.
pub(crate) struct CodexTokenUsageDiagnostics {
    inner: Mutex<CodexTokenUsageDiagnosticsInner>,
}

impl Default for CodexTokenUsageDiagnostics {
    fn default() -> Self {
        Self::with_limit(CODEX_TOKEN_USAGE_DIAGNOSTICS_LIMIT)
    }
}

impl CodexTokenUsageDiagnostics {
    pub(crate) fn with_limit(limit: usize) -> Self {
        Self {
            inner: Mutex::new(CodexTokenUsageDiagnosticsInner {
                limit: limit.max(1),
                records: VecDeque::new(),
                pending_turn_durations: VecDeque::new(),
                evicted_turns: 0,
                unmatched_events: 0,
                malformed_events: 0,
            }),
        }
    }

    pub(crate) fn note_unmatched_event(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.unmatched_events = inner.unmatched_events.saturating_add(1);
    }

    pub(crate) fn note_malformed_event(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.malformed_events = inner.malformed_events.saturating_add(1);
    }

    /// Upserts the latest per-turn token usage snapshot for `(session_id, turn_id)`.
    ///
    /// Repeated updates for the same turn replace the provider-reported token
    /// counts in place and increment `update_count` rather than accumulating,
    /// preventing double-counting across intermediate usage updates.
    pub(crate) fn record_turn_usage(
        &self,
        session_id: &str,
        thread_id: Option<&str>,
        turn_id: &str,
        usage: ParsedCodexTurnTokenUsage,
    ) {
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pending_duration = take_pending_turn_duration(&mut inner, session_id, turn_id);

        if let Some(existing) = inner
            .records
            .iter_mut()
            .find(|record| record.session_id == session_id && record.turn_id == turn_id)
        {
            if let Some(thread_id) = thread_id {
                existing.thread_id = Some(thread_id.to_owned());
            }
            existing.input_tokens = usage.input_tokens;
            existing.cached_input_tokens = usage.cached_input_tokens;
            existing.cache_write_input_tokens = usage.cache_write_input_tokens;
            existing.output_tokens = usage.output_tokens;
            existing.reasoning_output_tokens = usage.reasoning_output_tokens;
            existing.total_tokens = usage.total_tokens;
            existing.model_context_window = usage.model_context_window;
            existing.update_count = existing.update_count.saturating_add(1);
            if existing.turn_duration_ms.is_none() {
                existing.turn_duration_ms = pending_duration;
            }
            existing.updated_at = now;
            return;
        }

        if inner.records.len() >= inner.limit {
            inner.records.pop_front();
            inner.evicted_turns = inner.evicted_turns.saturating_add(1);
        }

        inner.records.push_back(CodexTurnTokenUsageRecord {
            session_id: session_id.to_owned(),
            thread_id: thread_id.map(str::to_owned),
            turn_id: turn_id.to_owned(),
            input_tokens: usage.input_tokens,
            cached_input_tokens: usage.cached_input_tokens,
            cache_write_input_tokens: usage.cache_write_input_tokens,
            output_tokens: usage.output_tokens,
            reasoning_output_tokens: usage.reasoning_output_tokens,
            total_tokens: usage.total_tokens,
            model_context_window: usage.model_context_window,
            update_count: 1,
            turn_duration_ms: pending_duration,
            first_observed_at: now.clone(),
            updated_at: now,
        });
    }

    /// Associates an observed turn duration with `(session_id, turn_id)`,
    /// backfilling an existing record or caching the duration for a late
    /// `thread/tokenUsage/updated` notification.
    pub(crate) fn record_turn_duration(&self, session_id: &str, turn_id: &str, duration_ms: u64) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = inner
            .records
            .iter_mut()
            .find(|record| record.session_id == session_id && record.turn_id == turn_id)
        {
            if existing.turn_duration_ms.is_none() {
                existing.turn_duration_ms = Some(duration_ms);
            }
            return;
        }

        if inner
            .pending_turn_durations
            .iter()
            .any(|(sid, tid, _)| sid == session_id && tid == turn_id)
        {
            return;
        }

        if inner.pending_turn_durations.len() >= inner.limit {
            inner.pending_turn_durations.pop_front();
        }
        inner.pending_turn_durations.push_back((
            session_id.to_owned(),
            turn_id.to_owned(),
            duration_ms,
        ));
    }

    pub(crate) fn snapshot(
        &self,
        server_instance_id: &str,
        session_id: Option<&str>,
        turn_id: Option<&str>,
    ) -> CodexTokenUsageDiagnosticsSnapshot {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let turns = inner
            .records
            .iter()
            .filter(|record| {
                session_id.is_none_or(|filter| record.session_id == filter)
                    && turn_id.is_none_or(|filter| record.turn_id == filter)
            })
            .cloned()
            .collect();
        CodexTokenUsageDiagnosticsSnapshot {
            server_instance_id: server_instance_id.to_owned(),
            limit: inner.limit,
            retained_turns: inner.records.len(),
            evicted_turns: inner.evicted_turns,
            unmatched_events: inner.unmatched_events,
            malformed_events: inner.malformed_events,
            reset_on_restart: true,
            turns,
        }
    }
}

fn take_pending_turn_duration(
    inner: &mut CodexTokenUsageDiagnosticsInner,
    session_id: &str,
    turn_id: &str,
) -> Option<u64> {
    let index = inner
        .pending_turn_durations
        .iter()
        .position(|(sid, tid, _)| sid == session_id && tid == turn_id)?;
    inner
        .pending_turn_durations
        .remove(index)
        .map(|(_, _, duration_ms)| duration_ms)
}

fn parse_optional_non_negative_u64(
    map: &serde_json::Map<String, Value>,
    camel_key: &str,
    snake_key: &str,
) -> Result<Option<u64>, ()> {
    let Some(value) = map.get(camel_key).or_else(|| map.get(snake_key)) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    value.as_u64().map(Some).ok_or(())
}

/// Parses per-turn token usage from a Codex `thread/tokenUsage/updated`
/// JSON-RPC notification.
///
/// Strictly reads `tokenUsage.last` (never falling back to thread-cumulative
/// `tokenUsage.total`). Missing or `null` `cachedInputTokens` parses as `None`,
/// distinct from a provider-reported `0` (`Some(0)`).
pub(crate) fn parse_codex_turn_token_usage(message: &Value) -> Option<ParsedCodexTurnTokenUsage> {
    let params = message.get("params")?.as_object()?;
    let token_usage = params
        .get("tokenUsage")
        .or_else(|| params.get("token_usage"))?
        .as_object()?;
    let last = token_usage
        .get("last")
        .or_else(|| token_usage.get("lastTokenUsage"))
        .or_else(|| token_usage.get("last_token_usage"))?
        .as_object()?;

    let input_tokens =
        parse_optional_non_negative_u64(last, "inputTokens", "input_tokens").ok()??;
    let cached_input_tokens =
        parse_optional_non_negative_u64(last, "cachedInputTokens", "cached_input_tokens").ok()?;
    let cache_write_input_tokens =
        parse_optional_non_negative_u64(last, "cacheWriteInputTokens", "cache_write_input_tokens")
            .ok()?;
    let output_tokens =
        parse_optional_non_negative_u64(last, "outputTokens", "output_tokens").ok()?;
    let reasoning_output_tokens =
        parse_optional_non_negative_u64(last, "reasoningOutputTokens", "reasoning_output_tokens")
            .ok()?;
    let total_tokens = parse_optional_non_negative_u64(last, "totalTokens", "total_tokens").ok()?;
    let model_context_window =
        parse_optional_non_negative_u64(token_usage, "modelContextWindow", "model_context_window")
            .ok()?;

    Some(ParsedCodexTurnTokenUsage {
        input_tokens,
        cached_input_tokens,
        cache_write_input_tokens,
        output_tokens,
        reasoning_output_tokens,
        total_tokens,
        model_context_window,
    })
}

/// Extracts and validates an explicit turn id on a `thread/tokenUsage/updated`
/// notification using the same pointer precedence as `shared_codex_event_turn_id`.
///
/// Returns `Ok(Some(id))` when a non-empty turn id is present, `Ok(None)` when
/// absent or `null`, and `Err(())` when explicitly present with an empty or
/// non-string value (or when `params` is not a JSON object).
fn explicit_token_usage_turn_id<'a>(message: &'a Value) -> Result<Option<&'a str>, ()> {
    if !message.get("params").is_some_and(Value::is_object) {
        return Err(());
    }
    const TURN_ID_POINTERS: [&str; 5] = [
        "/params/msg/turn_id",
        "/params/turnId",
        "/params/turn_id",
        "/params/id",
        "/params/turn/id",
    ];
    let mut saw_invalid = false;
    for pointer in TURN_ID_POINTERS {
        match message.pointer(pointer) {
            None | Some(Value::Null) => continue,
            Some(Value::String(raw)) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    saw_invalid = true;
                    continue;
                }
                return Ok(Some(trimmed));
            }
            Some(_) => {
                saw_invalid = true;
            }
        }
    }
    if saw_invalid { Err(()) } else { Ok(None) }
}

/// Records a session-matched Codex `thread/tokenUsage/updated` notification
/// into `state.codex_token_usage`.
///
/// Requires an explicit non-blank turn id rather than inheriting the active or
/// last completed turn, so a late ID-less notification for a prior turn cannot
/// overwrite a successor turn's usage on the same thread.
pub(crate) fn record_shared_codex_token_usage(
    state: &AppState,
    session_id: &str,
    session_thread_id: Option<&str>,
    event_thread_id: Option<&str>,
    message: &Value,
) {
    let event_thread_id = event_thread_id.map(str::trim).filter(|id| !id.is_empty());
    let session_thread_id = session_thread_id.map(str::trim).filter(|id| !id.is_empty());
    if let (Some(session_thread), Some(incoming_thread)) = (session_thread_id, event_thread_id) {
        if session_thread != incoming_thread {
            state.codex_token_usage.note_unmatched_event();
            return;
        }
    }

    let resolved_turn_id = match explicit_token_usage_turn_id(message) {
        Ok(Some(turn_id)) => turn_id,
        Ok(None) => {
            state.codex_token_usage.note_unmatched_event();
            return;
        }
        Err(()) => {
            state.codex_token_usage.note_malformed_event();
            return;
        }
    };

    let Some(parsed) = parse_codex_turn_token_usage(message) else {
        state.codex_token_usage.note_malformed_event();
        return;
    };

    let resolved_thread_id = event_thread_id.or(session_thread_id);
    state.codex_token_usage.record_turn_usage(
        session_id,
        resolved_thread_id,
        resolved_turn_id,
        parsed,
    );
}

fn normalize_optional_filter(label: &str, raw: Option<String>) -> Result<Option<String>, ApiError> {
    match raw {
        None => Ok(None),
        Some(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Err(ApiError::bad_request(format!(
                    "{label} query parameter must not be empty"
                )))
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
    }
}

/// Passive, bounded diagnostics snapshot of per-turn Codex token usage.
/// Never locks `StateInner`, never reads SQLite, and never retains prompts.
pub(crate) async fn get_codex_token_usage_diagnostics(
    State(state): State<AppState>,
    query: Result<Query<CodexTokenUsageQuery>, QueryRejection>,
) -> Result<Json<CodexTokenUsageDiagnosticsSnapshot>, ApiError> {
    let Query(query) =
        query.map_err(|rejection| api_query_rejection("Codex token usage query", rejection))?;
    let session_id = normalize_optional_filter("sessionId", query.session_id)?;
    let turn_id = normalize_optional_filter("turnId", query.turn_id)?;
    Ok(Json(state.codex_token_usage.snapshot(
        &state.server_instance_id,
        session_id.as_deref(),
        turn_id.as_deref(),
    )))
}
