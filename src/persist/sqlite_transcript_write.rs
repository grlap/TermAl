// Split out of persist/mod.rs: owns normalized session/message serialization,
// invalid-session isolation, session/history writes and retained-row
// deletion that preserves quarantined sessions. Does not own transaction
// boundaries, writer admission, global metadata/delegations or the differential
// message-row writer in persist/sqlite_messages.rs.

use super::{PersistStatementGroup, PersistTranscriptBaseline, persist_statement_group_scope};
use crate::MessageSequence;
#[cfg(test)]
use crate::engram::unadmitted::record_test_observation_persist_stat;
use crate::engram::unadmitted::{
    ENGRAM_OBSERVATION_STORAGE_VERSION, EngramObservationEntry, EngramObservationKind,
    PersistedObservationRecord,
};
use crate::persist::{
    PersistTranscriptIdentityConflict, SerializedObservationUpsert, SerializedObservationWrite,
    write_serialized_persisted_messages, write_serialized_session_observations,
};
use crate::persist::{PersistedSessionRecord, validate_remote_proxy_identity};
use crate::wire::Message;
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::collections::{BTreeSet, HashSet};

pub(crate) struct SerializedPersistedMessage {
    pub(crate) position: usize,
    pub(crate) message_id: String,
    pub(crate) value_json: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PersistSessionRejection {
    pub(crate) session_id: String,
    pub(crate) error: String,
}

impl PersistSessionRejection {
    pub(crate) fn new(session_id: &str, error: &anyhow::Error) -> Self {
        Self {
            session_id: session_id.to_owned(),
            error: format!("{error:#}"),
        }
    }

