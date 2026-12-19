// Immutable enrollment evidence and current authority for metadata-only relay
// wake promotion/provider admission. History access has a separate authority.

use crate::federation::executor::{
    FederationExecutorWakeSignal, federation_satellite_central_current_locked,
};
use crate::federation::link::{FederationLinkLease, FederationLinkState, federation_stale_link};
use crate::federation::mailbox::{FederationMailboxAdmission, federation_mailbox_root_locked};
use crate::federation::registry::{
    FederationMembershipState, FederationPeerSnapshot, FederationRole, federation_snapshot_locked,
};
use crate::mailbox_relay::protocol::{
    MailboxRelayHome, MailboxRelayLocator, MailboxRelayWake, same_mailbox_relay_enrollment,
};
use crate::mailbox_relay::store::relay_store_error;
use crate::mailbox_relay::wakes::MailboxRelayWakeSegment;
use crate::mailboxes::{mailbox_api_error, mailbox_preview};
use crate::prompt_queue::QueuedTurnOwner;
use crate::prompt_queue::queued_prompt_held_for_durability;
use crate::prompt_queue::receipted_prompt_intent;
use crate::prompt_queue::{
    dispatch_queue_position, ordinary_queue_entry_is_runnable, ordinary_queue_position,
};
use crate::runtime::MailboxNotificationDelivery;
use crate::session::{QueuedPromptRecord, QueuedPromptSource};
use crate::state::{AppState, SessionRecord, StateInner};
use crate::wire::ApiError;
use anyhow::Result;
use std::sync::Arc;
#[cfg(test)]
std::thread_local! {
    static TEST_MAILBOX_RELAY_AFTER_EVALUATE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_MAILBOX_RELAY_AFTER_SEND_REVALIDATION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

/// An expected scheduling hold, not a provider/protocol or persistence failure.
/// Generic drains consume only this classification; genuine failures propagate.
#[derive(Debug)]
struct MailboxRelayAdmissionHeld(String);

// Shared structural boundary for observing and inserting a new mailbox wake.
// Authority is prepared off-lock separately; these helpers grant no dispatch.
pub(crate) fn mailbox_fifo_protected_floor(inner: &StateInner, index: usize) -> usize {
    let record = &inner.sessions[index];
    let Some(head) = record.queued_prompts.front() else {
        return 0;
    };
    // A rebuilt marker has no saved position ahead of unread mail.
    // Its durability hold still gates dispatch.
    let rebuilding = !inner.boot_queue_predecessors_ready_for_session(&record.session.id)
        && inner
            .wait_rows
            .reconstructed_for(&head.pending_prompt.id, &record.session.id);
    usize::from(
        head.has_stored_history()
            || (!rebuilding && queued_prompt_held_for_durability(record, head)),
    )
}

pub(crate) fn mailbox_fifo_entry_is_runnable(
    record: &SessionRecord,
    queued: &QueuedPromptRecord,
) -> bool {
    queued.source.is_mailbox()
        && !queued.has_stored_history()
        && !queued_prompt_held_for_durability(record, queued)
        && ordinary_queue_entry_is_runnable(record, queued)
}

pub(crate) fn mailbox_fifo_prefix(
    inner: &StateInner,
    index: usize,
) -> Vec<(String, Option<(String, u64)>)> {
    let record = &inner.sessions[index];
    record
        .queued_prompts
        .iter()
        .skip(mailbox_fifo_protected_floor(inner, index))
        .take_while(|queued| mailbox_fifo_entry_is_runnable(record, queued))
        .map(|queued| {
            (
                queued.pending_prompt.id.clone(),
                queued
                    .pending_prompt
                    .source
                    .as_ref()
                    .and_then(|source| source.mailbox.as_ref())
                    .map(|mailbox| (mailbox.mailbox_id.clone(), mailbox.sequence)),
            )
        })
        .collect()
}

pub(crate) fn mailbox_fifo_authority_is_fenced(result: Result<(), ApiError>) -> bool {
    match result {
        Ok(()) => false,
        Err(error) if error.status.is_client_error() => true,
        Err(error) => {
            // Unknown eligibility preserves FIFO. Never silently turn a store
            // or internal failure into permission to overtake an older wake.
            eprintln!(
                "mailbox> FIFO authority observation unavailable: {}",
                mailbox_preview(&error.message)
            );
            false
        }
    }
}

// Capture only an older runnable local mailbox head, and bind its ordinary
// owner to the exact relay carrier that caused this dispatch opportunity.
pub(crate) fn local_mailbox_head_for_relay(
    record: &SessionRecord,
    home: &MailboxRelayHome,
    mailbox: &str,
    sequence: u64,
    typed: bool,
    segment: MailboxRelayWakeSegment,
) -> Option<QueuedTurnOwner> {
    let carrier = record.queued_prompts.iter().find(|queued| {
        queued
            .pending_prompt
            .source
            .as_ref()
            .and_then(|source| source.mailbox.as_ref())
            .is_some_and(|source| {
                segment.contains(source.sequence)
                    && relay_wake_covers_boundary(queued, source.sequence, sequence, typed)
                    && MailboxRelayLocator::decode(&source.mailbox_id, false)
                        .ok()
                        .flatten()
                        .is_some_and(|locator| locator.id == mailbox && &locator.home == home)
            })
    })?;
    let head = record
        .queued_prompts
        .get(ordinary_queue_position(record)?)?;
    if !mailbox_fifo_entry_is_runnable(record, head)
        || !head
            .pending_prompt
            .source
            .as_ref()
            .and_then(|source| source.mailbox.as_ref())
            .is_some_and(|source| {
                matches!(
                    MailboxRelayLocator::decode(&source.mailbox_id, false),
                    Ok(None)
                )
            })
    {
        return None;
    }
    let mut owner = QueuedTurnOwner::capture(record)?;
    owner.required_carriers.insert(
        carrier.pending_prompt.id.clone(),
        receipted_prompt_intent(carrier),
    );
    Some(owner)
}

impl std::fmt::Display for MailboxRelayAdmissionHeld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for MailboxRelayAdmissionHeld {}

pub(crate) fn mailbox_relay_admission_held(error: impl std::fmt::Display) -> anyhow::Error {
    MailboxRelayAdmissionHeld(error.to_string()).into()
}

pub(crate) fn consume_mailbox_relay_hold<T>(result: Result<Option<T>>) -> Result<Option<T>> {
    match result {
        Err(error) if error.downcast_ref::<MailboxRelayAdmissionHeld>().is_some() => {
            eprintln!("native relay> queue remains held: {error:#}");
            Ok(None)
        }
        result => result,
    }
}

#[derive(Clone)]
pub(crate) struct MailboxRelayDrainOwner {
    pub(crate) queue: QueuedTurnOwner,
    pub(crate) mailbox: String,
    pub(crate) message: String,
    pub(crate) sequence: u64,
    pub(crate) stop_generation: u64,
    pub(crate) pause_epoch: u64,
    pub(crate) signal: Arc<FederationExecutorWakeSignal>,
}

impl MailboxRelayDrainOwner {
    pub(crate) fn capture(
        record: &SessionRecord,
        wake: &MailboxRelayWake,
        typed: bool,
        segment: MailboxRelayWakeSegment,
        signal: Arc<FederationExecutorWakeSignal>,
    ) -> Option<Self> {
        Self::capture_boundary(
            record,
            &wake.conversation.home,
            &wake.mailbox_id,
            wake.sequence,
            typed,
            segment,
            signal,
        )
    }

    pub(crate) fn capture_boundary(
        record: &SessionRecord,
        home: &MailboxRelayHome,
        mailbox: &str,
        sequence: u64,
        typed: bool,
        segment: MailboxRelayWakeSegment,
        signal: Arc<FederationExecutorWakeSignal>,
    ) -> Option<Self> {
        let queue = QueuedTurnOwner::capture(record)?;
        let head = record
            .queued_prompts
            .get(ordinary_queue_position(record)?)?;
        let source = head.pending_prompt.source.as_ref()?.mailbox.as_ref()?;
        let locator = MailboxRelayLocator::decode(&source.mailbox_id, false).ok()??;
        if !segment.contains(source.sequence)
            || !relay_wake_covers_boundary(head, source.sequence, sequence, typed)
            || locator.id != mailbox
            || &locator.home != home
        {
            return None;
        }
        Some(Self {
            queue,
            mailbox: source.mailbox_id.clone(),
            message: source.message_id.clone(),
            sequence: source.sequence,
            stop_generation: record.runtime_stop_generation,
            pause_epoch: record.auto_dispatch_pause_epoch,
            signal,
        })
    }

    pub(crate) fn matches(&self, record: &SessionRecord) -> bool {
        !self.signal.is_stopping()
            && self.queue.matches(record)
            && record.runtime_stop_generation == self.stop_generation
            && record.auto_dispatch_pause_epoch == self.pause_epoch
            && ordinary_queue_position(record)
                .and_then(|position| record.queued_prompts.get(position))
                .and_then(|queued| queued.pending_prompt.source.as_ref())
                .and_then(|source| source.mailbox.as_ref())
                .is_some_and(|source| {
                    source.mailbox_id == self.mailbox
                        && source.message_id == self.message
                        && source.sequence == self.sequence
                })
    }
}

pub(crate) fn relay_wake_covers_boundary(
    queued: &QueuedPromptRecord,
    queued_sequence: u64,
    sequence: u64,
    typed: bool,
) -> bool {
    if typed || queued.source == QueuedPromptSource::TypedMailbox {
        typed && queued.source == QueuedPromptSource::TypedMailbox && queued_sequence == sequence
    } else {
        queued_sequence >= sequence
    }
}

pub(crate) fn validate_mailbox_relay_wake_peer(
    wake: &MailboxRelayWake,
    peer: &FederationPeerSnapshot,
    home: bool,
) -> Result<()> {
    wake.validate()
        .map_err(|error| relay_store_error(&error.message))?;
    peer.validate()
        .map_err(|error| relay_store_error(&error.message))?;
    if peer.local
        != if home {
            wake.conversation.home.host.clone()
        } else {
            wake.target.host.clone()
        }
        || peer.central != wake.conversation.home.host
        || !wake
            .conversation
            .participants
            .iter()
            .any(|p| p.host == peer.local)
        || !wake
            .conversation
            .participants
            .iter()
            .any(|p| p.host == peer.peer)
    {
        return Err(relay_store_error(
            "native relay wake enrollment does not own this boundary",
        ));
    }
    Ok(())
}

/// Whether `current`, this host's record of a relay conversation peer, still
/// authorizes ordinary native wake admission under the unchanged enrollment.
/// Executor placement has its own verification and activation fences.
pub(crate) fn mailbox_relay_peer_current_locked(
    inner: &StateInner,
    current: &FederationPeerSnapshot,
    enrollment_generation: u64,
) -> bool {
    if current.local_role == FederationRole::Satellite && current.peer == current.central {
        federation_satellite_central_current_locked(inner, &current.peer, enrollment_generation)
    } else {
        inner.federation.admission_quarantine.is_none()
            && current.membership != FederationMembershipState::Revoked
    }
}

pub(crate) struct MailboxRelayDispatchAuthority {
    pub(crate) app: AppState,
    pub(crate) wake: MailboxRelayWake,
    pub(crate) peer: FederationPeerSnapshot,
    pub(crate) lease: Option<FederationLinkLease>,
    pub(crate) typed_test_request: bool,
}

impl MailboxRelayDispatchAuthority {
    pub(crate) fn lock_link(
        &self,
    ) -> Result<Option<std::sync::MutexGuard<'_, FederationLinkState>>> {
        self.lease
            .as_ref()
            .map(|lease| {
                let link = lease
                    .channel
                    .state
                    .lock()
                    .expect("federation link mutex poisoned");
                if link.incarnation.as_deref() != Some(&lease.incarnation)
                    || link.recorded_incarnation.as_deref() != Some(&lease.incarnation)
                {
                    return Err(relay_store_error(
                        "native relay wake link changed; obligation held",
                    ));
                }
                Ok(link)
            })
            .transpose()
    }

    pub(crate) fn validate_locked(&self, inner: &StateInner) -> Result<(), ApiError> {
        let current = federation_snapshot_locked(inner, &self.peer.peer.host_id)?;
        if !mailbox_relay_peer_current_locked(inner, &current, self.peer.enrollment_generation)
            || !same_mailbox_relay_enrollment(&self.peer, &current)
            || inner.federation.admission_quarantine.is_some()
        {
            return Err(ApiError::conflict(
                "native relay wake authority changed; obligation held",
            ));
        }
        let target = &self.wake.target;
        let root = federation_mailbox_root_locked(inner, &target.native_session_id)?;
        if inner.federation.local.as_ref() != Some(&target.host)
            || root.federation_native_creation_id != target.native_creation_id
        {
            return Err(ApiError::conflict(
                "native relay wake owner changed; obligation held",
            ));
        }
        if let Some(lease) = &self.lease {
            let current = self.app.refresh_federation_transport_snapshot_locked(
                inner,
                &lease.channel.transport_basis(),
                &lease.incarnation,
            )?;
            if !same_mailbox_relay_enrollment(&self.peer, &current) {
                return Err(federation_stale_link());
            }
        }
        Ok(())
    }

    pub(crate) fn lock(&self) -> Result<FederationMailboxAdmission<'_>> {
        let link = self.lock_link()?;
        let inner = self.app.inner.lock().expect("state mutex poisoned");
        self.validate_locked(&inner)
            .map_err(|error| relay_store_error(&error.message))?;
        Ok(FederationMailboxAdmission {
            _inner: inner,
            _link: link,
        })
    }
}

