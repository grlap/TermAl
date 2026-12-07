// Shared host coordination teaching, extracted from the Codex managed section.
// Owns protocol text and local-root eligibility, not mailbox operations or wakes.
// docs/features/agent-mailboxes.md is the prose contract mirrored here.

use crate::claude_compact_hook::ClaudeRoleHookDelivery;
use crate::session_runtime::RuntimeToken;
use crate::state::AppState;
pub(crate) const TERMAL_MAILBOX_GUIDANCE: &str = r#"TermAl root coordination; not for delegation children.
Read: termal_read_mailbox; omit afterSequence, save receipt. Reading never acknowledges.
Process bodies in order; reply: termal_send_to_session, stable idempotencyKey; retry identical intent/key.
Ack: termal_acknowledge_mailbox with mailboxId and unchanged receipt after processing the whole page, even after sending. Gap: re-read.
Pages: hasMore/nextAfterSequence. Own sends are returned too. Receipt proves issuance only.
CLI: TERMAL_CLI (PowerShell: & $env:TERMAL_CLI; POSIX: "$TERMAL_CLI").
TERMAL_SESSION_ID / TERMAL_BASE_URL supply identity/URL; never impersonate.
mailbox read --mailbox-id <id> --json (omit --after)
mailbox send --to <id> --message <text> --idempotency-key <key> --json
mailbox acknowledge --mailbox-id <id> --receipt <receipt> --json
mailbox list is discovery only."#;

// A separately bounded addition keeps the original receipt protocol unchanged.
pub(crate) const TERMAL_MAILBOX_COVERAGE_GUIDANCE: &str = "ACK alone never suppresses a queued continuation. For standalone local mailboxes, the host may cover it with an exact read and receipt ACK in the same later active turn, through its boundary, when nothing is unread. Set noContinuation (CLI --no-continuation) on a standalone local receipt acknowledgement only when you have fully handled every message through that receipt, sent every reply they need, and owe no work in a later turn. Never set it when you promised a follow-up, are waiting for a delegation, evaluator or gate result that will not arrive as mail, or have not read the whole page. It covers only that mailbox and receipt boundary; a later message, including a reply you await, re-arms the wake. Numeric ACK cannot carry it. For native relay and central-domain mailboxes, ACK the unchanged receipt without the flag and keep the owed continuation.";

pub(crate) const TERMAL_MAILBOX_WAKE_GUIDANCE: &str = "Routing-only domain mail is saved without waking its recipient unless a current explicit executor grant authorizes that wake. Automatic domain participation grants no executor wake. For new routine native mail, use the exact local native session ID or host:<host UUID>::<native session ID> from the session listing's name, where the direct authenticated pair and current native authority exist. A canonical domain ID in the listing is not a native-wake promise; otherwise coordinate an existing authorized relay channel. Never switch routes or mint a new intent to replay unresolved mail: retries keep the original message, key and route. A later grant does not change an earlier delivery decision. durableButNotWoken alone does not establish a missed wake; read the receipt's exact messageId with termal_read_mailbox_message for current status.";

pub(crate) fn render_termal_host_guidance() -> String {
    format!(
        "TermAl host guidance\n{TERMAL_MAILBOX_GUIDANCE}\n{TERMAL_MAILBOX_COVERAGE_GUIDANCE}\n{TERMAL_MAILBOX_WAKE_GUIDANCE}"
    )
}