    pub(crate) fn bounded_observation(&self) -> Self {
        Self {
            session_id: self.session_id.chars().take(128).collect(),
            error: self.error.chars().take(1024).collect(),
        }
    }
}

pub(crate) struct SerializedPersistedSession {
    pub(crate) session_id: String,
    // Remote-proxy transcript IDs belong to the peer, never our allocators.
    pub(crate) local_identity_namespace: bool,
    pub(crate) message_start_index: usize,
    // Logical coverage is independent of the sparse upsert list.
    pub(crate) truncate_to: Option<usize>,
    pub(crate) snapshot: MessageSequence,
    pub(crate) prompt_history_value_json: Option<String>,
    pub(crate) value_json: String,
    // The stored text of the passive checkpoint mirror inside `value_json`,
    // when the startup guard would read one out of the row. Lets the write
    // cut check a row it has just written without reading it back.
    pub(crate) checkpoint_mirror: Option<String>,
    pub(crate) observation_write: SerializedObservationWrite,
    pub(crate) messages: Vec<SerializedPersistedMessage>,
}

#[cfg(test)]
thread_local! {
    pub(crate) static PERSIST_MESSAGE_SERIALIZE_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce(&PersistedSessionRecord)>>> =
        std::cell::RefCell::new(None);
}

pub(crate) fn serialize_persisted_session(
    record: &PersistedSessionRecord,
) -> Result<SerializedPersistedSession> {
    serialize_persisted_session_since(record, None)
}

pub(super) fn serialize_persisted_session_since(
    record: &PersistedSessionRecord,
    baseline: Option<&PersistTranscriptBaseline>,
) -> Result<SerializedPersistedSession> {
    #[cfg(test)]
    if let Some(hook) = PERSIST_MESSAGE_SERIALIZE_HOOK.with(|slot| slot.take()) {
        hook(record);
    }
    let remote_proxy_identity = validate_remote_proxy_identity(
        record.remote_id.as_deref(),
        record.remote_session_id.as_deref(),
    )
    .with_context(|| {
        format!(
            "persisted session `{}` has invalid remote proxy identity",
            record.session.id
        )
    })?;
    // Validate the complete captured window, including bodies omitted by the
    // differential baseline. A sparse write cannot prove identity uniqueness.
    let mut identities = HashSet::new();
    for message in &record.session.messages {
        if !identities.insert(message.id()) {
            bail!(
                "persisted session `{}` has duplicate transcript identity",
                record.session.id
            );
        }
    }
    let mut metadata = record.clone_for_sqlite_metadata();
    let retained_end = record
        .message_start_index
        .checked_add(record.session.messages.len())
        .context("persisted transcript position overflow")?;
    let total_message_count = if record.session.messages_loaded {
        retained_end
    } else {
        retained_end.max(
            usize::try_from(record.session.message_count)
                .context("persisted transcript count does not fit this platform")?,
        )
    };
    let prompt_history_value_json = record
        .persist_prompt_history
        .then(|| {
            serde_json::to_string(&record.session.prompt_history)
                .context("failed to serialize persisted prompt history")
        })
        .transpose()?;
    metadata.session.messages.clear();
    // Prompt history has an independent mutation watermark and SQLite row. It
    // must not inflate the metadata JSON rewritten by every streaming commit.
    metadata.session.prompt_history.clear();
    // Engram observation history lives in `session_engram_observations`. Mark
    // the row migrated; `clone_for_sqlite_metadata` already leaves both
    // embedded arrays and `observation_delta` empty without copying bodies.
    metadata.engram_observation_storage_version = Some(ENGRAM_OBSERVATION_STORAGE_VERSION);
    metadata.session.message_count =
        u32::try_from(total_message_count).context("persisted transcript exceeds wire limit")?;
    metadata.session.messages_loaded = total_message_count == 0;
    metadata.message_start_index = 0;

    let observation_write = serialize_persisted_session_observations(record)?;

    let mirror = metadata
        .historical_control
        .get("engramCheckpointOperation")
        .filter(|mirror| !mirror.is_null());
    // Only a row with a mirror is measured, and while it is written: no
    // second pass is made over a row for it.
    let (value_json, nesting) = match mirror {
        Some(_) => persisted_json_with_nesting(&metadata),
        None => serde_json::to_string(&metadata)
            .map(|json| (json, 0))
            .map_err(Into::into),
    }
    .context("failed to serialize persisted session metadata")?;
    // Kept as its stored text, not copied: the write cut decodes it as the
    // startup guard decodes the mirror it extracts from the row, so the
    // ledger comparison is over what the row decodes to, and a number need
    // not decode to the value that wrote it. SQLite extracts nothing from a
    // row it does not read as JSON, so none is kept for a row nested past
    // what it reads.
    let checkpoint_mirror = mirror
        .filter(|_| nesting <= SQLITE_JSON_NESTING)
        .and_then(|mirror| serde_json::to_string(mirror).ok());
    let messages = record
        .session
        .messages
        .iter()
        .enumerate()
        .filter(|(index, _)| {
            let absolute = record.message_start_index + index;
            !baseline.is_some_and(|old| {
                absolute.checked_sub(old.start).is_some_and(|offset| {
                    old.identities.get(offset).is_some_and(|saved| {
                        record.session.messages.matches_identity(*index, saved)
                    })
                })
            })
        })
        .map(|(local_index, message)| {
            let position = record
                .message_start_index
                .checked_add(local_index)
                .context("persisted transcript position overflow")?;
            // Projection is outside StateInner and only visits selected bodies.
            let mut projected;
            let message = if matches!(message, Message::EngramControl { .. }) {
                projected = message.clone();
                if let Message::EngramControl { card, .. } = &mut projected
                    && let Some(cause) = &mut card.causal_failure
                {
                    cause.publication_pending = false;
                }
                &projected
            } else {
                message
            };
            let value_json = serde_json::to_string(message)
                .context("failed to serialize persisted transcript message")?;
            Ok(SerializedPersistedMessage {
                position,
                message_id: message.id().to_owned(),
                value_json,
            })
        })
        .collect::<Result<Vec<_>>>()?;

    Ok(SerializedPersistedSession {
        session_id: record.session.id.clone(),
        local_identity_namespace: remote_proxy_identity.is_none(),
        message_start_index: record.message_start_index,
        truncate_to: (retained_end == total_message_count).then_some(retained_end),
        snapshot: record.session.messages.clone(),
        prompt_history_value_json,
        value_json,
        checkpoint_mirror,
        observation_write,
        messages,
    })
}

fn serialize_persisted_session_observations(
    record: &PersistedSessionRecord,
) -> Result<SerializedObservationWrite> {
    if record.observation_delta_mode {
        let Some(delta) = &record.observation_delta else {
            return Ok(SerializedObservationWrite::NoOp);
        };
        if !delta.full_replace && delta.upserts.is_empty() && delta.deletes.is_empty() {
            return Ok(SerializedObservationWrite::NoOp);
        }
        let mut seen_keys = HashSet::with_capacity(delta.upserts.len());
        let mut upserts = Vec::with_capacity(delta.upserts.len());
        for upsert in &delta.upserts {
            let (kind, turn_ref, value_json) = match &upsert.record {
                PersistedObservationRecord::ClosingJob(job) => (
                    EngramObservationKind::ClosingJob,
                    job.turn_ref().to_owned(),
                    serde_json::to_string(job)
                        .context("failed to serialize persisted closing job")?,
                ),
                PersistedObservationRecord::Report(report) => (
                    EngramObservationKind::Report,
                    report.turn_ref().to_owned(),
                    serde_json::to_string(report)
                        .context("failed to serialize persisted observation report")?,
                ),
            };
            if !seen_keys.insert((kind, turn_ref.clone())) {
                bail!(
                    "persisted session `{}` has duplicate Engram observation key `{}`/`{turn_ref}`",
                    record.session.id,
                    kind.as_sql_str()
                );
            }
            let seq = i64::try_from(upsert.seq)
                .context("persisted Engram observation sequence exceeds SQLite integer range")?;
            #[cfg(test)]
            record_test_observation_persist_stat(|stats| {
                stats.history_encodes += 1;
                stats.history_encoded_bytes += value_json.len();
            });
            upserts.push(SerializedObservationUpsert {
                kind,
                turn_ref,
                seq,
                value_json,
            });
        }
        if delta.full_replace {
            Ok(SerializedObservationWrite::FullReplace { upserts })
        } else {
            Ok(SerializedObservationWrite::Delta {
                upserts,
                deletes: delta.deletes.clone(),
            })
        }
    } else {
        #[cfg(test)]
        record_test_observation_persist_stat(|stats| {
            stats.history_full_snapshot_writes += 1;
        });
        let total =
            record.engram_unadmitted_closing_jobs.len() + record.engram_unadmitted_reports.len();
        let mut seen_keys = HashSet::with_capacity(total);
        let mut upserts = Vec::with_capacity(total);
        for (index, job) in record.engram_unadmitted_closing_jobs.iter().enumerate() {
            let turn_ref = job.turn_ref().to_owned();
            if !seen_keys.insert((EngramObservationKind::ClosingJob, turn_ref.clone())) {
                bail!(
                    "persisted session `{}` has duplicate Engram observation key `closing_job`/`{turn_ref}`",
                    record.session.id
                );
            }
            let seq = i64::try_from(index)
                .context("persisted Engram observation sequence exceeds SQLite integer range")?;
            let value_json =
                serde_json::to_string(job).context("failed to serialize persisted closing job")?;
            #[cfg(test)]
            record_test_observation_persist_stat(|stats| {
                stats.history_encodes += 1;
                stats.history_encoded_bytes += value_json.len();
            });
            upserts.push(SerializedObservationUpsert {
                kind: EngramObservationKind::ClosingJob,
                turn_ref,
                seq,
                value_json,
            });
        }
        for (index, report) in record.engram_unadmitted_reports.iter().enumerate() {
            let turn_ref = report.turn_ref().to_owned();
            if !seen_keys.insert((EngramObservationKind::Report, turn_ref.clone())) {
                bail!(
                    "persisted session `{}` has duplicate Engram observation key `report`/`{turn_ref}`",
                    record.session.id
                );
            }
            let seq = i64::try_from(index)
                .context("persisted Engram observation sequence exceeds SQLite integer range")?;
            let value_json = serde_json::to_string(report)
                .context("failed to serialize persisted observation report")?;
            #[cfg(test)]
            record_test_observation_persist_stat(|stats| {
                stats.history_encodes += 1;
                stats.history_encoded_bytes += value_json.len();
            });
            upserts.push(SerializedObservationUpsert {
                kind: EngramObservationKind::Report,
                turn_ref,
                seq,
                value_json,
            });
        }
        Ok(SerializedObservationWrite::FullReplace { upserts })
    }
}

/// How many arrays and objects SQLite reads inside one another as JSON: it
/// calls a document that opens one more malformed, and extracts nothing from
/// it.
pub(crate) const SQLITE_JSON_NESTING: usize = 1000;

/// `value` as the JSON text `serde_json::to_string` gives, and how many
/// arrays and objects that text opens inside one another at its deepest.
/// Counted as the text is written.
pub(crate) fn persisted_json_with_nesting<T: Serialize>(value: &T) -> Result<(String, usize)> {
    let mut deepest = 0;
    let mut json = Vec::new();
    value.serialize(&mut serde_json::Serializer::with_formatter(
        &mut json,
        NestingFormatter {
            depth: 0,
            deepest: &mut deepest,
        },
    ))?;
    // SAFETY: `serde_json` writes only UTF-8, which `serde_json::to_string`
    // relies on in the same way, and the formatter adds ASCII brackets.
    Ok((unsafe { String::from_utf8_unchecked(json) }, deepest))
}

/// Writes compact JSON, as the default formatter does, and notes the deepest
/// nesting it opens.
struct NestingFormatter<'a> {
    depth: usize,
    deepest: &'a mut usize,
}

