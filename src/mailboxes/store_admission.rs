// Opening the mailbox store and admitting work to it: opening and
// validating the connection, the writer lock and its admission budget,
// pending dispatch outcomes and the waits on them, and handing out the
// connection. Does not own any mailbox operation. New file, split from
// mailboxes.rs.

#[cfg(test)]
use crate::coordination::persist::ensure_sqlite_coordination_schema_for_path;
use crate::federation::executor::FederationExecutorReservationCache;
use crate::federation::mailbox::FederationMailboxReadCache;
use crate::mailbox_relay::{
    MailboxRelayHomeRpcFailures, MailboxRelayHomeWakeRefusals, mailbox_relay_store_id,
};
#[cfg(test)]
use crate::mailboxes::{MAILBOX_WRITER_ADMISSION_TIMEOUT, decrement_dispatch_waiter};
use crate::mailboxes::{
    MailboxConnectionGuard, MailboxDispatchFinalization, MailboxStore, MailboxStoreError,
    MailboxStoreErrorKind, mailbox_store_error,
};
#[cfg(test)]
use crate::persist::{SqliteStateWriterAdmission, open_sqlite_coordination_connection};
use crate::persist::{
    SqliteStateWriterGuard, lock_sqlite_state_writer, lock_sqlite_state_writer_for,
    sqlite_state_write_lock,
};
use anyhow::{Context, Result, anyhow};
use std::collections::{HashMap, HashSet};
use std::path::Path as FsPath;
#[cfg(test)]
use std::path::PathBuf;
#[cfg(test)]
use std::sync::Condvar;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::Duration;

impl MailboxStore {
    #[cfg(test)]
    pub(crate) fn open(path: &FsPath) -> Result<Self> {
        Self::open_with_write_admission_timeout(path, MAILBOX_WRITER_ADMISSION_TIMEOUT)
    }

    #[cfg(test)]
    pub(crate) fn open_with_write_admission_timeout(
        path: &FsPath,
        write_admission_timeout: Duration,
    ) -> Result<Self> {
        let connection = open_sqlite_coordination_connection(path)?;
        ensure_sqlite_coordination_schema_for_path(&connection, path)?;
        Self::from_validated_connection(path, connection, write_admission_timeout)
    }

    pub(crate) fn from_validated_connection(
        path: &FsPath,
        connection: rusqlite::Connection,
        write_admission_timeout: Duration,
    ) -> Result<Self> {
        connection
            .execute_batch("PRAGMA foreign_keys = ON;")
            .with_context(|| {
                format!(
                    "failed to enable mailbox foreign keys for `{}`",
                    path.display()
                )
            })?;
        Ok(Self {
            path: path.to_path_buf(),
            coordination_store_id: mailbox_relay_store_id(&connection).ok(),
            native_route_misses: Mutex::default(),
            federation_reads: Mutex::new(FederationMailboxReadCache::default()),
            federation_read_intents: Mutex::new(HashMap::new()),
            connection: Mutex::new(Some(connection)),
            continuation_epoch: AtomicU64::new(0),
            write_lock: sqlite_state_write_lock(path),
            write_admission_timeout,
            dispatch_finalization: Arc::new(MailboxDispatchFinalization::default()),
            delegation_review_recovery_guard: Mutex::new(()),
            delegation_review_result_generation: AtomicU64::new(0),
            executor_reservations: Mutex::new(FederationExecutorReservationCache::default()),
            relay_live_queued: Mutex::new(HashSet::new()),
            relay_home_wake_refusals: MailboxRelayHomeWakeRefusals::default(),
            relay_home_rpc_failures: MailboxRelayHomeRpcFailures::default(),
            #[cfg(test)]
            before_native_wake: Mutex::new(None),
            #[cfg(test)]
            before_relay_association_authorize: Mutex::new(None),
            #[cfg(test)]
            before_relay_read_association: Mutex::new(None),
            #[cfg(test)]
            before_review_result_generation_bump: Mutex::new(None),
            #[cfg(test)]
            before_review_recovery_probe_guard: Mutex::new(None),
            #[cfg(test)]
            internal_writer_waiters: Mutex::new(0),
            #[cfg(test)]
            internal_writer_waiter_changed: Condvar::new(),
        })
    }

