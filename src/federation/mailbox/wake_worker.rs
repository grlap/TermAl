// Owns bounded, post-commit delivery of central-native mailbox wake obligations.
// The federation supervisor joins this worker; HTTP never owns its lifetime.

use crate::api::{deliver_turn_dispatch, run_blocking_api};
use crate::federation::mailbox::identity::federation_mailbox_central_checked;
use crate::federation::mailbox::protocol::FederationMailboxBinding;
use crate::mailboxes::{MailboxStore, MailboxWakeupRecovery};
use crate::state::AppState;
use anyhow::Result;
use std::sync::atomic::Ordering;
use std::time::Duration;

#[derive(Default)]
pub(crate) struct FederationMailboxWakeWorker {
    pub(crate) after: i64,
    pub(crate) observed_kick: u64,
    pub(crate) pending: Option<tokio::sync::oneshot::Receiver<(i64, bool)>>,
    pub(crate) task: Option<tokio::task::JoinHandle<()>>,
}

impl FederationMailboxWakeWorker {
    pub(crate) async fn tick(&mut self, app: &AppState, fallback: bool) {
        if app.federation_executor_wake_signal.is_stopping() {
            return;
        }
        let mut more = false;
        if let Some(pending) = &mut self.pending {
            match pending.try_recv() {
                Ok((after, remaining)) => {
                    self.after = after;
                    more = remaining;
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => return,
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {}
            }
            self.pending = None;
            if let Some(task) = self.task.take() {
                if let Err(error) = task.await {
                    eprintln!("native mailbox wake worker failed: {error}");
                }
            }
        }
        let generation = app
            .federation_executor_wake_signal
            .generation
            .load(Ordering::SeqCst);
        if !fallback && !more && generation == self.observed_kick {
            return;
        }
        {
            let inner = app.inner.lock().expect("state mutex poisoned");
            if federation_mailbox_central_checked(&inner, false).is_err() {
                return;
            }
        }
        self.observed_kick = generation;
        let (send, receive) = tokio::sync::oneshot::channel();
        let app = app.clone();
        let after = self.after;
        self.task = Some(tokio::spawn(async move {
            let worker = app.clone();
            let next = run_blocking_api(move || Ok(worker.run_native_mailbox_wake_batch(after)))
                .await
                .unwrap_or((after, false));
            let _ = send.send(next);
            app.federation_executor_wake_signal.notify.notify_one();
        }));
        self.pending = Some(receive);
    }

    pub(crate) async fn shutdown(self) {
        if let Some(task) = self.task {
            if let Err(error) = task.await {
                eprintln!("native mailbox wake worker failed during shutdown: {error}");
            }
        }
    }
}

impl AppState {
    pub(crate) fn run_native_mailbox_wake_batch(&self, after: i64) -> (i64, bool) {
        let central = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            match federation_mailbox_central_checked(&inner, false) {
                Ok(central) => central,
                Err(_) => return (after, false),
            }
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let rows = match self.mailbox_store.native_mailbox_wake_page(after) {
            Ok(rows) => rows,
            Err(error) => {
                eprintln!("native mailbox wake scan deferred: {error:#}");
                return (after, false);
            }
        };
        let mut next = after;
        let mut processed = 0;
        let mut finalized = Vec::new();
        for (rowid, message_id, encoded_binding, unfinished) in &rows {
            if self.federation_executor_wake_signal.is_stopping() {
                break;
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            next = *rowid;
            processed += 1;
            let binding: FederationMailboxBinding = match serde_json::from_str(encoded_binding) {
                Ok(binding) => binding,
                Err(_) => continue,
            };
            // Remote obligations belong to the executor even if the message has
            // a dispatch outcome. Only the original central-native pair qualifies.
            if binding.identity.host_id != binding.central.host_id {
                continue;
            }
            if !*unfinished {
                // Older writers committed the outcome alone. Retire those rows
                // without replaying a wake or requiring the old session to exist.
                finalized.push((message_id.as_str(), encoded_binding.as_str()));
                continue;
            }
            if binding.central != central {
                continue;
            }
            if let Err(error) =
                self.deliver_native_mailbox_wake(message_id, &binding, encoded_binding)
            {
                eprintln!("native mailbox wake remains pending: {error:#}");
            }
        }
        if !finalized.is_empty() {
            if let Err(error) = self.mailbox_store.settle_finalized_native_wakes(&finalized) {
                eprintln!("native mailbox wake settlement deferred: {error:#}");
            }
        }
        if processed < rows.len() || rows.len() == 16 {
            (next, true)
        } else {
            // A later fallback retries held rows; it does not spin on them.
            (0, false)
        }
    }

    fn deliver_native_mailbox_wake(
        &self,
        message_id: &str,
        binding: &FederationMailboxBinding,
        encoded_binding: &str,
    ) -> Result<()> {
        let message = self
            .mailbox_store
            .read_message(&binding.participant_key(), message_id)?;
        #[cfg(test)]
        {
            let hook = self.mailbox_store.before_native_wake.lock().unwrap().take();
            if let Some(hook) = hook {
                hook();
            }
        }
        if self.federation_executor_wake_signal.is_stopping() {
            return Ok(());
        }
        let wake = self.mailbox_store.unread_wakeup_for_mailbox_through(
            &binding.participant_key(),
            &message.mailbox_id,
            message.sequence,
        )?;
        let Some(wake) = wake else {
            // Already acknowledged mail cannot create a new continuation.
            self.mailbox_store.record_native_dispatch_outcome(
                message_id,
                "durableButNotWoken",
                encoded_binding,
            )?;
            return Ok(());
        };
        let session = &binding.identity.session_id;
        let outcome = self.queue_mailbox_wakeups_for_binding_outcome(
            session,
            vec![wake],
            MailboxWakeupRecovery::NeverWoken,
            false,
            Some(binding),
        )?;
        if !outcome.accepted {
            return Ok(());
        }
        self.mailbox_store.record_native_dispatch_outcome(
            message_id,
            self.mailbox_queued_wake_disposition(session),
            encoded_binding,
        )?;
        if self.federation_executor_wake_signal.is_stopping() {
            return Ok(());
        }
        // Ordinary drain/delivery retains Stop, pause, authorization and
        // durability holds, and owns rejection recovery for this queued wake.
        if let Some(dispatch) = self.dispatch_next_queued_turn(session, false)? {
            let _ = deliver_turn_dispatch(self, dispatch);
        }
        Ok(())
    }
}

impl MailboxStore {
    pub(crate) fn native_mailbox_wake_pending(&self, message_id: &str) -> Result<bool> {
        let connection = self.connection()?;
        connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM federation_mailbox_wake_obligations w
             JOIN mailbox_messages m ON m.id=w.message_id
             WHERE w.message_id=?1 AND m.dispatch_outcome IS NULL)",
                [message_id],
                |row| row.get(0),
            )
            .map_err(Into::into)
    }

    pub(crate) const NATIVE_MAILBOX_WAKE_PAGE_SQL: &str =
        "SELECT w.rowid, w.message_id, w.target_binding_json, m.dispatch_outcome IS NULL
         FROM federation_mailbox_wake_obligations w INDEXED BY federation_mailbox_wakes_pending
         JOIN mailbox_messages m ON m.id=w.message_id
         WHERE w.state='pending' AND w.rowid > ?1
         ORDER BY w.rowid LIMIT 16";

    fn native_mailbox_wake_page(&self, after: i64) -> Result<Vec<(i64, String, String, bool)>> {
        let Some(connection) = self.connection_if_enabled() else {
            return Ok(Vec::new());
        };
        let mut statement = connection.prepare(Self::NATIVE_MAILBOX_WAKE_PAGE_SQL)?;
        let rows = statement.query_map([after], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }
}
