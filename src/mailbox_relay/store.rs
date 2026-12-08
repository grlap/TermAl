// Home-owned relay membership, atomic append/wake, and metadata-only sender pins.
// Does not choose a host, authorize a caller, mirror bodies, or send network traffic.

use crate::federation_delivery::federation_delivery_conflict;
use crate::federation_identity::FederationPeerSnapshot;
use crate::federation_mailbox_namespace::native_sender_has_domain_intent;
use crate::mailbox_relay::dispatch::validate_mailbox_relay_wake_peer;
use crate::mailbox_relay::protocol::{
    MAILBOX_RELAY_VERSION, MailboxRelayAppend, MailboxRelayConversation, MailboxRelayPrincipal,
    MailboxRelayWake, mailbox_relay_uuid, same_mailbox_relay_enrollment, valid_mailbox_relay_id,
    valid_mailbox_relay_name,
};
use crate::mailbox_relay::schema::mailbox_relay_store_id;
use crate::mailbox_test_request_custody::{
    MailboxTestSenderScope, mailbox_test_scope_from_row, validate_mailbox_test_sender_scope,
};
use crate::mailbox_test_request_pending::create_causal_pending;
use crate::mailboxes::{
    MailboxAppendReceipt, MailboxAppendResult, MailboxStore, MailboxStoreErrorKind,
    begin_mailbox_write, mailbox_message_for_idempotency_key, mailbox_store_error,
};
use crate::turns::stamp_now;
use anyhow::Result;
use rusqlite::OptionalExtension;
use std::time::Duration;

pub(crate) const MAILBOX_RELAY_CONVERSATIONS_SQL: &str = "SELECT conversation_json FROM mailbox_relay_associations \
     UNION \
     SELECT conversation_json FROM mailbox_relay_intents WHERE receipt_json IS NULL";

pub(crate) const MAILBOX_RELAY_PENDING_INTENT_CAPACITY_REACHED_SQL: &str = "SELECT EXISTS(SELECT 1 FROM mailbox_relay_intents WHERE receipt_json IS NULL LIMIT 1 OFFSET 1023)";

pub(crate) fn relay_store_error(message: &str) -> anyhow::Error {
    mailbox_store_error(MailboxStoreErrorKind::Conflict, message)
}

