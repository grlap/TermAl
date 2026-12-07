// A session leaving and rejoining its mailboxes in the store: marking its
// participant rows left, reactivating them, and restoring exactly the rows
// one failed reactivation cleared. Does not own deciding that a session is
// active (send.rs, `ensure_mailbox_session_active`). New file, split from
// mailboxes.rs.

use crate::mailboxes::MailboxStore;
use anyhow::{Context, Result};

impl MailboxStore {
    pub(crate) fn mark_session_left(&self, session_id: &str) -> Result<()> {
        let _write_guard = self.lock_internal_writer();
        let Some(connection) = self.connection_if_enabled() else {
            return Ok(());
        };
        connection
            .execute(
                "UPDATE mailbox_participants
                 SET left_at = COALESCE(left_at, ?2)
                 WHERE session_id = ?1",
                rusqlite::params![session_id, chrono::Utc::now().to_rfc3339()],
            )
            .context("failed to mark deleted mailbox participant as left")?;
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn reactivate_session(&self, session_id: &str) -> Result<usize> {
        self.reactivate_session_rows(session_id)
            .map(|rows| rows.len())
    }

    /// Clears stale departure markers and returns exactly the rows changed so
    /// a concurrent eligibility failure can restore only those markers.
    pub(crate) fn reactivate_session_rows(
        &self,
        session_id: &str,
    ) -> Result<Vec<(String, String)>> {
        let has_departed_rows = {
            let Some(connection) = self.connection_if_enabled() else {
                return Ok(Vec::new());
            };
            connection
                .query_row(
                    "SELECT EXISTS(
                       SELECT 1
                       FROM mailbox_participants
                       WHERE session_id = ?1
                         AND left_at IS NOT NULL
                     )",
                    rusqlite::params![session_id],
                    |row| row.get::<_, bool>(0),
                )
                .context("failed to inspect stale mailbox participant rows")?
        };
        if !has_departed_rows {
            return Ok(Vec::new());
        }

        // Reactivation is initiated by HTTP/MCP mailbox requests. Use the
        // bounded request admission path so contention returns the existing
        // retryable 503 instead of pinning a request thread indefinitely.
        let _write_guard = self.lock_writer("reactivating a mailbox participant")?;
        let Some(connection) = self.connection_if_enabled() else {
            return Ok(Vec::new());
        };
        let departed_rows = {
            let mut statement = connection
                .prepare(
                    "SELECT mailbox_id, left_at
                     FROM mailbox_participants
                     WHERE session_id = ?1
                       AND left_at IS NOT NULL",
                )
                .context("failed to prepare stale mailbox participant lookup")?;
            statement
                .query_map(rusqlite::params![session_id], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .context("failed to inspect stale mailbox participant rows")?
                .collect::<rusqlite::Result<Vec<_>>>()
                .context("failed to read stale mailbox participant rows")?
        };
        connection
            .execute(
                "UPDATE mailbox_participants
                 SET left_at = NULL
                 WHERE session_id = ?1
                   AND left_at IS NOT NULL",
                rusqlite::params![session_id],
            )
            .context("failed to reactivate stale mailbox participant rows")?;
        Ok(departed_rows)
    }

    /// Restores only participant rows cleared by one reactivation attempt.
    pub(super) fn restore_reactivated_session_rows(
        &self,
        session_id: &str,
        rows: &[(String, String)],
    ) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let _write_guard = self.lock_writer("restoring mailbox participant markers")?;
        let Some(connection) = self.connection_if_enabled() else {
            return Ok(());
        };
        for (mailbox_id, left_at) in rows {
            connection
                .execute(
                    "UPDATE mailbox_participants
                     SET left_at = ?3
                     WHERE mailbox_id = ?1
                       AND session_id = ?2
                       AND left_at IS NULL",
                    rusqlite::params![mailbox_id, session_id, left_at],
                )
                .with_context(|| {
                    format!(
                        "failed to restore mailbox participant marker for `{session_id}` in `{mailbox_id}`"
                    )
                })?;
        }
        Ok(())
    }
}