impl NestingFormatter<'_> {
    fn open<W: ?Sized + std::io::Write>(
        &mut self,
        writer: &mut W,
        bracket: &[u8],
    ) -> std::io::Result<()> {
        self.depth += 1;
        *self.deepest = (*self.deepest).max(self.depth);
        writer.write_all(bracket)
    }

    fn close<W: ?Sized + std::io::Write>(
        &mut self,
        writer: &mut W,
        bracket: &[u8],
    ) -> std::io::Result<()> {
        self.depth -= 1;
        writer.write_all(bracket)
    }
}

impl serde_json::ser::Formatter for NestingFormatter<'_> {
    fn begin_array<W: ?Sized + std::io::Write>(&mut self, writer: &mut W) -> std::io::Result<()> {
        self.open(writer, b"[")
    }

    fn end_array<W: ?Sized + std::io::Write>(&mut self, writer: &mut W) -> std::io::Result<()> {
        self.close(writer, b"]")
    }

    fn begin_object<W: ?Sized + std::io::Write>(&mut self, writer: &mut W) -> std::io::Result<()> {
        self.open(writer, b"{")
    }

    fn end_object<W: ?Sized + std::io::Write>(&mut self, writer: &mut W) -> std::io::Result<()> {
        self.close(writer, b"}")
    }
}