pub(crate) fn check_mailbox_relay_home(
    connection: &rusqlite::Connection,
    relay: &MailboxRelayAppend,
) -> Result<()> {
    relay
        .input()
        .map_err(|error| relay_store_error(&error.message))?;
    if relay.conversation.home.store_id != mailbox_relay_store_id(connection)? {
        return Err(relay_store_error(
            "mailbox relay home store changed; original request remains pinned",
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i64)]
pub(crate) enum HomeMailboxRelayWakeFormat {
    Legacy = 0,
    Unselected = 1,
    ConfirmedOrdinary = 2,
}

impl TryFrom<i64> for HomeMailboxRelayWakeFormat {
    type Error = anyhow::Error;

    fn try_from(value: i64) -> Result<Self> {
        match value {
            0 => Ok(Self::Legacy),
            1 => Ok(Self::Unselected),
            2 => Ok(Self::ConfirmedOrdinary),
            _ => Err(relay_store_error("invalid native home wake format")),
        }
    }
}

pub(crate) fn commit_mailbox_relay_append(
    connection: &rusqlite::Connection,
    relay: &MailboxRelayAppend,
    peer: &FederationPeerSnapshot,
    mailbox_id: &str,
    message_id: &str,
    sequence: u64,
    unread_count: u64,
) -> Result<()> {
    check_mailbox_relay_home(connection, relay)?;
    let mut names = [String::new(), String::new()];
    for (index, principal) in relay.conversation.participants.iter().enumerate() {
        names[index] = if principal == &relay.sender {
            relay.sender_name.clone()
        } else {
            relay.target_name.clone()
        };
    }
    remember_mailbox_relay_association(connection, &relay.conversation, mailbox_id, &names)?;
    let wake = MailboxRelayWake {
        version: MAILBOX_RELAY_VERSION,
        conversation: relay.conversation.clone(),
        sender: relay.sender.clone(),
        target: relay.target.clone(),
        mailbox_id: mailbox_id.to_owned(),
        message_id: message_id.to_owned(),
        sequence,
        unread_count,
        sender_name: relay.sender_name.clone(),
        topic: relay.topic.clone(),
    };
    wake.validate()
        .map_err(|error| relay_store_error(&error.message))?;
    validate_mailbox_relay_wake_peer(&wake, peer, true)?;
    let existing: Option<String> = connection
        .query_row(
            "SELECT peer_json FROM mailbox_relay_wakes WHERE message_id=?1",
            [message_id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(original) = &existing {
        let original: FederationPeerSnapshot = serde_json::from_str(original)?;
        if !same_mailbox_relay_enrollment(&original, peer) {
            return Err(relay_store_error(
                "native relay wake enrollment changed; original obligation remains held",
            ));
        }
    } else {
        let pending: u64 = connection.query_row(
            "SELECT count(*) FROM mailbox_relay_wakes WHERE delivered=0",
            [],
            |row| row.get(0),
        )?;
        if pending >= 4096 {
            return Err(mailbox_store_error(
                MailboxStoreErrorKind::Capacity,
                "native relay pending wake capacity reached",
            ));
        }
    }
    let format = if wake.target.host != wake.conversation.home.host && relay.test_request.is_none()
    {
        HomeMailboxRelayWakeFormat::Unselected
    } else {
        HomeMailboxRelayWakeFormat::Legacy
    };
    connection.execute(
        "INSERT INTO mailbox_relay_wakes(message_id,record_version,mailbox_id,principal_key,through_sequence,wake_json,peer_json,home_wake_format)
         VALUES(?1,1,?2,?3,?4,?5,?6,?7) ON CONFLICT(message_id) DO NOTHING",
        rusqlite::params![message_id, mailbox_id, relay.target.participant_key(), sequence, serde_json::to_string(&wake)?,serde_json::to_string(peer)?,format as i64],
    )?;
    Ok(())
}

fn remember_mailbox_relay_association(
    connection: &rusqlite::Connection,
    conversation: &MailboxRelayConversation,
    mailbox_id: &str,
    names: &[String; 2],
) -> Result<()> {
    conversation
        .validate()
        .map_err(|error| relay_store_error(&error.message))?;
    if !valid_mailbox_relay_id(mailbox_id)
        || names.iter().any(|name| !valid_mailbox_relay_name(name))
    {
        return Err(relay_store_error("invalid relay association"));
    }
    let pair = conversation.pair_key();
    let prior: Option<(String, String)> = connection
        .query_row(
            "SELECT mailbox_id,conversation_json FROM mailbox_relay_associations WHERE pair_key=?1",
            [&pair],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((existing_mailbox, json)) = prior {
        let existing: MailboxRelayConversation = serde_json::from_str(&json)?;
        if existing_mailbox != mailbox_id || existing != *conversation {
            return Err(relay_store_error(
                "relay conversation already has a different immutable home association",
            ));
        }
        return Ok(());
    }
    connection.execute(
        "INSERT INTO mailbox_relay_associations(pair_key,record_version,mailbox_id,conversation_json,names_json) VALUES(?1,1,?2,?3,?4)",
        rusqlite::params![pair, mailbox_id,serde_json::to_string(conversation)?,serde_json::to_string(names)?],
    )?;
    Ok(())
}

impl MailboxStore {
    /// Check only canonical metadata, under the same store snapshot as the
    /// message. Participant keys include both complete native identities.
    pub(crate) fn relay_wake_is_ordinary(&self, wake: &MailboxRelayWake) -> Result<bool> {
        let connection = self.connection()?;
        let read = connection.unchecked_transaction()?;
        if mailbox_relay_store_id(&read)? != wake.conversation.home.store_id {
            return Ok(false);
        }
        Ok(read
            .query_row(
                "SELECT test_request_json IS NULL FROM mailbox_messages
                 WHERE id=?1 AND mailbox_id=?2 AND sequence=?3
                   AND sender_session_id=?4 AND target_session_id=?5",
                rusqlite::params![
                    wake.message_id,
                    wake.mailbox_id,
                    wake.sequence,
                    wake.sender.participant_key(),
                    wake.target.participant_key(),
                ],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(false))
    }

    /// Persist the choice before the first send. A concurrent worker or
    /// a retired obligation cannot be sent using this worker's stale choice.
    pub(crate) fn select_home_mailbox_relay_wake_format(
        &self,
        message_id: &str,
        original: &str,
        confirm_ordinary: bool,
    ) -> Result<()> {
        let format = if confirm_ordinary {
            HomeMailboxRelayWakeFormat::ConfirmedOrdinary
        } else {
            HomeMailboxRelayWakeFormat::Legacy
        };
        let _writer = self
            .lock_writer_with_budget("selecting native home wake format", Duration::from_secs(2))?;
        let connection = self.connection()?;
        if connection.execute(
            "UPDATE mailbox_relay_wakes SET home_wake_format=?1
             WHERE message_id=?2 AND wake_json=?3 AND delivered=0 AND home_wake_format=?4",
            rusqlite::params![
                format as i64,
                message_id,
                original,
                HomeMailboxRelayWakeFormat::Unselected as i64
            ],
        )? != 1
        {
            return Err(relay_store_error(
                "native home wake changed while selecting its format",
            ));
        }
        Ok(())
    }

    pub(crate) fn mailbox_relay_intent(
        &self,
        owner: &str,
        key: &str,
    ) -> Result<Option<(MailboxRelayConversation, FederationPeerSnapshot, String)>> {
        let connection = self.connection()?;
        let row:Option<(String,String,String)>=connection.query_row(
            "SELECT conversation_json,peer_json,requested_target FROM mailbox_relay_intents WHERE owner_session_id=?1 AND idempotency_key=?2",
            rusqlite::params![owner,key],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?))).optional()?;
        row.map(|(conversation, peer, target)| {
            Ok((
                serde_json::from_str(&conversation)?,
                serde_json::from_str(&peer)?,
                target,
            ))
        })
        .transpose()
    }

    pub(crate) fn mailbox_relay_conversations(
        &self,
        actor: &MailboxRelayPrincipal,
    ) -> Result<Vec<MailboxRelayConversation>> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(MAILBOX_RELAY_CONVERSATIONS_SQL)?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        let mut conversations = Vec::new();
        for row in rows {
            let conversation: MailboxRelayConversation = serde_json::from_str(&row?)?;
            conversation
                .validate()
                .map_err(|error| relay_store_error(&error.message))?;
            if conversation.participants.contains(actor) {
                conversations.push(conversation);
            }
        }
        Ok(conversations)
    }

    pub(crate) fn append_mailbox_relay<G>(
        &self,
        relay: &MailboxRelayAppend,
        peer: &FederationPeerSnapshot,
        authorize: impl FnOnce() -> Result<G>,
        authorize_new: impl FnOnce(&G) -> Result<()>,
    ) -> Result<MailboxAppendReceipt> {
        let input = relay
            .input()
            .map_err(|error| relay_store_error(&error.message))?;
        // Current ownership fences apply to both branches. Readiness for a new
        // admission must not reinterpret an already committed exact retry.
        let appended = self.append_with_delivery_policy(
            &input,
            None,
            Some((relay, peer)),
            authorize,
            |_, authority| authorize_new(authority),
        )?;
        let MailboxAppendResult {
            receipt,
            finalization,
        } = appended;
        drop(finalization);
        Ok(receipt)
    }

    pub(crate) fn mailbox_relay_association(
        &self,
        actor: &MailboxRelayPrincipal,
        mailbox_id: &str,
    ) -> Result<Option<MailboxRelayConversation>> {
        actor
            .validate()
            .map_err(|error| relay_store_error(&error.message))?;
        let connection = self.connection()?;
        let stored: Option<String> = connection
            .query_row(
                "SELECT conversation_json FROM mailbox_relay_associations WHERE mailbox_id=?1",
                [mailbox_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(json) = stored else {
            return Ok(None);
        };
        let conversation: MailboxRelayConversation = serde_json::from_str(&json)?;
        conversation.require_member(actor).map_err(|_| {
            mailbox_store_error(
                MailboxStoreErrorKind::NotFound,
                "native mailbox association not found",
            )
        })?;
        Ok(Some(conversation))
    }

    pub(crate) fn has_native_relay_mailbox_participant(
        &self,
        actor: &MailboxRelayPrincipal,
        mailbox_id: &str,
    ) -> Result<bool> {
        Ok(self.connection()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM mailbox_participants \
             WHERE mailbox_id=?1 AND session_id=?2 AND left_at IS NULL)",
            rusqlite::params![mailbox_id, actor.participant_key()],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn remember_mailbox_relay<G>(
        &self,
        conversation: &MailboxRelayConversation,
        mailbox_id: &str,
        names: &[String; 2],
        authorize: impl FnOnce() -> Result<G>,
    ) -> Result<()> {
        let _writer =
            self.lock_writer_with_budget("retaining native relay home", Duration::from_secs(2))?;
        let mut connection = self.connection()?;
        let transaction = begin_mailbox_write(&mut connection, "retaining native relay home")?;
        remember_mailbox_relay_association(&transaction, conversation, mailbox_id, names)?;
        #[cfg(test)]
        {
            let before_authorize = self
                .before_relay_association_authorize
                .lock()
                .expect("relay association observer mutex poisoned")
                .take();
            if let Some(before_authorize) = before_authorize {
                before_authorize();
            }
        }
        let _authority = authorize()?;
        transaction.commit()?;
        Ok(())
    }

    pub(crate) fn pin_mailbox_relay<G>(
        &self,
        relay: &MailboxRelayAppend,
        peer: &FederationPeerSnapshot,
        authorize: impl FnOnce() -> Result<G>,
    ) -> Result<Option<MailboxAppendReceipt>> {
        self.pin_mailbox_relay_with_test_scope(relay, peer, None, authorize)
    }

    pub(crate) fn pin_mailbox_relay_with_test_scope<G>(
        &self,
        relay: &MailboxRelayAppend,
        peer: &FederationPeerSnapshot,
        scope: Option<&MailboxTestSenderScope>,
        authorize: impl FnOnce() -> Result<G>,
    ) -> Result<Option<MailboxAppendReceipt>> {
        if relay.test_request.is_none() && scope.is_some() {
            return Err(relay_store_error(
                "sender scope has no retained test request",
            ));
        }
        if let Some(scope) = scope {
            validate_mailbox_test_sender_scope(scope)
                .map_err(|error| relay_store_error(&error.message))?;
        }
        let digest = relay
            .digest()
            .map_err(|error| relay_store_error(&error.message))?;
        peer.validate()
            .map_err(|error| relay_store_error(&error.message))?;
        if peer.central != relay.conversation.home.host
            || relay.sender.host != peer.local
            || !relay
                .conversation
                .participants
                .iter()
                .any(|actor| actor.host == peer.local)
            || !relay
                .conversation
                .participants
                .iter()
                .any(|actor| actor.host == peer.peer)
        {
            return Err(relay_store_error(
                "relay intent peer does not match its native participants/home",
            ));
        }
        let _writer =
            self.lock_writer_with_budget("pinning native relay send", Duration::from_secs(2))?;
        let mut connection = self.connection()?;
        let transaction = begin_mailbox_write(&mut connection, "pinning native relay send")?;
        if relay.sender.store_id != mailbox_relay_store_id(&transaction)? {
            return Err(relay_store_error("native relay origin store changed"));
        }
        if mailbox_message_for_idempotency_key(
            &transaction,
            &relay.sender.native_session_id,
            &relay.idempotency_key,
        )?
        .is_some()
        {
            return Err(relay_store_error(
                "idempotency key belongs to an existing standalone mailbox send; no relay fallback",
            ));
        }
        if native_sender_has_domain_intent(
            &transaction,
            &relay.sender.native_session_id,
            &relay.sender.native_creation_id,
            &relay.idempotency_key,
        )? {
            return Err(federation_delivery_conflict());
        }
        let sender = relay.sender.participant_key();
        let existing: Option<(String,String,String,Option<String>,String,Option<MailboxTestSenderScope>)> = transaction.query_row(
            "SELECT request_digest,conversation_json,peer_json,receipt_json,sender_key,test_request_scope_json FROM mailbox_relay_intents WHERE owner_session_id=?1 AND idempotency_key=?2",
            rusqlite::params![relay.sender.native_session_id,relay.idempotency_key],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,mailbox_test_scope_from_row(row,5)?)),
        ).optional()?;
        let receipt = if let Some((
            stored_digest,
            json,
            stored_peer,
            receipt,
            stored_sender,
            stored_scope,
        )) = existing
        {
            let conversation: MailboxRelayConversation = serde_json::from_str(&json)?;
            let stored_peer: FederationPeerSnapshot = serde_json::from_str(&stored_peer)?;
            if stored_sender != sender
                || stored_scope.as_ref() != scope
                || stored_digest != digest
                || conversation != relay.conversation
                || !same_mailbox_relay_enrollment(&stored_peer, peer)
            {
                return Err(relay_store_error(
                    "relay idempotency key is pinned to its original payload, native identities and home; reconcile rather than retarget",
                ));
            }
            receipt
                .map(|json| serde_json::from_str(&json))
                .transpose()?
        } else {
            let at_capacity: bool = transaction.query_row(
                MAILBOX_RELAY_PENDING_INTENT_CAPACITY_REACHED_SQL,
                [],
                |row| row.get(0),
            )?;
            if at_capacity {
                return Err(mailbox_store_error(
                    MailboxStoreErrorKind::Capacity,
                    "native relay pending intent capacity reached",
                ));
            }
            transaction.execute(
                "INSERT INTO mailbox_relay_intents(sender_key,owner_session_id,idempotency_key,record_version,request_digest,conversation_json,peer_json,created_at,requested_target,test_request_json,test_request_scope_json)
                 VALUES(?1,?2,?3,1,?4,?5,?6,?7,?8,?9,?10)",
                rusqlite::params![sender,relay.sender.native_session_id,relay.idempotency_key,digest,serde_json::to_string(&relay.conversation)?,serde_json::to_string(peer)?,stamp_now(),relay.requested_target,relay.test_request.as_ref().map(serde_json::to_string).transpose()?,scope.map(serde_json::to_string).transpose()?],
            )?;
            if relay.test_request.is_some() {
                create_causal_pending(
                    &transaction,
                    true,
                    &relay.sender.native_session_id,
                    &relay.idempotency_key,
                )?;
            }
            None
        };
        let _authority = authorize()?;
        transaction.commit()?;
        Ok(receipt)
    }

    pub(crate) fn settle_mailbox_relay<G>(
        &self,
        relay: &MailboxRelayAppend,
        receipt: &MailboxAppendReceipt,
        authorize: impl FnOnce() -> Result<G>,
    ) -> Result<()> {
        if !valid_mailbox_relay_id(&receipt.mailbox_id)
            || receipt.sequence == 0
            || !receipt
                .message_id
                .strip_prefix("mailbox-message-")
                .is_some_and(mailbox_relay_uuid)
        {
            return Err(relay_store_error(
                "invalid native relay append receipt; outcome remains unknown",
            ));
        }
        let digest = relay
            .digest()
            .map_err(|error| relay_store_error(&error.message))?;
        let _writer =
            self.lock_writer_with_budget("retaining native relay outcome", Duration::from_secs(2))?;
        let mut connection = self.connection()?;
        let transaction = begin_mailbox_write(&mut connection, "retaining native relay outcome")?;
        let (stored,prior): (String,Option<String>) = transaction.query_row(
            "SELECT request_digest,receipt_json FROM mailbox_relay_intents WHERE sender_key=?1 AND idempotency_key=?2",
            rusqlite::params![relay.sender.participant_key(),relay.idempotency_key],|row|Ok((row.get(0)?,row.get(1)?)),
        )?;
        if stored != digest {
            return Err(relay_store_error(
                "native relay outcome does not match the pinned request",
            ));
        }
        if let Some(json) = prior {
            let prior: MailboxAppendReceipt = serde_json::from_str(&json)?;
            if prior.mailbox_id != receipt.mailbox_id
                || prior.message_id != receipt.message_id
                || prior.sequence != receipt.sequence
            {
                return Err(relay_store_error("native relay append outcome changed"));
            }
        } else {
            transaction.execute("UPDATE mailbox_relay_intents SET receipt_json=?3 WHERE sender_key=?1 AND idempotency_key=?2 AND receipt_json IS NULL",
                rusqlite::params![relay.sender.participant_key(),relay.idempotency_key,serde_json::to_string(receipt)?])?;
        }
        let names = relay.conversation.participants.clone().map(|principal| {
            if principal == relay.sender {
                relay.sender_name.clone()
            } else {
                relay.target_name.clone()
            }
        });
        remember_mailbox_relay_association(
            &transaction,
            &relay.conversation,
            &receipt.mailbox_id,
            &names,
        )?;
        let _authority = authorize()?;
        transaction.commit()?;
        Ok(())
    }
}
