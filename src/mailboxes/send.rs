// The session side of sending a mailbox message. Owns
// `ensure_mailbox_session_active`, which rejoins a live session's stale
// participant rows before it uses its mailboxes, and the AppState append
// paths (standalone and native namespace, with or without test-request
// custody) that store a message and wake its recipient. Does not own the
// append transaction (store_append.rs) or queueing the wake
// (wake_queue.rs). New file, split from mailboxes.rs.

use crate::federation_delivery::federation_delivery_conflict;
use crate::federation_mailbox_namespace::{
    NativeMailboxNamespace, native_sender_has_domain_intent,
};
use crate::mailbox_relay_store::relay_store_error;
use crate::mailbox_test_request_custody::MailboxTestSendCustody;
use crate::mailboxes::api::mailbox_api_error;
use crate::mailboxes::{MailboxAppendInput, MailboxAppendReceipt, SendMailboxMessageRequest};
use crate::state::AppState;
use crate::wire::ApiError;
use anyhow::Result;

impl AppState {
    /// Rejoins stale mailbox participant rows for a live local root session.
    ///
    /// `left_at` is deletion-owned state. Older send-time liveness probes
    /// could set it after a transient classification miss, so every ordinary
    /// mailbox interaction repairs those historical rows after validating
    /// the current in-memory session. The second validation closes the race
    /// with deletion or any other transition that makes the session ineligible;
    /// every failed revalidation restores `left_at`.
    pub(crate) fn ensure_mailbox_session_active(
        &self,
        session_id: &str,
    ) -> std::result::Result<(), ApiError> {
        let validate = || {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner
                .find_session_index(session_id)
                .ok_or_else(|| ApiError::not_found("session not found"))?;
            let record = &inner.sessions[index];
            if record.hidden
                || !record.is_local_session()
                || record.session.parent_delegation_id.is_some()
                || inner
                    .find_delegation_index_by_child_session_id(session_id)
                    .is_some()
            {
                return Err(ApiError::bad_request(
                    "mailbox participant must be a local root session",
                ));
            }
            Ok(())
        };

        validate()?;
        let reactivated_rows = self
            .mailbox_store
            .reactivate_session_rows(session_id)
            .map_err(mailbox_api_error)?;
        if let Err(err) = validate() {
            if let Err(mark_err) = self
                .mailbox_store
                .restore_reactivated_session_rows(session_id, &reactivated_rows)
            {
                eprintln!(
                    "mailbox cleanup> failed restoring reactivated participant markers for \
                     `{session_id}` after concurrent recovery: {mark_err:#}"
                );
            }
            return Err(err);
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn append_mailbox_message_and_notify(
        &self,
        sender_session_id: &str,
        request: SendMailboxMessageRequest,
    ) -> std::result::Result<MailboxAppendReceipt, ApiError> {
        self.append_native_mailbox_message_and_notify(
            sender_session_id,
            request,
            NativeMailboxNamespace::Standalone,
        )
    }

    #[cfg(test)]
    pub(crate) fn append_native_mailbox_message_and_notify(
        &self,
        sender_session_id: &str,
        request: SendMailboxMessageRequest,
        namespace: NativeMailboxNamespace,
    ) -> std::result::Result<MailboxAppendReceipt, ApiError> {
        self.append_native_mailbox_message_with_test_custody(
            sender_session_id,
            request,
            namespace,
            None,
        )
    }

    pub(crate) fn append_native_mailbox_message_with_test_custody(
        &self,
        sender_session_id: &str,
        request: SendMailboxMessageRequest,
        namespace: NativeMailboxNamespace,
        custody: Option<MailboxTestSendCustody>,
    ) -> Result<MailboxAppendReceipt, ApiError> {
        let custody = custody
            .map(|captured| {
                let recipient = self
                    .native_mailbox_relay_descriptor(&request.target_session_id)?
                    .principal;
                captured.for_recipient(&recipient)
            })
            .transpose()?;
        if request
            .class
            .as_deref()
            .is_some_and(|class| class != "routine")
        {
            return Err(ApiError::bad_request(
                "durable mailboxes currently support only class `routine`; STOP/urgent delivery is not active",
            ));
        }
        let (sender_name, target_name) =
            self.mailbox_peer_names(sender_session_id, &request.target_session_id)?;
        let creations = self
            .native_mailbox_creations([sender_session_id, &request.target_session_id], namespace)?;
        self.ensure_mailbox_session_active(sender_session_id)?;
        self.ensure_mailbox_session_active(&request.target_session_id)?;
        let input = MailboxAppendInput {
            sender_session_id: sender_session_id.to_owned(),
            sender_name: sender_name.clone(),
            target_session_id: request.target_session_id.clone(),
            target_name,
            body: request.message,
            idempotency_key: request.idempotency_key,
            topic: request.topic,
            state_stamp: request.state_stamp,
        };
        let appended = self
            .mailbox_store
            .append_with_test_request_custody(
                &input,
                custody.as_ref().map(|captured| &captured.payload),
                custody
                    .as_ref()
                    .and_then(|captured| captured.sender_scope.as_ref()),
                || {
                    let guard = self.authorize_native_mailbox(
                        [sender_session_id, &input.target_session_id],
                        &creations,
                        namespace,
                    )?;
                    if let Some(captured) = &custody {
                        captured
                            .validate_locked(&guard, sender_session_id)
                            .map_err(|error| relay_store_error(&error.message))?;
                    }
                    Ok(guard)
                },
                |transaction, _| {
                    if matches!(namespace, NativeMailboxNamespace::Local)
                        && native_sender_has_domain_intent(
                            transaction,
                            sender_session_id,
                            &creations[0],
                            &input.idempotency_key,
                        )?
                    {
                        return Err(federation_delivery_conflict());
                    }
                    Ok(())
                },
            )
            .map_err(mailbox_api_error)?;
        self.finish_mailbox_append_and_notify(
            sender_session_id,
            &input.target_session_id,
            &input,
            appended,
            custody.is_some(),
        )
    }
}