pub(super) fn serialize_persisted_sessions_with_isolation(
    sessions: &[PersistedSessionRecord],
    rejected: &mut Vec<PersistSessionRejection>,
) -> (Vec<SerializedPersistedSession>, bool) {
    let mut serialized_sessions = Vec::with_capacity(sessions.len());
    let mut any_visible_mirror = false;
    let mut skipped = 0_usize;
    for record in sessions {
        match serialize_persisted_session(record) {
            Ok(session) => {
                any_visible_mirror |= session.checkpoint_mirror.is_some();
                serialized_sessions.push(session);
            }
            Err(err) => {
                skipped += 1;
                rejected.push(PersistSessionRejection::new(&record.session.id, &err));
                eprintln!(
                    "persist> preserving the last good row for invalid in-memory session `{}`: {err:#}",
                    record.session.id
                );
            }
        }
    }
    if skipped > 0 {
        eprintln!(
            "persist> skipped {skipped} invalid in-memory session record(s) while persisting"
        );
    }
    (serialized_sessions, any_visible_mirror)
}

pub(crate) fn write_serialized_persisted_session(
    tx: &rusqlite::Transaction<'_>,
    session: &SerializedPersistedSession,
) -> Result<()> {
    tx.execute(
        "INSERT INTO sessions(id, value_json) VALUES(?1, ?2)
         ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json",
        rusqlite::params![session.session_id, session.value_json],
    )
    .with_context(|| {
        format!(
            "failed to write persisted session metadata for `{}`",
            session.session_id
        )
    })?;
    if let Some(prompt_history_value_json) = &session.prompt_history_value_json {
        tx.execute(
            "INSERT INTO session_prompt_histories(session_id, value_json)
             VALUES(?1, ?2)
             ON CONFLICT(session_id) DO UPDATE SET value_json = excluded.value_json",
            rusqlite::params![session.session_id, prompt_history_value_json],
        )
        .with_context(|| {
            format!(
                "failed to write persisted prompt history for `{}`",
                session.session_id
            )
        })?;
    }
    write_serialized_session_observations(tx, &session.session_id, &session.observation_write)?;
    {
        let _group = persist_statement_group_scope(PersistStatementGroup::TranscriptRows);
        write_serialized_persisted_messages(tx, session)?;
    }
    Ok(())
}