    #[cfg(test)]
    pub(crate) fn disabled_for_tests() -> Self {
        Self {
            path: PathBuf::new(),
            coordination_store_id: None,
            native_route_misses: Mutex::default(),
            federation_reads: Mutex::new(FederationMailboxReadCache::default()),
            federation_read_intents: Mutex::new(HashMap::new()),
            connection: Mutex::new(None),
            continuation_epoch: AtomicU64::new(0),
            write_lock: Arc::new(SqliteStateWriterAdmission::default()),
            write_admission_timeout: MAILBOX_WRITER_ADMISSION_TIMEOUT,
            dispatch_finalization: Arc::new(MailboxDispatchFinalization::default()),
            delegation_review_recovery_guard: Mutex::new(()),
            delegation_review_result_generation: AtomicU64::new(0),
            executor_reservations: Mutex::new(FederationExecutorReservationCache::default()),
            relay_live_queued: Mutex::new(HashSet::new()),
            relay_home_wake_refusals: MailboxRelayHomeWakeRefusals::default(),
            relay_home_rpc_failures: MailboxRelayHomeRpcFailures::default(),
            before_native_wake: Mutex::new(None),
            before_relay_association_authorize: Mutex::new(None),
            before_relay_read_association: Mutex::new(None),
            before_review_result_generation_bump: Mutex::new(None),
            before_review_recovery_probe_guard: Mutex::new(None),
            internal_writer_waiters: Mutex::new(0),
            internal_writer_waiter_changed: Condvar::new(),
        }
    }