/// Check live ownership at the injection boundary, not a cached agent label.
/// Shared Codex homes also carry this text, whose first line excludes children.
pub(crate) fn termal_root_mailbox_guidance(state: &AppState, session_id: &str) -> Option<String> {
    let inner = state.inner.lock().expect("state mutex poisoned");
    let index = inner.find_session_index(session_id)?;
    let record = &inner.sessions[index];
    (!record.hidden && record.is_local_session() && record.session.parent_delegation_id.is_none())
        .then(render_termal_host_guidance)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InFlightSessionRoleNotice {
    pub(crate) role: Option<String>,
    pub(crate) turn_generation: u64,
    pub(crate) compaction_epoch: u64,
    pub(crate) previous_delivered_role: Option<Option<String>>,
    pub(crate) previous_compaction_refresh_pending: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingClaudeRoleHookTurn {
    pub(crate) turn_generation: u64,
    pub(crate) notice: Option<String>,
    pub(crate) delivery: ClaudeRoleHookDelivery,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AcknowledgedSessionRoleNotice {
    pub(crate) turn_generation: u64,
    pub(crate) compaction_epoch: u64,
    pub(crate) previous_delivered_role: Option<Option<String>>,
    pub(crate) previous_compaction_refresh_pending: bool,
    pub(crate) delivered_via_hook: bool,
    pub(crate) hook_turn: Option<PendingClaudeRoleHookTurn>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SessionRoleNoticeState {
    pub(crate) delivered_role: Option<Option<String>>,
    pub(crate) compaction_refresh_pending: bool,
    pub(crate) compaction_epoch: u64,
    pub(crate) settled_turn_generation: u64,
    pub(crate) in_flight: Option<InFlightSessionRoleNotice>,
    pub(crate) pending_claude_hook_turn: Option<PendingClaudeRoleHookTurn>,
    pub(crate) last_acknowledged: Option<AcknowledgedSessionRoleNotice>,
}

impl SessionRoleNoticeState {
    pub(crate) fn mark_compaction_refresh(&mut self) {
        self.compaction_refresh_pending = true;
        self.compaction_epoch = self.compaction_epoch.wrapping_add(1);
    }

    pub(crate) fn clear_in_flight(&mut self) {
        self.in_flight = None;
        self.pending_claude_hook_turn = None;
    }

    pub(crate) fn reset_for_new_runtime(&mut self) {
        self.delivered_role = None;
        self.compaction_refresh_pending = false;
        self.in_flight = None;
        self.pending_claude_hook_turn = None;
        self.last_acknowledged = None;
    }

    /// Preserves `delivered_role` when the next runtime will resume the same
    /// external conversation/thread, so a role clear across a runtime restart
    /// still emits `Session role cleared`, while re-announcing an active role.
    /// An unsettled clear (`Some(Some(prev)) -> Some(None)`) rolls back to the
    /// prior nonempty role so an uncertain/uncompleted clear is never silently
    /// dropped on resume. An unsettled set/update keeps its nonempty
    /// `delivered_role` (with `compaction_refresh_pending = true`), so both a
    /// subsequent clear and a same-role resume stay accurate even if the
    /// provider already accepted the interrupted turn.
    pub(crate) fn prepare_for_resumed_runtime(&mut self) {
        if let Some(ack) = self.last_acknowledged.take() {
            if matches!(self.delivered_role, Some(None))
                && matches!(ack.previous_delivered_role, Some(Some(_)))
            {
                self.delivered_role = ack.previous_delivered_role;
            }
        }
        self.compaction_refresh_pending = true;
        self.in_flight = None;
        self.pending_claude_hook_turn = None;
    }

    /// Returns the role that will be effective once `prepare_for_resumed_runtime`
    /// runs for a pending runtime reset on a resumable conversation.
    pub(crate) fn effective_delivered_for_resumed_runtime(&self) -> Option<&Option<String>> {
        match (&self.delivered_role, self.last_acknowledged.as_ref()) {
            (Some(None), Some(ack)) if matches!(ack.previous_delivered_role, Some(Some(_))) => {
                ack.previous_delivered_role.as_ref()
            }
            _ => self.delivered_role.as_ref(),
        }
    }

    /// Marks the turn's role-notice acknowledgement (and any earlier turn's
    /// acknowledgement) as settled once the provider completes a turn cleanly.
    pub(crate) fn confirm_settled_turn(&mut self, turn_generation: u64) {
        self.settled_turn_generation = self.settled_turn_generation.max(turn_generation);
        if self
            .last_acknowledged
            .as_ref()
            .is_some_and(|ack| ack.turn_generation <= turn_generation)
        {
            self.last_acknowledged = None;
        }
    }

    pub(crate) fn acknowledge_delivery(&mut self, active_turn_generation: u64) {
        if self
            .in_flight
            .as_ref()
            .is_some_and(|pending| pending.turn_generation == active_turn_generation)
        {
            if let Some(pending) = self.in_flight.take() {
                self.delivered_role = Some(pending.role);
                if pending.compaction_epoch == self.compaction_epoch {
                    self.compaction_refresh_pending = false;
                }
                self.last_acknowledged = (pending.turn_generation > self.settled_turn_generation)
                    .then_some(AcknowledgedSessionRoleNotice {
                        turn_generation: pending.turn_generation,
                        compaction_epoch: pending.compaction_epoch,
                        previous_delivered_role: pending.previous_delivered_role,
                        previous_compaction_refresh_pending: pending
                            .previous_compaction_refresh_pending,
                        delivered_via_hook: false,
                        hook_turn: None,
                    });
            }
        }
    }

    pub(crate) fn rollback_for_unsent_turn(&mut self, turn_generation: u64) {
        if self
            .in_flight
            .as_ref()
            .is_some_and(|pending| pending.turn_generation == turn_generation)
        {
            self.in_flight = None;
        }
        if self
            .pending_claude_hook_turn
            .as_ref()
            .is_some_and(|pending| pending.turn_generation == turn_generation)
        {
            self.pending_claude_hook_turn = None;
        }
        if self
            .last_acknowledged
            .as_ref()
            .is_some_and(|ack| ack.turn_generation == turn_generation)
        {
            if let Some(ack) = self.last_acknowledged.take() {
                self.delivered_role = ack.previous_delivered_role;
                self.compaction_refresh_pending =
                    self.compaction_refresh_pending || ack.previous_compaction_refresh_pending;
            }
        }
    }

    /// Rolls back a hook-delivered acknowledgement before a Claude transient
    /// retry (`RetryLastPrompt`) so the retried attempt re-delivers the exact
    /// snapshotted hook context without affecting inline-prefixed turns.
    pub(crate) fn rollback_hook_for_claude_retry(&mut self, turn_generation: u64) {
        if self
            .last_acknowledged
            .as_ref()
            .is_some_and(|ack| ack.turn_generation == turn_generation && ack.delivered_via_hook)
        {
            if let Some(ack) = self.last_acknowledged.take() {
                self.delivered_role = ack.previous_delivered_role;
                self.compaction_refresh_pending =
                    self.compaction_refresh_pending || ack.previous_compaction_refresh_pending;
                self.pending_claude_hook_turn = ack.hook_turn;
            }
        }
    }

    /// Commits a role notice (or first-turn unset-role baseline) for Claude's
    /// `UserPromptSubmit` hook atomically before the writer flushes the hook
    /// response (via `try_acknowledge_claude_role_hook_before_write`); write
    /// failure or cancellation rolls it back via `rollback_hook_for_claude_retry`.
    pub(crate) fn acknowledge_hook_delivery(&mut self, delivery: &ClaudeRoleHookDelivery) {
        if !self
            .pending_claude_hook_turn
            .as_ref()
            .is_some_and(|pending| pending.turn_generation == delivery.turn_generation)
        {
            return;
        }
        let hook_turn = self.pending_claude_hook_turn.take();
        self.delivered_role = Some(delivery.role.clone());
        if delivery.compaction_epoch == self.compaction_epoch {
            self.compaction_refresh_pending = false;
        }
        self.last_acknowledged = (delivery.turn_generation > self.settled_turn_generation)
            .then_some(AcknowledgedSessionRoleNotice {
                turn_generation: delivery.turn_generation,
                compaction_epoch: delivery.compaction_epoch,
                previous_delivered_role: delivery.previous_delivered_role.clone(),
                previous_compaction_refresh_pending: delivery.previous_compaction_refresh_pending,
                delivered_via_hook: true,
                hook_turn,
            });
    }
}

/// Concise host-context role line delivered on the first turn of a runtime (when
/// a role is set), on the next turn after a live role set, update, or clear,
/// and after context compaction when a role is set.
/// Emits nothing when no role is set at startup or when the role has not changed
/// and no compaction refresh is pending.
pub(crate) fn format_session_role_notice(
    delivered: Option<&Option<String>>,
    current: Option<&str>,
    compaction_refresh_pending: bool,
) -> Option<String> {
    match (delivered, current) {
        (None, None) => None,
        (None, Some(role)) => Some(format!("[TermAl] Session role: {role}")),
        (Some(prev), curr) if prev.as_deref() == curr => compaction_refresh_pending
            .then(|| curr.map(|role| format!("[TermAl] Session role: {role}")))
            .flatten(),
        (Some(None), Some(role)) => Some(format!("[TermAl] Session role updated: {role}")),
        (Some(Some(prev)), Some(role)) => Some(format!(
            "[TermAl] Session role updated: {role} (was: {prev})"
        )),
        (Some(Some(prev)), None) => Some(format!("[TermAl] Session role cleared (was: {prev})")),
        (Some(None), None) => None,
    }
}

impl AppState {
    /// Prepares the snapshotted Claude `UserPromptSubmit` role-hook delivery
    /// only for an active hook-owned turn (a Claude slash-leading prompt whose
    /// delivery path was assigned to the hook at dispatch time). Ordinary
    /// inline turns never own a hook delivery, even if session settings change
    /// between handoff acknowledgement and the `UserPromptSubmit` callback.
    pub(crate) fn prepare_claude_role_hook_delivery(
        &self,
        session_id: &str,
        token: &RuntimeToken,
    ) -> Option<(Option<String>, ClaudeRoleHookDelivery)> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner.find_session_index(session_id)?;
        let record = &inner.sessions[index];
        if record.runtime.runtime_token().as_ref() != Some(token)
            || record.hidden
            || !record.is_local_session()
            || record.session.parent_delegation_id.is_some()
        {
            return None;
        }
        let pending = record
            .session_role_notice
            .pending_claude_hook_turn
            .as_ref()
            .filter(|pending| pending.turn_generation == record.active_turn_generation)?;
        Some((pending.notice.clone(), pending.delivery.clone()))
    }

    /// Atomically validates and commits a snapshotted Claude `UserPromptSubmit`
    /// role-hook delivery before the writer flushes `HookResponse` to Claude's
    /// stdin. Committing happens-before the pipe write guarantees that if
    /// Claude completes the turn and TermAl drains a queued successor before
    /// `finish_claude_hook_write` runs, the successor already observes the
    /// updated `delivered_role` and turn settlement confirms it cleanly.
    /// Write failure or cancellation during write rolls back the unsettled
    /// acknowledgement via `rollback_session_role_notice_for_claude_retry`.
    pub(crate) fn try_acknowledge_claude_role_hook_before_write(
        &self,
        session_id: &str,
        token: &RuntimeToken,
        delivery: &ClaudeRoleHookDelivery,
    ) -> bool {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return false;
        };
        let record = &mut inner.sessions[index];
        let is_current = record.runtime.runtime_token().as_ref() == Some(token)
            && record.active_turn_generation == delivery.turn_generation
            && record
                .session_role_notice
                .pending_claude_hook_turn
                .as_ref()
                .is_some_and(|pending| pending.turn_generation == delivery.turn_generation);
        if !is_current {
            return false;
        }
        record
            .session_role_notice
            .acknowledge_hook_delivery(delivery);
        true
    }

    pub(crate) fn rollback_session_role_notice_for_claude_retry(
        &self,
        session_id: &str,
        token: &RuntimeToken,
        turn_generation: u64,
    ) {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return;
        };
        let record = &mut inner.sessions[index];
        if record.runtime.runtime_token().as_ref() != Some(token) {
            return;
        }
        record
            .session_role_notice
            .rollback_hook_for_claude_retry(turn_generation);
    }
}

#[cfg(test)]
impl AppState {
    pub(crate) fn acknowledge_session_role_notice_delivery(
        &self,
        session_id: &str,
        active_turn_generation: u64,
    ) {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return;
        };
        inner.sessions[index]
            .session_role_notice
            .acknowledge_delivery(active_turn_generation);
    }
}