/// Reject only a transcript identity collision, retaining the complete last
/// good session row, history and messages inside the outer transaction.
pub(super) fn write_serialized_persisted_session_isolated(
    tx: &rusqlite::Transaction<'_>,
    session: &SerializedPersistedSession,
) -> Result<Option<PersistSessionRejection>> {
    tx.execute_batch("SAVEPOINT transcript_session_write")?;
    match write_serialized_persisted_session(tx, session) {
        Ok(()) => {
            tx.execute_batch("RELEASE transcript_session_write")?;
            Ok(None)
        }
        Err(error) if error.is::<PersistTranscriptIdentityConflict>() => {
            tx.execute_batch(
                "ROLLBACK TO transcript_session_write; RELEASE transcript_session_write",
            )?;
            Ok(Some(PersistSessionRejection::new(
                &session.session_id,
                &error,
            )))
        }
        Err(error) => Err(error),
    }
}

pub(super) fn remove_missing_persisted_sessions(
    tx: &rusqlite::Transaction<'_>,
    retained_session_ids: &HashSet<&str>,
    quarantined_session_ids: &BTreeSet<String>,
) -> Result<()> {
    let stored_session_ids = {
        let mut statement = tx
            .prepare("SELECT id FROM sessions")
            .context("failed to prepare stored-session replacement")?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .context("failed to query stored sessions for replacement")?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("failed to read stored sessions for replacement")?
    };
    for session_id in stored_session_ids {
        if retained_session_ids.contains(session_id.as_str())
            || quarantined_session_ids.contains(&session_id)
        {
            continue;
        }
        tx.execute(
            "DELETE FROM session_engram_observations WHERE session_id = ?1",
            rusqlite::params![session_id],
        )
        .context("failed to remove stale persisted Engram observations")?;
        tx.execute(
            "DELETE FROM sessions WHERE id = ?1",
            rusqlite::params![session_id],
        )
        .context("failed to remove stale persisted session")?;
    }
    Ok(())
}