    pub(crate) fn lock_writer(&self, operation: &str) -> Result<SqliteStateWriterGuard<'_>> {
        self.lock_writer_with_budget(operation, self.write_admission_timeout)
    }

    pub(crate) fn lock_writer_with_budget(
        &self,
        operation: &str,
        budget: Duration,
    ) -> Result<SqliteStateWriterGuard<'_>> {
        lock_sqlite_state_writer_for(&self.write_lock, self.write_admission_timeout.min(budget))
            .ok_or_else(|| {
                anyhow::Error::new(MailboxStoreError {
                    kind: MailboxStoreErrorKind::Retryable,
                    writer_admission: true,
                    message: format!(
                        "mailbox storage is temporarily busy while {operation}; no mailbox write \
                         was committed by this operation, so retry the same request"
                    ),
                })
            })
    }

    pub(super) fn lock_internal_writer(&self) -> SqliteStateWriterGuard<'_> {
        // Request-owned append/ack paths have a bounded admission deadline so
        // they can return a retryable 503. These lifecycle writes run after a
        // durable commit or runtime acceptance and have no caller that can
        // safely retry them, so wait for the short in-process transaction
        // boundary instead of silently abandoning the state transition.
        #[cfg(test)]
        {
            let mut waiters = self
                .internal_writer_waiters
                .lock()
                .expect("mailbox internal writer waiter mutex poisoned");
            *waiters += 1;
            self.internal_writer_waiter_changed.notify_all();
        }
        let guard = lock_sqlite_state_writer(&self.write_lock);
        #[cfg(test)]
        {
            let mut waiters = self
                .internal_writer_waiters
                .lock()
                .expect("mailbox internal writer waiter mutex poisoned");
            *waiters -= 1;
            self.internal_writer_waiter_changed.notify_all();
        }
        guard
    }

    pub(super) fn register_pending_dispatch_outcome(&self, message_id: &str) {
        self.dispatch_finalization
            .state
            .lock()
            .expect("mailbox dispatch finalization mutex poisoned")
            .pending_message_ids
            .insert(message_id.to_owned());
    }

    pub(super) fn finish_pending_dispatch_outcome(&self, message_id: &str) {
        let mut state = self
            .dispatch_finalization
            .state
            .lock()
            .expect("mailbox dispatch finalization mutex poisoned");
        state.pending_message_ids.remove(message_id);
        self.dispatch_finalization.changed.notify_all();
    }

    pub(crate) fn wait_for_final_dispatch_outcome(&self, message_id: &str) -> Result<String> {
        let mut state = self
            .dispatch_finalization
            .state
            .lock()
            .expect("mailbox dispatch finalization mutex poisoned");
        if state.pending_message_ids.contains(message_id) {
            #[cfg(test)]
            {
                *state
                    .waiters_by_message_id
                    .entry(message_id.to_owned())
                    .or_default() += 1;
                self.dispatch_finalization.changed.notify_all();
            }
            let deadline = std::time::Instant::now() + self.write_admission_timeout;
            while state.pending_message_ids.contains(message_id) {
                let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now())
                else {
                    #[cfg(test)]
                    decrement_dispatch_waiter(&mut state, message_id);
                    return Err(mailbox_store_error(
                        MailboxStoreErrorKind::Retryable,
                        "mailbox dispatch outcome is still finalizing; the original mailbox append \
                         is durable and replaying the same idempotency key is safe",
                    ));
                };
                let (next_state, timeout) = self
                    .dispatch_finalization
                    .changed
                    .wait_timeout(state, remaining)
                    .expect("mailbox dispatch finalization mutex poisoned");
                state = next_state;
                if timeout.timed_out() && state.pending_message_ids.contains(message_id) {
                    #[cfg(test)]
                    decrement_dispatch_waiter(&mut state, message_id);
                    return Err(mailbox_store_error(
                        MailboxStoreErrorKind::Retryable,
                        "mailbox dispatch outcome is still finalizing; the original mailbox append \
                         is durable and replaying the same idempotency key is safe",
                    ));
                }
            }
            #[cfg(test)]
            decrement_dispatch_waiter(&mut state, message_id);
        }
        drop(state);

        let connection = self.connection()?;
        let dispatch_outcome = connection
            .query_row(
                "SELECT dispatch_outcome
                 FROM mailbox_messages
                 WHERE id = ?1",
                rusqlite::params![message_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .map_err(|err| match err {
                rusqlite::Error::QueryReturnedNoRows => {
                    anyhow!("mailbox message `{message_id}` disappeared during dispatch")
                }
                other => {
                    anyhow!(other).context("failed to read finalized mailbox dispatch outcome")
                }
            })?;
        Ok(dispatch_outcome.unwrap_or_else(|| "durableButNotWoken".to_owned()))
    }

    #[cfg(test)]
    pub(super) fn wait_for_dispatch_outcome_waiter(&self, message_id: &str) {
        let deadline = std::time::Instant::now() + crate::TEST_PHASE_DEADLOCK_GUARD;
        let mut state = self
            .dispatch_finalization
            .state
            .lock()
            .expect("mailbox dispatch finalization mutex poisoned");
        while state
            .waiters_by_message_id
            .get(message_id)
            .copied()
            .unwrap_or(0)
            == 0
        {
            let remaining = deadline
                .checked_duration_since(std::time::Instant::now())
                .expect("duplicate append did not reach the finalization wait boundary");
            let (next_state, timeout) = self
                .dispatch_finalization
                .changed
                .wait_timeout(state, remaining)
                .expect("mailbox dispatch finalization mutex poisoned");
            state = next_state;
            assert!(
                !timeout.timed_out(),
                "duplicate append did not reach the finalization wait boundary"
            );
        }
    }

    #[cfg(test)]
    pub(super) fn wait_for_internal_writer_waiter(&self) {
        let deadline = std::time::Instant::now() + crate::TEST_PHASE_DEADLOCK_GUARD;
        let mut waiters = self
            .internal_writer_waiters
            .lock()
            .expect("mailbox internal writer waiter mutex poisoned");
        while *waiters == 0 {
            let remaining = deadline
                .checked_duration_since(std::time::Instant::now())
                .expect("lifecycle writer did not reach the shared writer boundary");
            let (next_waiters, timeout) = self
                .internal_writer_waiter_changed
                .wait_timeout(waiters, remaining)
                .expect("mailbox internal writer waiter mutex poisoned");
            waiters = next_waiters;
            assert!(
                !timeout.timed_out(),
                "lifecycle writer did not reach the shared writer boundary"
            );
        }
    }

    pub(crate) fn connection_if_enabled(&self) -> Option<MailboxConnectionGuard<'_>> {
        let guard = self
            .connection
            .lock()
            .expect("mailbox connection mutex poisoned");
        guard.is_some().then_some(MailboxConnectionGuard { guard })
    }

    pub(crate) fn connection(&self) -> Result<MailboxConnectionGuard<'_>> {
        self.connection_if_enabled()
            .ok_or_else(|| anyhow!("mailbox storage is disabled in this test state"))
    }
}