impl AppState {
    pub(crate) fn prepare_front_mailbox_relay_authority(
        &self,
        session: &str,
    ) -> Result<Option<(String, MailboxRelayDispatchAuthority)>, ApiError> {
        let front = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session) else {
                return Ok(None);
            };
            dispatch_queue_position(&inner, index)
                .and_then(|position| inner.sessions[index].queued_prompts.get(position))
                .and_then(|queued| {
                    let source = queued.pending_prompt.source.as_ref()?.mailbox.as_ref()?;
                    source.mailbox_id.starts_with("relay-mailbox-").then(|| {
                        (
                            queued.pending_prompt.id.clone(),
                            MailboxNotificationDelivery {
                                session_id: session.to_owned(),
                                mailbox_id: source.mailbox_id.clone(),
                                through_sequence: source.sequence,
                                typed_test_request: queued.source
                                    == QueuedPromptSource::TypedMailbox,
                            },
                        )
                    })
                })
        };
        let Some((id, notification)) = front else {
            return Ok(None);
        };
        let authority = self
            .prepare_mailbox_relay_dispatch_authority(&notification)?
            .ok_or_else(|| ApiError::conflict("native relay head authority missing"))?;
        Ok(Some((id, authority)))
    }

    pub(crate) fn validate_front_mailbox_relay_authority_locked(
        &self,
        inner: &StateInner,
        session: &str,
        captured: Option<&(String, MailboxRelayDispatchAuthority)>,
    ) -> Result<(), ApiError> {
        let Some(root) = inner
            .find_session_index(session)
            .map(|index| &inner.sessions[index])
        else {
            return Ok(());
        };
        let position = ordinary_queue_position(root);
        let Some(queued) = position.and_then(|position| root.queued_prompts.get(position)) else {
            return Ok(());
        };
        let Some(source) = queued
            .pending_prompt
            .source
            .as_ref()
            .and_then(|source| source.mailbox.as_ref())
            .filter(|source| source.mailbox_id.starts_with("relay-mailbox-"))
        else {
            return Ok(());
        };
        let Some((id, authority)) = captured.filter(|(id, _)| *id == queued.pending_prompt.id)
        else {
            return Err(ApiError::conflict(
                "native relay queue head changed; retry admission",
            ));
        };
        let _ = id;
        if source.sequence != authority.wake.sequence
            || MailboxRelayLocator::decode(&source.mailbox_id, false)?.is_none_or(|locator| {
                locator.home != authority.wake.conversation.home
                    || locator.id != authority.wake.mailbox_id
            })
        {
            return Err(ApiError::conflict("native relay queue boundary changed"));
        }
        authority.validate_locked(inner)
    }

    pub(crate) fn prepare_mailbox_relay_dispatch_authority(
        &self,
        notification: &MailboxNotificationDelivery,
    ) -> Result<Option<MailboxRelayDispatchAuthority>, ApiError> {
        let Some(locator) = MailboxRelayLocator::decode(&notification.mailbox_id, false)? else {
            return Ok(None);
        };
        let actor = self
            .native_mailbox_relay_descriptor(&notification.session_id)?
            .principal;
        let retained = self
            .mailbox_store
            .mailbox_relay_notification(&actor, &locator.id, notification.through_sequence)
            .map_err(mailbox_api_error)?
            .ok_or_else(|| {
                ApiError::conflict("native relay wake metadata missing; obligation held")
            })?;
        if retained.wake.conversation.home != locator.home {
            return Err(ApiError::conflict("native relay wake home changed"));
        }
        let mut authority =
            self.mailbox_relay_dispatch_authority(&retained.wake, retained.peer, None)?;
        authority.typed_test_request = retained.typed_test_request;
        Ok(Some(authority))
    }

    pub(crate) fn mailbox_relay_dispatch_authority(
        &self,
        wake: &MailboxRelayWake,
        peer: FederationPeerSnapshot,
        incoming: Option<&FederationLinkLease>,
    ) -> Result<MailboxRelayDispatchAuthority, ApiError> {
        validate_mailbox_relay_wake_peer(wake, &peer, false).map_err(mailbox_api_error)?;
        if self
            .native_mailbox_relay_descriptor(&wake.target.native_session_id)?
            .principal
            != wake.target
        {
            return Err(ApiError::conflict("native relay wake target/store changed"));
        }
        let lease = if wake.conversation.home.host == wake.target.host {
            None
        } else {
            Some(match incoming {
                Some(lease) => lease.clone(),
                None => self
                    .federation_peer_handle(&peer.peer.host_id)
                    .ok_or_else(|| {
                        ApiError::conflict("native relay home unavailable; obligation held")
                    })?
                    .channel
                    .current_lease()?,
            })
        };
        let authority = MailboxRelayDispatchAuthority {
            app: self.clone(),
            wake: wake.clone(),
            peer,
            lease,
            typed_test_request: false,
        };
        {
            let _guard = authority.lock().map_err(mailbox_api_error)?;
        }
        Ok(authority)
    }

    pub(crate) fn mailbox_relay_home_wake_peer(
        &self,
        wake: &MailboxRelayWake,
    ) -> Result<FederationPeerSnapshot, ApiError> {
        let connection = self.mailbox_store.connection().map_err(mailbox_api_error)?;
        let json: String = connection.query_row("SELECT peer_json FROM mailbox_relay_wakes WHERE message_id=?1 AND mailbox_id=?2 AND principal_key=?3 AND through_sequence=?4",
            rusqlite::params![wake.message_id, wake.mailbox_id, wake.target.participant_key(), wake.sequence], |row|row.get(0))
            .map_err(|error|mailbox_api_error(error.into()))?;
        let peer: FederationPeerSnapshot = serde_json::from_str(&json)
            .map_err(|_| ApiError::conflict("native relay home wake evidence malformed"))?;
        validate_mailbox_relay_wake_peer(wake, &peer, true).map_err(mailbox_api_error)?;
        let current = self.federation_peer_snapshot(&peer.peer.host_id)?;
        if !mailbox_relay_peer_current_locked(
            &self.inner.lock().expect("state mutex poisoned"),
            &current,
            peer.enrollment_generation,
        ) || !same_mailbox_relay_enrollment(&peer, &current)
        {
            return Err(ApiError::conflict(
                "native relay home wake enrollment changed; obligation held",
            ));
        }
        Ok(peer)
    }
}
