/*
Per-tick phase timings of the background persist writer.
Owns the timing record of one writer tick (collect, serialize, connection
open and pre-write checks, writer-ticket wait, SQL statements, commit
including any WAL checkpoint SQLite runs inside it, post-commit checks and
fence acknowledgement; a failed phase records its time too), the one
bounded log line a slow tick writes, and the summary a fence deadline
quotes. Does not own the writer loop (state/app_boot.rs), the SQL (persist/mod.rs) or
fence resolution (persist/fence.rs). New file.
*/

use super::observer::{PersistObservedMetric, PersistObservedStatements, PersistTickId};
use std::fmt::Write;
use std::time::Duration;

/// A tick at least this slow writes one log line; faster ticks write none.
pub(crate) const PERSIST_SLOW_TICK_LOG_THRESHOLD: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PersistTickTimings {
    pub(crate) collect: Duration,
    pub(crate) serialize: Duration,
    /// Opening the cached connection (a reopen after a failed tick reruns
    /// schema setup) and the pre-write redirection check.
    pub(crate) open: Duration,
    pub(crate) ticket_wait: Duration,
    pub(crate) statements: Duration,
    /// COMMIT, which includes a WAL checkpoint when SQLite runs one there.
    pub(crate) commit: Duration,
    pub(crate) post_commit: Duration,
    pub(crate) acknowledge: Duration,
}

impl PersistTickTimings {
    pub(crate) fn total(&self) -> Duration {
        self.collect
            + self.serialize
            + self.open
            + self.ticket_wait
            + self.statements
            + self.commit
            + self.post_commit
            + self.acknowledge
    }

    pub(crate) fn summary(&self) -> String {
        format!(
            "collect {} ms, serialize {} ms, open {} ms, writer ticket {} ms, \
             statements {} ms, commit {} ms, post-commit {} ms, acknowledge {} ms",
            self.collect.as_millis(),
            self.serialize.as_millis(),
            self.open.as_millis(),
            self.ticket_wait.as_millis(),
            self.statements.as_millis(),
            self.commit.as_millis(),
            self.post_commit.as_millis(),
            self.acknowledge.as_millis(),
        )
    }

    pub(super) fn is_slow(&self) -> bool {
        self.total() >= PERSIST_SLOW_TICK_LOG_THRESHOLD
    }

    pub(super) fn slow_log_line(
        &self,
        id: PersistTickId,
        sample: &PersistObservedStatements,
    ) -> String {
        let mut line = format!(
            "[termal] slow persist tick ({} ms): {} ({id})",
            self.total().as_millis(),
            self.summary()
        );
        if sample.measured {
            line.push_str(" groups(us/statements/fullscan_steps)");
            for (name, group) in [
                ("metadata_units", &sample.metadata_units),
                ("sessions", &sample.sessions),
                ("transcript_rows", &sample.transcript_rows),
                ("delegations", &sample.delegations),
                ("other", &sample.other),
            ] {
                let _ = write!(
                    line,
                    " {name}={}/{}/{}",
                    group.elapsed_us, group.statements, group.fullscan_steps
                );
            }
        } else {
            line.push_str(" groups=unavailable");
        }
        // Cache counters may be available even without statement tracing.
        for (name, counter) in [
            ("cache_hits", &sample.sqlite.cache_hits),
            ("cache_misses", &sample.sqlite.cache_misses),
            ("cache_writes", &sample.sqlite.cache_writes),
            ("fullscan_steps", &sample.sqlite.fullscan_steps),
        ] {
            let _ = write!(line, " {name}=");
            match counter {
                PersistObservedMetric::Unavailable => line.push_str("unavailable"),
                PersistObservedMetric::Measured { value } => {
                    let _ = write!(line, "{value}");
                }
            }
        }
        line
    }
}
