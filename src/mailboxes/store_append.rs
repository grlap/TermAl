// Appending a message to a mailbox: the idempotency lookup, the append
// transaction under each delivery policy, with a relay or with
// test-request custody, and the append of a delegation review result.
// Does not own input validation and row helpers (store_rows.rs) or what
// happens to the message's notification afterwards (store_delivery.rs).
// New file, split from mailboxes.rs.

#[cfg(test)]
use crate::federation::delivery::federation_delivery_test_cut;
use crate::federation::delivery::{
    FederationDelivery, federation_delivery_check_central, federation_delivery_commit_central,
};
use crate::federation::mailbox::native_sender_has_relay_intent;
use crate::federation::registry::FederationPeerSnapshot;
use crate::mailbox_relay::{
    MailboxRelayAppend, check_mailbox_relay_home, commit_mailbox_relay_append,
    mailbox_relay_store_id, relay_store_error,
};
use crate::mailbox_test_request::{
    MailboxTestPayload, MailboxTestSenderScope, create_causal_pending,
    validate_mailbox_test_payload, validate_mailbox_test_sender_scope,
};
use crate::mailboxes::store_rows::{
    begin_mailbox_write, mailbox_message_for_idempotency_key, mailbox_participant_key,
    mailbox_processed_through, mailbox_sqlite_write_error, upsert_mailbox_participant,
    validate_mailbox_append_input, validate_mailbox_append_shape,
};
use crate::mailboxes::{
    MailboxAppendInput, MailboxAppendReceipt, MailboxAppendResult,
    MailboxDispatchFinalizationGuard, MailboxIdempotencyRecord, MailboxStore,
    MailboxStoreErrorKind, mailbox_store_error,
};
use anyhow::{Context, Result, anyhow};
use std::sync::atomic::Ordering;
use std::time::Duration;
use uuid::Uuid;

impl MailboxStore {
    pub(crate) fn append_delegation_review_result(
        &self,
        input: &MailboxAppendInput,
    ) -> Result<MailboxAppendResult> {
        let _recovery_guard = self
            .delegation_review_recovery_guard
            .lock()
            .expect("delegation review recovery guard mutex poisoned");
        let result = self.append_with_delivery_policy_inner(
            input,
            None,
            None,
            || Ok(()),
            |_, _| Ok(()),
            true,
        );
        #[cfg(test)]
        if let Some(hook) = self
            .before_review_result_generation_bump
            .lock()
            .expect("before_review_result_generation_bump mutex poisoned")
            .take()
        {
            hook();
        }
        self.delegation_review_result_generation
            .fetch_add(1, Ordering::AcqRel);
        result
    }

    pub(crate) fn read_idempotent_message(
        &self,
        sender_session_id: &str,
        idempotency_key: &str,
    ) -> Result<Option<MailboxIdempotencyRecord>> {
        let connection = self.connection()?;
        mailbox_message_for_idempotency_key(&connection, sender_session_id, idempotency_key)
    }

    #[cfg(test)]
    pub(crate) fn append(&self, input: &MailboxAppendInput) -> Result<MailboxAppendResult> {
        self.append_authorized(input, || Ok(()))
    }

    #[cfg(test)]
    pub(crate) fn append_authorized<G>(
        &self,
        input: &MailboxAppendInput,
        authorize: impl FnOnce() -> Result<G>,
    ) -> Result<MailboxAppendResult> {
        self.append_with_delivery(input, None, authorize)
    }

    #[cfg(test)]
    pub(crate) fn append_with_delivery<G>(
        &self,
        input: &MailboxAppendInput,
        delivery: Option<&FederationDelivery>,
        authorize: impl FnOnce() -> Result<G>,
    ) -> Result<MailboxAppendResult> {
        self.append_with_delivery_and_relay(input, delivery, None, authorize)
    }

    #[cfg(test)]
    fn append_with_delivery_and_relay<G>(
        &self,
        input: &MailboxAppendInput,
        delivery: Option<&FederationDelivery>,
        relay: Option<(&MailboxRelayAppend, &FederationPeerSnapshot)>,
        authorize: impl FnOnce() -> Result<G>,
    ) -> Result<MailboxAppendResult> {
        self.append_with_delivery_policy(input, delivery, relay, authorize, |_, _| Ok(()))
    }

