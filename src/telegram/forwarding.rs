/*
Telegram assistant-message forwarding state machine.

Tracks assistant text cursors, chunk retry state, footer delivery, and selected
session baselines for Telegram-originated prompts.
*/

use crate::telegram::clients::{
    TelegramDigestMessageSender, TelegramMessageSender, TelegramPromptClient,
    TelegramSessionFetchMessage, TelegramSessionReader, TelegramSessionStatus,
    termal_error_is_session_not_found,
};
use crate::telegram::digest::{
    edit_or_send_telegram_digest, find_latest_telegram_project_prompt_session,
    find_telegram_project_prompt_session, find_telegram_project_session, remember_telegram_digest,
    telegram_digest_hash,
};
use crate::telegram::messages::chunk_telegram_message_text;
use crate::telegram::runtime::TelegramBotConfig;
use crate::telegram::state::{
    TelegramAssistantForwardingCursor, TelegramBotState, log_telegram_error,
    resolve_telegram_active_project_id,
};
use anyhow::Result;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

pub(crate) const TELEGRAM_ASSISTANT_CHUNK_SEND_FAILURE_LIMIT: usize = 3;

pub(crate) fn telegram_assistant_chunk_skipped_notice(
    chunk_index: usize,
    chunk_count: usize,
    failed_attempts: usize,
) -> String {
    format!(
        "[Telegram skipped assistant reply chunk {}/{} after {} failed delivery attempts.]",
        chunk_index + 1,
        chunk_count,
        failed_attempts
    )
}

/// Syncs Telegram digest.
pub(crate) fn sync_telegram_digest(
    telegram: &impl TelegramDigestMessageSender,
    termal: &impl TelegramPromptClient,
    config: &TelegramBotConfig,
    state: &mut TelegramBotState,
    chat_id: i64,
) -> Result<bool> {
    let (project_id, mut dirty) = resolve_telegram_active_project_id(config, state);
    let digest = termal.get_project_digest(&project_id)?;
    let digest_hash = telegram_digest_hash(&digest, config.public_base_url.as_deref())?;
    if state.last_digest_hash.as_deref() != Some(digest_hash.as_str()) {
        let message_id = edit_or_send_telegram_digest(
            telegram,
            config,
            chat_id,
            state.last_digest_message_id,
            &digest,
        )?;
        if remember_telegram_digest(
            state,
            &digest,
            config.public_base_url.as_deref(),
            message_id,
        )? {
            dirty = true;
        }
    }

    // Forward assistant text on every poll, not only when the compact digest
    // changes. The forwarder has its own id+char-count dedupe, so this catches
    // fresh replies whose truncated digest preview stayed byte-identical.
    let target_session_id = match resolve_telegram_project_prompt_session(
        termal,
        &project_id,
        state,
        config
            .forward_assistant_replies
            .then_some(digest.primary_session_id.as_deref())
            .flatten(),
        config.forward_assistant_replies,
    ) {
        Ok((target_session_id, target_session_dirty)) => {
            dirty |= target_session_dirty;
            target_session_id
        }
        Err(err) => {
            // Digest sync is a background poll: preserve any successful digest
            // send/edit progress even if the auxiliary target lookup fails.
            // Interactive Telegram prompts still propagate this error before
            // sending user text into a session.
            log_telegram_error("failed to resolve Telegram prompt target", &err);
            None
        }
    };

    if config.forward_assistant_replies {
        dirty |= forward_relevant_assistant_messages(
            telegram,
            termal,
            state,
            chat_id,
            target_session_id.as_deref(),
        );
    }

    Ok(dirty)
}

/// Polls only the targeted/armed sessions needed for optional assistant reply
/// forwarding. Unlike the retired digest loop, this never builds a project
/// projection or acquires the global state lock through `/api/projects/...`.
pub(crate) fn sync_telegram_assistant_replies(
    telegram: &impl TelegramMessageSender,
    termal: &impl TelegramSessionReader,
    state: &mut TelegramBotState,
    chat_id: i64,
) -> bool {
    let selected_session_id = state.selected_session_id.clone();
    forward_relevant_assistant_messages(
        telegram,
        termal,
        state,
        chat_id,
        selected_session_id.as_deref(),
    )
}

/// Resolves the Telegram prompt/forwarding target for a project.
///
/// A persisted selected session wins when it is still a visible project-root
/// session; explicit selections are honored even when that session is currently
/// in Error. Stale selections are cleared, including any armed assistant
/// forwarding state, and reported through the dirty flag. If no selected
/// session remains, an optional caller-provided fallback is used when promptable;
/// otherwise the latest promptable project-root session is selected. The
/// production relay passes no digest fallback.
pub(crate) fn resolve_telegram_project_prompt_session(
    termal: &impl TelegramPromptClient,
    project_id: &str,
    state: &mut TelegramBotState,
    fallback_session_id: Option<&str>,
    select_latest_when_missing: bool,
) -> Result<(Option<String>, bool)> {
    let selected_session_id = state.selected_session_id.clone();
    if selected_session_id.is_none() && fallback_session_id.is_none() && !select_latest_when_missing
    {
        return Ok((None, false));
    }

    let sessions = termal.get_state_sessions()?;
    let mut dirty = false;
    if let Some(session_id) = selected_session_id {
        if find_telegram_project_session(&sessions, project_id, &session_id).is_some() {
            return Ok((Some(session_id), false));
        }
        state.selected_session_id = None;
        clear_forward_next_assistant_message_session_id(state, &session_id);
        dirty = true;
    }

    let fallback_session_id = fallback_session_id.and_then(|session_id| {
        find_telegram_project_prompt_session(&sessions, project_id, session_id)
            .map(|session| session.id.clone())
    });
    let fallback_session_id = fallback_session_id.or_else(|| {
        select_latest_when_missing
            .then(|| find_latest_telegram_project_prompt_session(&sessions, project_id))
            .flatten()
            .map(|session| session.id.clone())
    });
    Ok((fallback_session_id, dirty))
}

