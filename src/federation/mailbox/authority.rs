// Owns commit-adjacent domain mailbox authorization under link -> state locks.
// Does not wait for storage admission or perform transport. New adapter between
// mailboxes/ transaction boundaries and M1/L1's exact authority witnesses.

use crate::federation::link::{FederationLinkLease, FederationLinkState};
use crate::federation::mailbox::identity::{
    federation_mailbox_central_locked, federation_mailbox_participant_current_locked,
    federation_mailbox_remote_in_domain,
};
use crate::federation::mailbox::protocol::{
    FederationMailboxBinding, FederationMailboxParticipant,
};
use crate::federation::registry::FEDERATION_STALE_AUTHORITY;
use crate::mailboxes::{MailboxStoreErrorKind, mailbox_store_error};
use crate::state::{AppState, StateInner, StateMutexGuard};
use anyhow::Result;

pub(crate) struct FederationMailboxAuthority {
    pub(crate) app: AppState,
    pub(crate) actor: FederationMailboxBinding,
    pub(crate) lease: Option<FederationLinkLease>,
    pub(crate) target: Option<FederationMailboxParticipant>,
}

pub(crate) struct FederationMailboxAdmission<'a> {
    pub(crate) _inner: StateMutexGuard<'a, StateInner>,
    pub(crate) _link: Option<std::sync::MutexGuard<'a, FederationLinkState>>,
}

impl FederationMailboxAuthority {
    /// Called ONLY after acquiring the SQLite connection/transaction. Neither
    /// the storage admission wait nor any network I/O occurs under these locks.
    pub(crate) fn lock(&self) -> Result<FederationMailboxAdmission<'_>> {
        let link = self
            .lease
            .as_ref()
            .map(|lease| {
                let link = lease
                    .channel
                    .state
                    .lock()
                    .expect("federation link mutex poisoned");
                if link.incarnation.as_deref() != Some(lease.incarnation.as_str())
                    || link.recorded_incarnation.as_deref() != Some(lease.incarnation.as_str())
                {
                    return Err(mailbox_store_error(
                        MailboxStoreErrorKind::Conflict,
                        FEDERATION_STALE_AUTHORITY,
                    ));
                }
                Ok(link)
            })
            .transpose()?;
        let inner = self.app.inner.lock().expect("state mutex poisoned");
        let stale =
            || mailbox_store_error(MailboxStoreErrorKind::Conflict, FEDERATION_STALE_AUTHORITY);
        let central = federation_mailbox_central_locked(&inner).map_err(|_| stale())?;
        if central != self.actor.central {
            return Err(stale());
        }
        if let Some(lease) = &self.lease {
            let basis = lease.channel.transport_basis();
            let peer = self
                .app
                .refresh_federation_transport_snapshot_locked(&inner, &basis, &lease.incarnation)
                .map_err(|_| stale())?;
            if !federation_mailbox_remote_in_domain(
                &inner.federation,
                &inner.preferences.federation,
                &peer,
                &self.actor,
            ) {
                return Err(stale());
            }
        }
        let actor = inner
            .federation
            .mailbox_directory
            .get(&self.actor.participant_key())
            .ok_or_else(stale)?;
        if actor.binding != self.actor
            || !federation_mailbox_participant_current_locked(&inner, actor)
            || self.target.as_ref().is_some_and(|target| {
                inner
                    .federation
                    .mailbox_directory
                    .get(&target.session_id)
                    .is_none_or(|current| current.binding != target.binding)
                    || !federation_mailbox_participant_current_locked(&inner, target)
            })
        {
            return Err(stale());
        }
        Ok(FederationMailboxAdmission {
            _link: link,
            _inner: inner,
        })
    }
}