    pub(crate) fn append_with_delivery_policy<G>(
        &self,
        input: &MailboxAppendInput,
        delivery: Option<&FederationDelivery>,
        relay: Option<(&MailboxRelayAppend, &FederationPeerSnapshot)>,
        authorize: impl FnOnce() -> Result<G>,
        after_authorize: impl FnOnce(&rusqlite::Transaction<'_>, &G) -> Result<()>,
    ) -> Result<MailboxAppendResult> {
        self.append_with_delivery_policy_inner(
            input,
            delivery,
            relay,
            authorize,
            after_authorize,
            false,
        )
    }

    pub(crate) fn append_with_delivery_policy_inner<G>(
        &self,
        input: &MailboxAppendInput,
        delivery: Option<&FederationDelivery>,
        relay: Option<(&MailboxRelayAppend, &FederationPeerSnapshot)>,
        authorize: impl FnOnce() -> Result<G>,
        after_authorize: impl FnOnce(&rusqlite::Transaction<'_>, &G) -> Result<()>,
        internal_review: bool,
    ) -> Result<MailboxAppendResult> {
        self.append_with_test_request_custody_inner(
            input,
            delivery,
            relay,
            authorize,
            after_authorize,
            internal_review,
            relay.and_then(|(append, _)| append.test_request.as_ref()),
            None,
        )
    }

    pub(crate) fn append_with_test_request_custody<G>(
        &self,
        input: &MailboxAppendInput,
        payload: Option<&MailboxTestPayload>,
        scope: Option<&MailboxTestSenderScope>,
        authorize: impl FnOnce() -> Result<G>,
        after_authorize: impl FnOnce(&rusqlite::Transaction<'_>, &G) -> Result<()>,
    ) -> Result<MailboxAppendResult> {
        self.append_with_test_request_custody_inner(
            input,
            None,
            None,
            authorize,
            after_authorize,
            false,
            payload,
            scope,
        )
    }

    fn append_with_test_request_custody_inner<G>(
        &self,
        input: &MailboxAppendInput,
        delivery: Option<&FederationDelivery>,
        relay: Option<(&MailboxRelayAppend, &FederationPeerSnapshot)>,
        authorize: impl FnOnce() -> Result<G>,
        after_authorize: impl FnOnce(&rusqlite::Transaction<'_>, &G) -> Result<()>,
        internal_review: bool,
        test_request: Option<&MailboxTestPayload>,
        test_request_scope: Option<&MailboxTestSenderScope>,
    ) -> Result<MailboxAppendResult> {
        if test_request.is_none() && test_request_scope.is_some() {
            return Err(relay_store_error(
                "sender scope has no retained test request",
            ));
        }
        if let Some(scope) = test_request_scope {
            validate_mailbox_test_sender_scope(scope)
                .map_err(|error| relay_store_error(&error.message))?;
        }
        if let Some(payload) = test_request {
            validate_mailbox_test_payload(payload)
                .map_err(|error| relay_store_error(&error.message))?;
            if payload.request_send_key != input.idempotency_key {
                return Err(relay_store_error(
                    "test-request custody belongs to another send key",
                ));
            }
        }
        if internal_review {
            validate_mailbox_append_shape(input)?;
        } else {
            validate_mailbox_append_input(input)?;
        }
        if let Some((relay, _)) = relay {
            if relay
                .input()
                .map_err(|error| relay_store_error(&error.message))?
                != *input
            {
                return Err(relay_store_error("native relay append input changed"));
            }
        }
        let write_guard = if delivery.is_some() || relay.is_some() {
            self.lock_writer_with_budget("waiting to begin mailbox append", Duration::from_secs(2))?
        } else {
            self.lock_writer("waiting to begin mailbox append")?
        };
        let mut connection = self.connection()?;
        let transaction = begin_mailbox_write(&mut connection, "beginning mailbox append")?;
        if relay.is_none()
            && native_sender_has_relay_intent(
                &transaction,
                &input.sender_session_id,
                &input.idempotency_key,
            )?
        {
            return Err(relay_store_error(
                "idempotency key belongs to a native relay send; no standalone fallback",
            ));
        }
        if let Some((relay, _)) = relay {
            check_mailbox_relay_home(&transaction, relay)?;
        }
        if let Some(delivery) = delivery {
            federation_delivery_check_central(&transaction, delivery)?;
        }

        if let Some(existing) = mailbox_message_for_idempotency_key(
            &transaction,
            &input.sender_session_id,
            &input.idempotency_key,
        )? {
            if existing.target_session_id != input.target_session_id
                || existing.test_request.as_ref() != test_request
                || existing.test_request_scope.as_ref() != test_request_scope
                || existing.body != input.body
                || existing.topic != input.topic
                || existing.state_stamp != input.state_stamp
            {
                return Err(mailbox_store_error(
                    MailboxStoreErrorKind::Conflict,
                    format!(
                        "idempotency key `{}` was already used for a different mailbox message",
                        input.idempotency_key
                    ),
                ));
            }
            let sender_processed_through = mailbox_processed_through(
                &transaction,
                &existing.mailbox_id,
                &input.sender_session_id,
            )?;
            if let Some(delivery) = delivery {
                federation_delivery_commit_central(
                    &transaction,
                    delivery,
                    &existing.message_id,
                    existing.sequence,
                )?;
            }
            if let Some((relay, peer)) = relay {
                commit_mailbox_relay_append(
                    &transaction,
                    relay,
                    peer,
                    &existing.mailbox_id,
                    &existing.message_id,
                    existing.sequence,
                    existing.unread_depth_at_append,
                )?;
            }
            let authority = authorize()?;
            // A retry cannot revoke a wake authorized by the original append.
            transaction.commit().map_err(|err| {
                mailbox_sqlite_write_error("finishing duplicate mailbox lookup", err)
            })?;
            // Lock order: a duplicate may wait on dispatch finalization only after
            // releasing both SQLite resources and the shared writer-admission guard.
            drop(authority);
            drop(connection);
            drop(write_guard);
            let notification_disposition = match existing.dispatch_outcome {
                // Domain receipts describe commitment, not the later wake.
                _ if delivery.is_some() || relay.is_some() => "durableButNotWoken".to_owned(),
                Some(dispatch_outcome) => dispatch_outcome,
                None => self.wait_for_final_dispatch_outcome(&existing.message_id)?,
            };
            return Ok(MailboxAppendResult {
                receipt: MailboxAppendReceipt {
                    notification_cause: None,
                    mailbox_id: existing.mailbox_id,
                    message_id: existing.message_id,
                    sequence: existing.sequence,
                    unread_depth: existing.unread_depth_at_append,
                    notification_disposition,
                    duplicate: true,
                    sender_processed_through,
                    sender_cursor_advanced: false,
                    receipt_note: None,
                },
                finalization: None,
            });
        }

        let now = chrono::Utc::now().to_rfc3339();
        let participant_key =
            mailbox_participant_key(&input.sender_session_id, &input.target_session_id);
        let mailbox_id = match transaction.query_row(
            "SELECT id FROM mailboxes WHERE participant_key = ?1",
            rusqlite::params![&participant_key],
            |row| row.get::<_, String>(0),
        ) {
            Ok(id) => id,
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                let id = format!("mailbox-{}", Uuid::new_v4());
                transaction
                    .execute(
                        "INSERT INTO mailboxes(id, participant_key, created_at, next_sequence)
                         VALUES(?1, ?2, ?3, 1)",
                        rusqlite::params![&id, &participant_key, &now],
                    )
                    .context("failed to create mailbox")?;
                id
            }
            Err(err) => return Err(err).context("failed to find mailbox"),
        };

        upsert_mailbox_participant(
            &transaction,
            &mailbox_id,
            &input.sender_session_id,
            &input.sender_name,
            &now,
            internal_review,
        )?;
        upsert_mailbox_participant(
            &transaction,
            &mailbox_id,
            &input.target_session_id,
            &input.target_name,
            &now,
            internal_review,
        )?;

        let sequence = transaction
            .query_row(
                "UPDATE mailboxes
                 SET next_sequence = next_sequence + 1
                 WHERE id = ?1
                 RETURNING next_sequence - 1",
                rusqlite::params![&mailbox_id],
                |row| row.get::<_, u64>(0),
            )
            .context("failed to allocate mailbox sequence")?;
        let message_id = format!("mailbox-message-{}", Uuid::new_v4());
        let notification_disposition = "durableButNotWoken";
        let processed_through = transaction
            .query_row(
                "SELECT processed_through
                 FROM mailbox_participants
                 WHERE mailbox_id = ?1 AND session_id = ?2 AND left_at IS NULL",
                rusqlite::params![&mailbox_id, &input.target_session_id],
                |row| row.get::<_, u64>(0),
            )
            .map_err(|err| match err {
                rusqlite::Error::QueryReturnedNoRows => mailbox_store_error(
                    MailboxStoreErrorKind::Conflict,
                    "target session is a departed mailbox participant",
                ),
                other => anyhow!(other).context("failed to read target mailbox cursor"),
            })?;
        let unread_depth = transaction
            .query_row(
                "SELECT COUNT(*) + 1
                 FROM mailbox_messages
                 WHERE mailbox_id = ?1
                   AND target_session_id = ?2
                   AND sequence > ?3
                   AND (topic IS NULL OR topic NOT GLOB 'delegation-review-*')",
                rusqlite::params![&mailbox_id, &input.target_session_id, processed_through],
                |row| row.get::<_, u64>(0),
            )
            .context("failed to count inbound unread mailbox messages")?;
        transaction
            .execute(
                "INSERT INTO mailbox_messages(
                   id, mailbox_id, sequence, sender_session_id, sender_name,
                   target_session_id, target_name, created_at, class, topic,
                   state_stamp, body, idempotency_key, unread_depth_at_append,
                   notification_disposition, dispatch_outcome, test_request_json, test_request_scope_json
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'routine', ?9, ?10, ?11, ?12, ?13, ?14, NULL, ?15, ?16)",
                rusqlite::params![
                    &message_id,
                    &mailbox_id,
                    sequence,
                    &input.sender_session_id,
                    &input.sender_name,
                    &input.target_session_id,
                    &input.target_name,
                    &now,
                    &input.topic,
                    &input.state_stamp,
                    &input.body,
                    &input.idempotency_key,
                    unread_depth,
                    notification_disposition,
                    test_request.map(serde_json::to_string).transpose()?,
                    test_request_scope.map(serde_json::to_string).transpose()?,
                ],
            )
            .context("failed to append mailbox message")?;
        if let Some(payload) = test_request {
            if payload.requester.native_session_id == input.sender_session_id
                && payload.request_send_key == input.idempotency_key
                && payload.requester.store_id == mailbox_relay_store_id(&transaction)?
            {
                create_causal_pending(
                    &transaction,
                    false,
                    &input.sender_session_id,
                    &input.idempotency_key,
                )?;
            }
        }
        // A participant cannot be "unread" on a message it wrote itself, so
        // the sender's cursor follows its own append — otherwise
        // `unreadCount` (which already excludes own sends) and
        // `processedThrough` (which previously only moved on an explicit ack)
        // disagree, and the natural "ack the sequence I last participated in"
        // call fails CAS with a spurious 409.
        //
        // The `processed_through = sequence - 1` guard is the entire safety
        // property: sequences are dense per mailbox, so the sender's cursor
        // may only follow its own message when it was ALREADY caught up to
        // the message immediately before it. If any peer message is still
        // unread below this one, the guard fails, the cursor stays put, and
        // that peer message cannot be silently consumed by an unrelated send.
        let sender_cursor_advanced = transaction
            .execute(
                "UPDATE mailbox_participants
                 SET processed_through = ?3
                 WHERE mailbox_id = ?1
                   AND session_id = ?2
                   AND left_at IS NULL
                   AND processed_through = ?3 - 1",
                rusqlite::params![&mailbox_id, &input.sender_session_id, sequence],
            )
            .context("failed to advance sender mailbox cursor")?
            == 1;
        // Prepare the receipt in the append transaction: no fallible cursor
        // lookup after commit, and no claim that this snapshot fences later sends.
        let sender_processed_through =
            mailbox_processed_through(&transaction, &mailbox_id, &input.sender_session_id)?;
        if let Some(delivery) = delivery {
            federation_delivery_commit_central(&transaction, delivery, &message_id, sequence)?;
            #[cfg(test)]
            federation_delivery_test_cut("beforeCentralCommit");
        }
        if let Some((relay, peer)) = relay {
            commit_mailbox_relay_append(
                &transaction,
                relay,
                peer,
                &mailbox_id,
                &message_id,
                sequence,
                unread_depth,
            )?;
        }
        let authority = authorize()?;
        after_authorize(&transaction, &authority)?;
        self.register_pending_dispatch_outcome(&message_id);
        let finalization = MailboxDispatchFinalizationGuard {
            dispatch_finalization: self.dispatch_finalization.clone(),
            message_id: message_id.clone(),
        };
        if let Err(err) = transaction.commit() {
            return Err(mailbox_sqlite_write_error("committing mailbox append", err));
        }
        self.continuation_epoch.fetch_add(1, Ordering::SeqCst);
        drop(authority);
        drop(write_guard);

        Ok(MailboxAppendResult {
            receipt: MailboxAppendReceipt {
                notification_cause: None,
                mailbox_id,
                message_id,
                sequence,
                unread_depth,
                notification_disposition: notification_disposition.to_owned(),
                duplicate: false,
                sender_processed_through,
                sender_cursor_advanced,
                receipt_note: None,
            },
            finalization: Some(finalization),
        })
    }
}