pub(crate) fn ensure_selected_session_forwarding_baseline(
    termal: &impl TelegramSessionReader,
    state: &mut TelegramBotState,
    session_id: &str,
) -> Result<bool> {
    if is_forward_next_assistant_message_session(state, session_id)
        || state.assistant_forwarding_cursors.contains_key(session_id)
    {
        return Ok(false);
    }
    let plan = prepare_assistant_forwarding_for_telegram_prompt(termal, session_id)?;
    Ok(apply_assistant_forwarding_plan(state, plan))
}

pub(crate) fn forward_relevant_assistant_messages(
    telegram: &impl TelegramMessageSender,
    termal: &impl TelegramSessionReader,
    state: &mut TelegramBotState,
    chat_id: i64,
    target_session_id: Option<&str>,
) -> bool {
    let mut dirty = false;
    // Suppress automatic target forwarding when an armed session either sent
    // visible content or hit a Telegram delivery failure in this poll.
    // Baseline-only state changes should still allow the resolved target
    // session to speak.
    let mut suppress_automatic_target = false;
    let mut checked_session_ids = BTreeSet::new();
    let armed_session_ids = forward_next_assistant_message_session_ids(state);

    for session_id in armed_session_ids {
        checked_session_ids.insert(session_id.clone());
        match forward_new_assistant_message_outcome(telegram, termal, state, chat_id, &session_id) {
            Ok(outcome) => {
                outcome.debug_assert_invariants();
                dirty |= outcome.dirty;
                suppress_automatic_target |=
                    outcome.sent_visible_content || outcome.delivery_failed;
            }
            Err(err) => {
                dirty = true;
                log_telegram_error("failed to forward assistant message", &err);
            }
        }
    }

    if let Some(session_id) = target_session_id
        .filter(|id| !suppress_automatic_target && !checked_session_ids.contains(*id))
    {
        merge_assistant_forward_result(
            &mut dirty,
            forward_new_assistant_message_if_any(telegram, termal, state, chat_id, session_id),
        );
    }

    dirty
}

pub(crate) fn merge_assistant_forward_result(dirty: &mut bool, result: Result<bool>) {
    match result {
        Ok(changed) => *dirty |= changed,
        Err(err) => {
            // `forward_new_assistant_message_if_any` records progress after each
            // successful message send. A later send can fail after mutating the
            // cursor, so persist the partial progress instead of replaying it.
            *dirty = true;
            log_telegram_error("failed to forward assistant message", &err);
        }
    }
}

fn latest_assistant_text_cursor(
    messages: &[TelegramSessionFetchMessage],
) -> Option<(String, usize)> {
    messages.iter().rev().find_map(|message| match message {
        TelegramSessionFetchMessage::Text { id, author, text } if author == "assistant" => {
            Some((id.clone(), text.chars().count()))
        }
        _ => None,
    })
}

pub(crate) fn telegram_assistant_text_hash(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    format!("{:x}", hasher.finalize())
}

pub(crate) fn resolve_assistant_forwarding_cursor(
    state: &TelegramBotState,
    session_id: &str,
) -> TelegramAssistantForwardingCursor {
    state
        .assistant_forwarding_cursors
        .get(session_id)
        .cloned()
        .unwrap_or_default()
}

pub(crate) fn forward_next_assistant_message_session_ids(state: &TelegramBotState) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut session_ids = Vec::new();
    for session_id in &state.forward_next_assistant_message_session_ids {
        if seen.insert(session_id.clone()) {
            session_ids.push(session_id.clone());
        }
    }
    for session_id in state
        .assistant_forwarding_cursors
        .iter()
        .filter_map(|(session_id, cursor)| cursor.footer_pending.then_some(session_id))
        .collect::<BTreeSet<_>>()
    {
        if seen.insert(session_id.to_owned()) {
            session_ids.push(session_id.to_owned());
        }
    }
    session_ids
}

fn is_forward_next_assistant_message_session(state: &TelegramBotState, session_id: &str) -> bool {
    state
        .forward_next_assistant_message_session_ids
        .iter()
        .any(|armed_session_id| armed_session_id == session_id)
}

fn remember_assistant_forwarding_cursor(
    state: &mut TelegramBotState,
    session_id: &str,
    cursor: TelegramAssistantForwardingCursor,
) -> bool {
    let mut changed = false;

    if cursor.is_empty() {
        changed |= state
            .assistant_forwarding_cursors
            .remove(session_id)
            .is_some();
    } else if state.assistant_forwarding_cursors.get(session_id) != Some(&cursor) {
        state
            .assistant_forwarding_cursors
            .insert(session_id.to_owned(), cursor.clone());
        changed = true;
    }

    changed
}

