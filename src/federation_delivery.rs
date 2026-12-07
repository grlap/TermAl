// Owns immutable delivery identity and canonical digest version 1.
// Does not resolve aliases, grant authority, or read mailbox content.
// Fixed typed serialization distinguishes absent metadata from empty strings.

use crate::engram_host_adapter::sha256_hex;
use crate::federation_identity::FEDERATION_STALE_AUTHORITY;
use crate::federation_mailbox_protocol::FederationMailboxBinding;
use crate::federation_placement::federation_placement_authority;
use crate::mailboxes::{
    MailboxAppendInput, MailboxStore, MailboxStoreErrorKind, begin_mailbox_write,
    mailbox_api_error, mailbox_store_error, validate_mailbox_append_input,
};
use crate::state::StateInner;
use crate::wire::ApiError;
use anyhow::Result;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct FederationDelivery {
    pub(crate) version: u16,
    pub(crate) sender: FederationMailboxBinding,
    pub(crate) target: FederationMailboxBinding,
    pub(crate) key: String,
    pub(crate) message: String,
    pub(crate) topic: Option<String>,
    pub(crate) state_stamp: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct FederationDeliveryIdentity {
    pub(crate) version: u16,
    pub(crate) sender: FederationMailboxBinding,
    pub(crate) target: FederationMailboxBinding,
    pub(crate) key: String,
}

impl FederationDelivery {
    pub(crate) fn digest(&self) -> String {
        sha256_hex(&serde_json::to_vec(self).expect("typed delivery serializes"))
    }

    pub(crate) fn input(&self, sender_name: String, target_name: String) -> MailboxAppendInput {
        MailboxAppendInput {
            sender_session_id: self.sender.participant_key(),
            target_session_id: self.target.participant_key(),
            sender_name,
            target_name,
            body: self.message.clone(),
            idempotency_key: self.key.clone(),
            topic: self.topic.clone(),
            state_stamp: self.state_stamp.clone(),
        }
    }

    pub(crate) fn validate(&self) -> Result<(), ApiError> {
        self.sender.validate()?;
        self.target.validate()?;
        if self.version != 1 || self.sender.central != self.target.central {
            return Err(ApiError::conflict(FEDERATION_STALE_AUTHORITY));
        }
        validate_mailbox_append_input(&self.input(String::new(), String::new()))
            .map_err(mailbox_api_error)
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static FEDERATION_DELIVERY_TEST_CUT: std::cell::RefCell<Option<(&'static str, Box<dyn FnOnce()>)>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn federation_delivery_test_cut(phase: &str) {
    FEDERATION_DELIVERY_TEST_CUT.with(|cell| {
        let hook = {
            let mut slot = cell.borrow_mut();
            if slot
                .as_ref()
                .is_some_and(|(expected, _)| *expected == phase)
            {
                slot.take()
            } else {
                None
            }
        };
        if let Some((_, hook)) = hook {
            hook();
        }
    });
}

pub(crate) fn federation_delivery_conflict() -> anyhow::Error {
    mailbox_store_error(
        MailboxStoreErrorKind::Conflict,
        "delivery key, captured target or sender namespace conflicts with its retained outcome",
    )
}

pub(crate) fn federation_delivery_check_central(
    connection: &rusqlite::Connection,
    delivery: &FederationDelivery,
) -> Result<()> {
    let sender = delivery.sender.participant_key();
    let retired: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM federation_mailbox_retired_namespaces WHERE sender_session_id=?1)",
        [&sender], |row| row.get(0))?;
    if retired {
        return Err(federation_delivery_conflict());
    }
    let existing: Option<(String, String)> = connection
        .query_row(
            "SELECT canonical_digest,state FROM federation_mailbox_dedup
         WHERE sender_host_id=?1 AND sender_session_id=?2 AND idempotency_key=?3",
            rusqlite::params![delivery.sender.identity.host_id, sender, delivery.key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if existing
        .is_some_and(|(digest, state)| digest != delivery.digest() || state != "homeCommitted")
    {
        return Err(federation_delivery_conflict());
    }
    Ok(())
}

pub(crate) fn federation_delivery_commit_central(
    transaction: &rusqlite::Transaction<'_>,
    delivery: &FederationDelivery,
    message_id: &str,
    sequence: u64,
) -> Result<()> {
    transaction.execute(
        "INSERT INTO federation_mailbox_dedup(sender_host_id,sender_session_id,idempotency_key,
         target_session_id,canonical_digest,state,message_id,sequence)
         VALUES(?1,?2,?3,?4,?5,'homeCommitted',?6,?7)
         ON CONFLICT(sender_host_id,sender_session_id,idempotency_key) DO NOTHING",
        rusqlite::params![
            delivery.sender.identity.host_id,
            delivery.sender.participant_key(),
            delivery.key,
            delivery.target.participant_key(),
            delivery.digest(),
            message_id,
            sequence
        ],
    )?;
    transaction.execute(
        "INSERT INTO federation_mailbox_wake_obligations(message_id,target_session_id,target_binding_json,state)
         VALUES(?1,?2,?3,'pending') ON CONFLICT(message_id) DO NOTHING",
        rusqlite::params![message_id,delivery.target.participant_key(),serde_json::to_string(&delivery.target)?])?;
    Ok(())
}

// Called inside the append transaction after current mailbox authority is
// locked, retaining that lock through COMMIT. A later explicit grant cannot
// turn a routing-only append into previously authorized executor work.
pub(crate) fn settle_routing_only_mailbox_delivery(
    transaction: &rusqlite::Transaction<'_>,
    delivery: &FederationDelivery,
    inner: &StateInner,
) -> Result<bool> {
    if delivery.target.identity.host_id == delivery.target.central.host_id {
        return Ok(false);
    }
    let executable = inner.federation.placements.values().any(|placement| {
        placement.identity == delivery.target.identity
            && placement.placement_generation == delivery.target.placement_generation
            && federation_placement_authority(
                &inner.federation,
                &inner.preferences.federation,
                placement,
            )
    });
    if executable {
        return Ok(false);
    }
    transaction.execute(
        "UPDATE federation_mailbox_wake_obligations SET state='settled'
         WHERE state='pending' AND message_id=(SELECT message_id FROM federation_mailbox_dedup
         WHERE sender_host_id=?1 AND sender_session_id=?2 AND idempotency_key=?3)",
        rusqlite::params![
            delivery.sender.identity.host_id,
            delivery.sender.participant_key(),
            delivery.key
        ],
    )?;
    Ok(true)
}

impl MailboxStore {
    pub(crate) fn refuse_federation_delivery<G>(
        &self,
        delivery: &FederationDelivery,
        authorize: impl FnOnce() -> Result<G>,
    ) -> Result<()> {
        let _writer = self.lock_writer("recording central delivery refusal")?;
        let mut connection = self.connection()?;
        let transaction =
            begin_mailbox_write(&mut connection, "recording central delivery refusal")?;
        let existing: Option<(String, String)> = transaction
            .query_row(
                "SELECT canonical_digest,state FROM federation_mailbox_dedup
             WHERE sender_host_id=?1 AND sender_session_id=?2 AND idempotency_key=?3",
                rusqlite::params![
                    delivery.sender.identity.host_id,
                    delivery.sender.participant_key(),
                    delivery.key
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if existing.is_some_and(|(digest, state)| digest != delivery.digest() || state != "refused")
        {
            return Err(federation_delivery_conflict());
        }
        transaction.execute(
            "INSERT INTO federation_mailbox_dedup(sender_host_id,sender_session_id,idempotency_key,
             target_session_id,canonical_digest,state) VALUES(?1,?2,?3,?4,?5,'refused')
             ON CONFLICT(sender_host_id,sender_session_id,idempotency_key) DO NOTHING",
            rusqlite::params![
                delivery.sender.identity.host_id,
                delivery.sender.participant_key(),
                delivery.key,
                delivery.target.participant_key(),
                delivery.digest()
            ],
        )?;
        #[cfg(test)]
        federation_delivery_test_cut("beforeCentralRefusalCommit");
        let _authority = authorize()?;
        transaction.commit()?;
        Ok(())
    }

    pub(crate) fn cancel_federation_delivery<G>(
        &self,
        delivery: &FederationDelivery,
        authorize: impl FnOnce() -> Result<G>,
    ) -> Result<()> {
        let _writer = self.lock_writer("serializing central delivery cancellation")?;
        let mut connection = self.connection()?;
        let transaction =
            begin_mailbox_write(&mut connection, "serializing central delivery cancellation")?;
        let sender = delivery.sender.participant_key();
        let existing: Option<(String, String)> = transaction
            .query_row(
                "SELECT canonical_digest,state FROM federation_mailbox_dedup
             WHERE sender_host_id=?1 AND sender_session_id=?2 AND idempotency_key=?3",
                rusqlite::params![delivery.sender.identity.host_id, sender, delivery.key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if existing
            .is_some_and(|(digest, state)| digest != delivery.digest() || state != "abandoned")
        {
            return Err(federation_delivery_conflict());
        }
        transaction.execute(
            "INSERT INTO federation_mailbox_dedup(sender_host_id,sender_session_id,idempotency_key,
             target_session_id,canonical_digest,state) VALUES(?1,?2,?3,?4,?5,'abandoned')
             ON CONFLICT(sender_host_id,sender_session_id,idempotency_key) DO NOTHING",
            rusqlite::params![
                delivery.sender.identity.host_id,
                sender,
                delivery.key,
                delivery.target.participant_key(),
                delivery.digest()
            ],
        )?;
        let _authority = authorize()?;
        transaction.commit()?;
        Ok(())
    }
}