pub(crate) fn remember_assistant_forwarding_footer_pending(
    state: &mut TelegramBotState,
    session_id: &str,
    pending: bool,
) -> bool {
    let mut cursor = state
        .assistant_forwarding_cursors
        .get(session_id)
        .cloned()
        .unwrap_or_default();
    cursor.footer_pending = pending;
    if !pending {
        cursor.failed_chunk_send_attempts = None;
    }
    remember_assistant_forwarding_cursor(state, session_id, cursor)
}

pub(crate) fn clear_forward_next_assistant_message_session_id(
    state: &mut TelegramBotState,
    session_id: &str,
) -> bool {
    let changed = state
        .forward_next_assistant_message_session_ids
        .iter()
        .any(|armed_session_id| armed_session_id == session_id);
    state
        .forward_next_assistant_message_session_ids
        .retain(|armed_session_id| armed_session_id != session_id);
    changed
}

pub(crate) fn arm_forward_next_assistant_message_session_id(
    state: &mut TelegramBotState,
    session_id: &str,
) -> bool {
    if state
        .forward_next_assistant_message_session_ids
        .iter()
        .any(|armed_session_id| armed_session_id == session_id)
    {
        false
    } else {
        state
            .forward_next_assistant_message_session_ids
            .push(session_id.to_owned());
        true
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TelegramAssistantForwardingPlan {
    pub(crate) session_id: String,
    pub(crate) cursor: TelegramAssistantForwardingCursor,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TelegramAssistantForwardingOutcome {
    pub(crate) dirty: bool,
    pub(crate) sent_visible_content: bool,
    delivery_failed: bool,
}

impl TelegramAssistantForwardingOutcome {
    fn debug_assert_invariants(&self) {
        debug_assert!(
            !self.sent_visible_content || self.dirty,
            "visible Telegram forwarding progress must be persisted"
        );
        debug_assert!(
            !self.delivery_failed || self.dirty,
            "Telegram delivery failures must force state persistence"
        );
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TelegramAssistantForwardingCandidate {
    id: String,
    text: String,
    full_text_chars: usize,
    full_text_hash: String,
    text_start_chars: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TelegramAssistantForwardingMessagePlan {
    Stop {
        cursor_to_remember: Option<TelegramAssistantForwardingCursor>,
        clear_forward_next: bool,
    },
    Forward {
        cursor: TelegramAssistantForwardingCursor,
        cursor_to_remember: Option<TelegramAssistantForwardingCursor>,
        candidates: Vec<TelegramAssistantForwardingCandidate>,
        sent_visible_content_from_partial: bool,
    },
}

pub(crate) fn prepare_assistant_forwarding_for_telegram_prompt(
    termal: &impl TelegramSessionReader,
    session_id: &str,
) -> Result<TelegramAssistantForwardingPlan> {
    let response = termal.get_session(session_id)?;
    let latest = latest_assistant_text_cursor(&response.session.messages);
    let cursor = if response
        .session
        .status
        .keeps_telegram_prompt_boundary_open()
    {
        TelegramAssistantForwardingCursor::active_baseline(latest)
    } else {
        TelegramAssistantForwardingCursor::from_latest(latest, false)
    };
    Ok(TelegramAssistantForwardingPlan {
        session_id: session_id.to_owned(),
        cursor,
    })
}

pub(crate) fn apply_assistant_forwarding_plan(
    state: &mut TelegramBotState,
    plan: TelegramAssistantForwardingPlan,
) -> bool {
    apply_assistant_forwarding_baseline(state, &plan.session_id, plan.cursor)
}

fn apply_assistant_forwarding_baseline(
    state: &mut TelegramBotState,
    session_id: &str,
    cursor: TelegramAssistantForwardingCursor,
) -> bool {
    let mut changed = false;
    changed |= remember_assistant_forwarding_cursor(state, session_id, cursor);
    changed |= arm_forward_next_assistant_message_session_id(state, session_id);

    changed
}

#[cfg(test)]
pub(crate) fn arm_assistant_forwarding_for_telegram_prompt(
    termal: &impl TelegramSessionReader,
    state: &mut TelegramBotState,
    session_id: &str,
) -> Result<bool> {
    let plan = prepare_assistant_forwarding_for_telegram_prompt(termal, session_id)?;
    Ok(apply_assistant_forwarding_plan(state, plan))
}

fn build_assistant_forwarding_message_plan(
    status: &TelegramSessionStatus,
    messages: &[TelegramSessionFetchMessage],
    forward_without_existing_baseline: bool,
    mut cursor: TelegramAssistantForwardingCursor,
) -> TelegramAssistantForwardingMessagePlan {
    if forward_without_existing_baseline
        && cursor.baseline_while_active
        && status.keeps_telegram_prompt_boundary_open()
    {
        return TelegramAssistantForwardingMessagePlan::Stop {
            cursor_to_remember: Some(TelegramAssistantForwardingCursor::active_baseline(
                latest_assistant_text_cursor(messages),
            )),
            clear_forward_next: false,
        };
    }

    let session_is_settled = status.can_forward_settled_assistant_text();
    let allow_active_telegram_reply =
        forward_without_existing_baseline && !cursor.baseline_while_active;
    if !session_is_settled && !allow_active_telegram_reply {
        return TelegramAssistantForwardingMessagePlan::Stop {
            cursor_to_remember: None,
            clear_forward_next: false,
        };
    }

    let mut position_of_last = cursor.message_id.as_deref().and_then(|tracked| {
        messages.iter().position(|message| {
            matches!(
                message,
                TelegramSessionFetchMessage::Text { id, author, .. }
                    if id == tracked && author == "assistant"
            )
        })
    });
    let mut cursor_to_remember = None;

    if forward_without_existing_baseline && cursor.baseline_while_active {
        if let Some(pos) = position_of_last {
            // First settled poll after queuing behind a local turn has no
            // stronger turn-boundary signal. If the tracked same message grew
            // before this poll, record its current length as the baseline and
            // wait for later growth or a later assistant message.
            let text_chars = match &messages[pos] {
                TelegramSessionFetchMessage::Text { text, .. } => Some(text.chars().count()),
                _ => None,
            };
            let settled_cursor = TelegramAssistantForwardingCursor {
                baseline_while_active: false,
                resend_if_grown: true,
                sent_chunks: None,
                failed_chunk_send_attempts: None,
                footer_pending: false,
                text_chars,
                text_hash: None,
                text_start_chars: None,
                ..cursor
            };
            if pos + 1 == messages.len() {
                return TelegramAssistantForwardingMessagePlan::Stop {
                    cursor_to_remember: Some(settled_cursor),
                    clear_forward_next: false,
                };
            }
            cursor = settled_cursor.clone();
            cursor_to_remember = Some(settled_cursor);
            position_of_last = Some(pos);
        } else {
            return TelegramAssistantForwardingMessagePlan::Stop {
                cursor_to_remember: Some(TelegramAssistantForwardingCursor::from_latest(
                    latest_assistant_text_cursor(messages),
                    false,
                )),
                clear_forward_next: false,
            };
        }
    }

    // Detect the "previously forwarded message has grown" case. Telegram
    // already received the prefix, so forward only the appended suffix instead
    // of replaying the full message and duplicating content in chat.
    let needs_resend_full = if session_is_settled && cursor.resend_if_grown {
        position_of_last.and_then(|pos| match &messages[pos] {
            TelegramSessionFetchMessage::Text { author, text, .. } if author == "assistant" => {
                let previous_chars = cursor.text_chars?;
                let previous_hash = cursor.text_hash.as_deref()?;
                let current_chars = text.chars().count();
                if current_chars < previous_chars {
                    return Some(pos);
                }
                let comparison_text = if current_chars == previous_chars {
                    text.clone()
                } else {
                    text.chars().take(previous_chars).collect()
                };
                (telegram_assistant_text_hash(&comparison_text) != previous_hash).then_some(pos)
            }
            _ => None,
        })
    } else {
        None
    };

    let needs_resend_truncated =
        if session_is_settled && cursor.resend_if_grown && needs_resend_full.is_none() {
            position_of_last.and_then(|pos| match &messages[pos] {
                TelegramSessionFetchMessage::Text { author, text, .. } if author == "assistant" => {
                    let last_chars = cursor.text_chars;
                    let current_chars = text.chars().count();
                    match last_chars {
                        None => Some(pos),
                        Some(prev) if current_chars > prev => Some(pos),
                        _ => None,
                    }
                }
                _ => None,
            })
        } else {
            None
        };

    // Decide where to start forwarding from. If we have no record OR the
    // recorded id has scrolled off the session, re-baseline against the current
    // latest assistant message instead of replaying old content.
    let needs_baseline = match (cursor.message_id.as_deref(), position_of_last) {
        (_, None) if forward_without_existing_baseline => false,
        (None, _) => true,
        (Some(_), None) => true,
        (Some(_), Some(_)) => false,
    };
    if needs_baseline {
        return TelegramAssistantForwardingMessagePlan::Stop {
            cursor_to_remember: Some(TelegramAssistantForwardingCursor::from_latest(
                latest_assistant_text_cursor(messages),
                false,
            )),
            clear_forward_next: true,
        };
    }

    let partial_message_position = cursor.sent_chunks.and_then(|_| position_of_last);

    // If the prior forward stopped mid-message, restart at that same message
    // and skip only the already-sent chunks below. If the prior forward was
    // truncated, restart at that message's index so it gets re-forwarded as
    // part of the batch. Otherwise start strictly after the last forwarded
    // message.
    let start_index = if let Some(pos) = partial_message_position {
        pos
    } else if let Some(pos) = needs_resend_full {
        pos
    } else if let Some(pos) = needs_resend_truncated {
        pos
    } else if forward_without_existing_baseline && position_of_last.is_none() {
        0
    } else {
        position_of_last.expect("position_of_last is Some when not baselining") + 1
    };
    let candidates: Vec<TelegramAssistantForwardingCandidate> = messages
        .iter()
        .enumerate()
        .skip(start_index)
        .filter_map(|(position, message)| match message {
            TelegramSessionFetchMessage::Text { id, author, text } if author == "assistant" => {
                let full_text_chars = text.chars().count();
                let retry_start_chars = if Some(position) == partial_message_position {
                    cursor.text_start_chars
                } else {
                    None
                };
                let suffix_start_chars = retry_start_chars.or_else(|| {
                    (Some(position) == needs_resend_truncated)
                        .then_some(cursor.text_chars)
                        .flatten()
                });
                let text_to_send = if Some(position) == needs_resend_full {
                    text.clone()
                } else if let Some(start_chars) = suffix_start_chars {
                    text.chars().skip(start_chars).collect()
                } else {
                    text.clone()
                };
                Some(TelegramAssistantForwardingCandidate {
                    id: id.clone(),
                    text: text_to_send,
                    full_text_chars,
                    full_text_hash: telegram_assistant_text_hash(text),
                    text_start_chars: suffix_start_chars,
                })
            }
            _ => None,
        })
        .collect();

    if candidates.is_empty() {
        let clear_forward_next = if forward_without_existing_baseline {
            if status == &TelegramSessionStatus::Approval || cursor.message_id.is_some() {
                // Once a pre-existing turn has been baselined to a concrete
                // assistant message, keep the arm so the next settled assistant
                // reply is forwarded as the Telegram-originated response.
                false
            } else {
                true
            }
        } else {
            false
        };
        return TelegramAssistantForwardingMessagePlan::Stop {
            cursor_to_remember,
            clear_forward_next,
        };
    }

    let sent_visible_content_from_partial = cursor
        .sent_chunks
        .is_some_and(|sent_chunks| sent_chunks > 0);
    TelegramAssistantForwardingMessagePlan::Forward {
        cursor,
        cursor_to_remember,
        candidates,
        sent_visible_content_from_partial,
    }
}

fn complete_assistant_forwarding_cursor(
    candidate: &TelegramAssistantForwardingCandidate,
) -> TelegramAssistantForwardingCursor {
    TelegramAssistantForwardingCursor {
        message_id: Some(candidate.id.clone()),
        text_chars: Some(candidate.full_text_chars),
        text_hash: Some(candidate.full_text_hash.clone()),
        text_start_chars: None,
        resend_if_grown: true,
        sent_chunks: None,
        failed_chunk_send_attempts: None,
        footer_pending: false,
        baseline_while_active: false,
    }
}

/// Forwards every assistant `Text` message that has appeared since
/// the session's last forwarded assistant message id (in
/// chronological order, chunked to Telegram's per-message length
/// limit). Returns `true` when state changed.
///
/// Why every-new-since rather than just the latest: a single agent
/// turn often emits multiple text messages — a "Reading the file…"
/// preamble, the actual content, sometimes a closing summary. If
/// the relay only forwarded the latest, anything that landed
/// before the final message would never reach Telegram (the user
/// would see the closing line but not the actual list/answer).
/// Walking from the last-forwarded id forward and dispatching each
/// message preserves the in-chat ordering and guarantees the user
/// sees what the agent actually said.
///
/// First-run / id-not-found behavior: when the relay starts up
/// fresh (or finds its previously-tracked message id no longer in
/// the session — e.g., the session was reset), it does NOT replay
/// the full transcript. It marks the latest assistant text message
/// as the baseline and only forwards what arrives AFTER that.
/// This avoids spamming Telegram with old history the user already
/// saw in TermAl.
///
/// Why the project digest sent to Telegram is a 3-4 line summary
/// (status / done preview / next-action labels) derived from the
/// session, not the full assistant content: the digest is meant
/// for status + control. For reads that only land in the bubble —
/// bug lists, code samples, design notes — the digest's preview
/// truncates after ~80 chars. Tool messages, command output, and
/// thinking blocks are still deliberately excluded from this
/// forward (Telegram is the wrong format for those); only `Text`
/// messages from `assistant` are forwarded.
///
/// Thin dirty-state wrapper for callers that only need persistence progress.
/// Use `forward_new_assistant_message_outcome` when visible-content forwarding
/// affects control flow, such as digest-primary suppression.
pub(crate) fn forward_new_assistant_message_if_any(
    telegram: &impl TelegramMessageSender,
    termal: &impl TelegramSessionReader,
    state: &mut TelegramBotState,
    chat_id: i64,
    session_id: &str,
) -> Result<bool> {
    let outcome =
        forward_new_assistant_message_outcome(telegram, termal, state, chat_id, session_id)?;
    outcome.debug_assert_invariants();
    Ok(outcome.dirty)
}

pub(crate) fn forward_new_assistant_message_outcome(
    telegram: &impl TelegramMessageSender,
    termal: &impl TelegramSessionReader,
    state: &mut TelegramBotState,
    chat_id: i64,
    session_id: &str,
) -> Result<TelegramAssistantForwardingOutcome> {
    let response = match termal.get_session(session_id) {
        Ok(response) => response,
        Err(err) if termal_error_is_session_not_found(&err, session_id) => {
            // All three references can independently schedule another poll.
            // Remove only this missing session; operational failures still retry.
            let mut dirty = clear_forward_next_assistant_message_session_id(state, session_id);
            dirty |= state
                .assistant_forwarding_cursors
                .remove(session_id)
                .is_some();
            if state.selected_session_id.as_deref() == Some(session_id) {
                state.selected_session_id = None;
                dirty = true;
            }
            log_telegram_error("failed to forward assistant message", &err);
            return Ok(TelegramAssistantForwardingOutcome {
                dirty,
                ..TelegramAssistantForwardingOutcome::default()
            });
        }
        Err(err) => return Err(err),
    };
    let messages = &response.session.messages;

    let forward_without_existing_baseline =
        is_forward_next_assistant_message_session(state, session_id);
    let cursor = resolve_assistant_forwarding_cursor(state, session_id);

    // Assistant forwarding has two active-session modes:
    //
    // - `baseline_while_active=true` means a Telegram prompt was queued behind
    //   an already-active local turn. Until the session settles, every
    //   assistant message may still belong to that older turn, so the cursor is
    //   only a moving baseline and no visible text is sent to Telegram.
    // - `baseline_while_active=false` on an armed session means the Telegram
    //   prompt started from a settled baseline. Active assistant text can be
    //   forwarded because any new message/growth is attributable to that
    //   Telegram-originated prompt.
    //
    // Cursor progress must preserve message id, delivered char count/hash,
    // partial chunk state, and footer state. Once settled, hash divergence
    // triggers a full resend and pure length growth sends only the suffix.
    if forward_without_existing_baseline
        && cursor.baseline_while_active
        && response
            .session
            .status
            .keeps_telegram_prompt_boundary_open()
    {
        return Ok(TelegramAssistantForwardingOutcome {
            dirty: remember_assistant_forwarding_cursor(
                state,
                session_id,
                TelegramAssistantForwardingCursor::active_baseline(latest_assistant_text_cursor(
                    messages,
                )),
            ),
            sent_visible_content: false,
            delivery_failed: false,
        });
    }

    let session_is_settled = response.session.status.can_forward_settled_assistant_text();
    let allow_active_telegram_reply =
        forward_without_existing_baseline && !cursor.baseline_while_active;
    if !session_is_settled && !allow_active_telegram_reply {
        return Ok(TelegramAssistantForwardingOutcome::default());
    }

    let mut sent_visible_content = false;
    let mut pre_forward_dirty = false;
    if cursor.footer_pending {
        if let Err(err) = telegram.send_message(
            chat_id,
            telegram_turn_settled_footer(&response.session.status),
            None,
        ) {
            log_telegram_error("failed to retry assistant message footer", &err);
            return Ok(TelegramAssistantForwardingOutcome {
                dirty: true,
                sent_visible_content: false,
                delivery_failed: true,
            });
        }
        sent_visible_content = true;
        pre_forward_dirty |= remember_assistant_forwarding_footer_pending(state, session_id, false);
    }

    let (mut cursor, to_forward) = match build_assistant_forwarding_message_plan(
        &response.session.status,
        messages,
        forward_without_existing_baseline,
        cursor,
    ) {
        TelegramAssistantForwardingMessagePlan::Stop {
            cursor_to_remember,
            clear_forward_next,
        } => {
            let mut changed = pre_forward_dirty;
            if let Some(cursor) = cursor_to_remember {
                changed |= remember_assistant_forwarding_cursor(state, session_id, cursor);
            }
            if clear_forward_next {
                changed |= clear_forward_next_assistant_message_session_id(state, session_id);
            }
            return Ok(TelegramAssistantForwardingOutcome {
                dirty: changed,
                sent_visible_content,
                delivery_failed: false,
            });
        }
        TelegramAssistantForwardingMessagePlan::Forward {
            cursor,
            cursor_to_remember,
            candidates,
            sent_visible_content_from_partial,
        } => {
            if let Some(cursor_to_remember) = cursor_to_remember {
                pre_forward_dirty |=
                    remember_assistant_forwarding_cursor(state, session_id, cursor_to_remember);
            }
            sent_visible_content |= sent_visible_content_from_partial;
            (cursor, candidates)
        }
    };
    let mut changed = pre_forward_dirty;
    let mut delivery_failed = false;
    for candidate in &to_forward {
        let trimmed = candidate.text.trim();
        // Empty messages still bump the baseline so the next sync
        // doesn't keep re-checking them; they just don't produce a
        // Telegram send.
        if !trimmed.is_empty() {
            let chunks = chunk_telegram_message_text(trimmed);
            let text_chars = candidate.full_text_chars;
            let resume_sent_chunks = if cursor.message_id.as_deref() == Some(candidate.id.as_str())
                && cursor.text_chars == Some(text_chars)
            {
                cursor.sent_chunks.unwrap_or(0).min(chunks.len())
            } else {
                0
            };
            for (chunk_index, chunk) in chunks.iter().enumerate().skip(resume_sent_chunks) {
                if let Err(err) = telegram.send_message(chat_id, chunk, None) {
                    log_telegram_error("failed to forward assistant message", &err);
                    delivery_failed = true;
                    let failed_attempts = if cursor.message_id.as_deref()
                        == Some(candidate.id.as_str())
                        && cursor.text_chars == Some(text_chars)
                        && cursor.sent_chunks == Some(chunk_index)
                    {
                        cursor.failed_chunk_send_attempts.unwrap_or(0) + 1
                    } else {
                        1
                    };
                    let failed_cursor = TelegramAssistantForwardingCursor {
                        message_id: Some(candidate.id.clone()),
                        text_chars: Some(text_chars),
                        text_hash: Some(candidate.full_text_hash.clone()),
                        text_start_chars: candidate.text_start_chars,
                        resend_if_grown: true,
                        sent_chunks: Some(chunk_index),
                        failed_chunk_send_attempts: Some(failed_attempts),
                        footer_pending: false,
                        baseline_while_active: false,
                    };
                    changed |= remember_assistant_forwarding_cursor(
                        state,
                        session_id,
                        failed_cursor.clone(),
                    );

                    if failed_attempts < TELEGRAM_ASSISTANT_CHUNK_SEND_FAILURE_LIMIT {
                        return Ok(TelegramAssistantForwardingOutcome {
                            dirty: true,
                            sent_visible_content,
                            delivery_failed: true,
                        });
                    }

                    let notice = telegram_assistant_chunk_skipped_notice(
                        chunk_index,
                        chunks.len(),
                        failed_attempts,
                    );
                    if let Err(err) = telegram.send_message(chat_id, &notice, None) {
                        log_telegram_error("failed to forward assistant chunk skip notice", &err);
                    } else {
                        sent_visible_content = true;
                    }
                    let sent_chunks = chunk_index + 1;
                    let skipped_cursor = TelegramAssistantForwardingCursor {
                        message_id: Some(candidate.id.clone()),
                        text_chars: Some(text_chars),
                        text_hash: Some(candidate.full_text_hash.clone()),
                        text_start_chars: candidate.text_start_chars,
                        resend_if_grown: true,
                        sent_chunks: Some(sent_chunks),
                        failed_chunk_send_attempts: None,
                        footer_pending: false,
                        baseline_while_active: false,
                    };
                    changed |= remember_assistant_forwarding_cursor(
                        state,
                        session_id,
                        skipped_cursor.clone(),
                    );
                    cursor = skipped_cursor;
                    continue;
                }
                sent_visible_content = true;
                let sent_chunks = chunk_index + 1;
                if sent_chunks < chunks.len() {
                    let chunk_cursor = TelegramAssistantForwardingCursor {
                        message_id: Some(candidate.id.clone()),
                        text_chars: Some(text_chars),
                        text_hash: Some(candidate.full_text_hash.clone()),
                        text_start_chars: candidate.text_start_chars,
                        resend_if_grown: true,
                        sent_chunks: Some(sent_chunks),
                        failed_chunk_send_attempts: None,
                        footer_pending: false,
                        baseline_while_active: false,
                    };
                    changed |= remember_assistant_forwarding_cursor(
                        state,
                        session_id,
                        chunk_cursor.clone(),
                    );
                    cursor = chunk_cursor;
                }
            }
        }
        // Record complete progress per-message so a mid-batch send failure
        // still preserves the messages that DID make it. The chunk loop above
        // records in-flight progress after each successful non-final chunk, so
        // retrying a long message resumes without duplicating delivered chunks.
        // Capture the char count alongside the id so a streaming-then-settled
        // re-send can be detected by length growth.
        let complete_cursor = complete_assistant_forwarding_cursor(candidate);
        changed |= remember_assistant_forwarding_cursor(state, session_id, complete_cursor.clone());
        cursor = complete_cursor;
        changed |= clear_forward_next_assistant_message_session_id(state, session_id);
    }

    // Footer separator: a short marker line that visually closes
    // the forwarded batch in the Telegram chat. Only emitted when
    // the batch actually had user-visible content, so a
    // forward-pass that was all empty/baselining doesn't send a
    // dangling separator. Without this line the user has no easy
    // way to tell "is the agent still typing or done?" while
    // scrolling — the digest message that carries the action
    // buttons already drifted up off-screen by the time the long
    // forwarded reply finishes rendering.
    //
    // The footer text varies by session status (settled label):
    // a generic "turn complete" would be misleading on the
    // `approval` and `error` settled-states, where the agent has
    // stopped but not because the work is done. See
    // `telegram_turn_settled_footer`.
    if sent_visible_content && session_is_settled {
        changed |= remember_assistant_forwarding_footer_pending(state, session_id, true);
        if let Err(err) = telegram.send_message(
            chat_id,
            telegram_turn_settled_footer(&response.session.status),
            None,
        ) {
            log_telegram_error("failed to forward assistant message footer", &err);
            return Ok(TelegramAssistantForwardingOutcome {
                dirty: true,
                sent_visible_content: true,
                delivery_failed: true,
            });
        }
        changed |= remember_assistant_forwarding_footer_pending(state, session_id, false);
    }

    Ok(TelegramAssistantForwardingOutcome {
        dirty: changed,
        sent_visible_content,
        delivery_failed,
    })
}

/// Returns the footer line shown after a settled assistant-message
/// forward batch, varying by session status so the wording matches
/// reality:
///
/// - `idle`     -> "✓ turn complete" (default success case)
/// - `approval` -> "⏸ approval needed" (agent is paused waiting on
///                  the user to approve a tool call; the digest
///                  message above carries the approve/reject
///                  buttons)
/// - `error`    -> "⚠ stopped on error" (agent hit a runtime error
///                  and bailed; the assistant text above usually
///                  contains the error detail)
/// - anything else (forward-compat with future session statuses
///   added to TermAl after the relay was last built) -> the
///   generic "turn complete" so the user still gets a closing
///   marker rather than nothing.
///
/// `active` and `unknown` are intentionally NOT handled here — the caller
/// gates on known settled statuses before invoking this function, so these
/// arms should be unreachable in practice; we map them to the same fallback
/// footer for safety.
pub(crate) fn telegram_turn_settled_footer(status: &TelegramSessionStatus) -> &'static str {
    match status {
        TelegramSessionStatus::Approval => "─────────── ⏸ approval needed ───────────",
        TelegramSessionStatus::Error => "─────────── ⚠ stopped on error ───────────",
        _ => "─────────── ✓ turn complete ───────────",
    }
}

#[cfg(test)]
mod telegram_forwarding_message_plan_tests {
    use super::*;

    fn assistant_message(id: &str, text: &str) -> TelegramSessionFetchMessage {
        TelegramSessionFetchMessage::Text {
            id: id.to_owned(),
            author: "assistant".to_owned(),
            text: text.to_owned(),
        }
    }

    fn user_message(id: &str, text: &str) -> TelegramSessionFetchMessage {
        TelegramSessionFetchMessage::Text {
            id: id.to_owned(),
            author: "you".to_owned(),
            text: text.to_owned(),
        }
    }

    fn candidate_texts(plan: TelegramAssistantForwardingMessagePlan) -> Vec<String> {
        match plan {
            TelegramAssistantForwardingMessagePlan::Forward { candidates, .. } => candidates
                .into_iter()
                .map(|candidate| candidate.text)
                .collect(),
            other => panic!("expected forwarding plan, got {other:?}"),
        }
    }

    #[test]
    fn active_status_keeps_moving_baseline_without_forwarding() {
        let messages = vec![assistant_message("message-1", "Existing local turn grew")];
        let cursor = TelegramAssistantForwardingCursor::active_baseline(Some((
            "message-1".to_owned(),
            "Existing local turn".chars().count(),
        )));

        let plan = build_assistant_forwarding_message_plan(
            &TelegramSessionStatus::Active,
            &messages,
            true,
            cursor,
        );

        let TelegramAssistantForwardingMessagePlan::Stop {
            cursor_to_remember: Some(cursor),
            clear_forward_next,
        } = plan
        else {
            panic!("active baseline should stop forwarding and refresh cursor");
        };
        assert!(!clear_forward_next);
        assert_eq!(cursor.message_id.as_deref(), Some("message-1"));
        assert_eq!(
            cursor.text_chars,
            Some("Existing local turn grew".chars().count())
        );
        assert!(cursor.baseline_while_active);
    }

    #[test]
    fn cold_start_baselines_latest_assistant_without_replay() {
        let messages = vec![
            assistant_message("old-1", "Old answer"),
            user_message("user-1", "Thanks"),
            assistant_message("old-2", "Latest old answer"),
        ];

        let plan = build_assistant_forwarding_message_plan(
            &TelegramSessionStatus::Idle,
            &messages,
            false,
            TelegramAssistantForwardingCursor::default(),
        );

        let TelegramAssistantForwardingMessagePlan::Stop {
            cursor_to_remember: Some(cursor),
            clear_forward_next,
        } = plan
        else {
            panic!("cold start should baseline without forwarding");
        };
        assert!(clear_forward_next);
        assert_eq!(cursor.message_id.as_deref(), Some("old-2"));
        assert_eq!(cursor.text_chars, Some("Latest old answer".chars().count()));
        assert!(!cursor.resend_if_grown);
    }

    #[test]
    fn armed_session_without_prior_assistant_forwards_first_reply() {
        let messages = vec![assistant_message("reply-1", "First Telegram reply")];

        let plan = build_assistant_forwarding_message_plan(
            &TelegramSessionStatus::Idle,
            &messages,
            true,
            TelegramAssistantForwardingCursor::default(),
        );

        assert_eq!(
            candidate_texts(plan),
            vec!["First Telegram reply".to_owned()]
        );
    }

    #[test]
    fn settled_same_message_growth_forwards_only_new_suffix() {
        let prefix = "Already sent.";
        let full_text = format!("{prefix} New suffix.");
        let messages = vec![assistant_message("reply-1", &full_text)];
        let cursor = TelegramAssistantForwardingCursor {
            message_id: Some("reply-1".to_owned()),
            text_chars: Some(prefix.chars().count()),
            text_hash: Some(telegram_assistant_text_hash(prefix)),
            text_start_chars: None,
            resend_if_grown: true,
            sent_chunks: None,
            failed_chunk_send_attempts: None,
            footer_pending: false,
            baseline_while_active: false,
        };

        let plan = build_assistant_forwarding_message_plan(
            &TelegramSessionStatus::Idle,
            &messages,
            false,
            cursor,
        );

        let TelegramAssistantForwardingMessagePlan::Forward { candidates, .. } = plan else {
            panic!("settled growth should produce suffix candidate");
        };
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].text.as_str(), " New suffix.");
        assert_eq!(candidates[0].text_start_chars, Some(prefix.chars().count()));
    }

    #[test]
    fn completed_candidate_cursor_pins_per_message_progress() {
        let candidate = TelegramAssistantForwardingCandidate {
            id: "message-2".to_owned(),
            text: "Second reply".to_owned(),
            full_text_chars: "Second reply".chars().count(),
            full_text_hash: telegram_assistant_text_hash("Second reply"),
            text_start_chars: Some(3),
        };

        let cursor = complete_assistant_forwarding_cursor(&candidate);

        assert_eq!(cursor.message_id.as_deref(), Some("message-2"));
        assert_eq!(cursor.text_chars, Some("Second reply".chars().count()));
        let expected_hash = telegram_assistant_text_hash("Second reply");
        assert_eq!(cursor.text_hash.as_deref(), Some(expected_hash.as_str()));
        assert_eq!(cursor.text_start_chars, None);
        assert!(cursor.resend_if_grown);
        assert_eq!(cursor.sent_chunks, None);
        assert_eq!(cursor.failed_chunk_send_attempts, None);
        assert!(!cursor.footer_pending);
    }
}
