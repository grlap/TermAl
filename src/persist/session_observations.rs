// Owns the normalized `session_engram_observations` table schema, reader-floor
// advancement, single-query boot read, per-session transaction writes, and
// composite-PK point readbacks for session Engram observation history.

use super::{
    SQLITE_IMPORT_RECONCILIATION_SCHEMA_VERSION, SQLITE_METADATA_KEY, SQLITE_SCHEMA_VERSION,
    SQLITE_SESSION_OBSERVATIONS_IMPORT_PREDECESSOR, SQLITE_SESSION_OBSERVATIONS_PREDECESSOR,
    advance_sqlite_reader_floor, metadata_unit_generation, read_metadata_units,
    reject_unsupported_state_schema, required_state_meta_value, sqlite_state_user_table_names,
    validate_current_sqlite_state_schema, validate_no_legacy_embedded_state,
    validate_sqlite_state_schema_for_version,
};
#[cfg(test)]
use crate::engram::unadmitted::record_test_observation_persist_stat;
use crate::engram::unadmitted::{
    EngramObservationEntry, EngramObservationKey, EngramObservationKind, EngramRuntimeClosingJob,
    EngramRuntimeObservationReport,
};
use anyhow::{Context, Result, anyhow, bail};
use rusqlite::OptionalExtension;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

// Standard rowid table (not WITHOUT ROWID) matching `messages` and
// `state_metadata_units` for variable-length JSON payloads. No CHECK on `kind`
// so future kinds remain forward-compatible at the DDL layer; Rust decode
// validates `kind` strictly. Zero secondary indexes.
pub(crate) const SQLITE_SESSION_OBSERVATIONS_SCHEMA_SQL: &str = "
    CREATE TABLE session_engram_observations (
      session_id TEXT NOT NULL,
      kind TEXT NOT NULL,
      turn_ref TEXT NOT NULL,
      seq INTEGER NOT NULL CHECK(seq >= 0),
      value_json TEXT NOT NULL,
      PRIMARY KEY (session_id, kind, turn_ref),
      FOREIGN KEY (session_id) REFERENCES sessions(id) ON DELETE CASCADE
    );
";

pub(crate) fn sqlite_schema_version_has_session_observations_table(version: &str) -> bool {
    matches!(
        version,
        SQLITE_SCHEMA_VERSION | SQLITE_IMPORT_RECONCILIATION_SCHEMA_VERSION
    )
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_SESSION_OBSERVATIONS_FLOOR_FAULT: std::cell::Cell<Option<&'static str>> =
        const { std::cell::Cell::new(None) };
}

fn session_observations_floor_fault(phase: &'static str) -> Result<()> {
    #[cfg(test)]
    if TEST_SESSION_OBSERVATIONS_FLOOR_FAULT.with(|fault| fault.get()) == Some(phase) {
        bail!("injected session-observations reader-floor failure at {phase}");
    }
    #[cfg(not(test))]
    let _ = phase;
    Ok(())
}

fn session_value_has_observation_storage_marker(value: &Value) -> bool {
    value.as_object().is_some_and(|fields| {
        fields.contains_key("engramObservationStorageVersion")
            || fields.contains_key("engram_observation_storage_version")
    })
}

/// Refuses an unversioned `session_engram_observations` table or session
/// storage-version marker while an older reader floor is still active.
pub(super) fn reject_unversioned_session_observations(
    connection: &rusqlite::Connection,
    version: &str,
) -> Result<()> {
    if sqlite_schema_version_has_session_observations_table(version) {
        return Ok(());
    }
    if sqlite_state_user_table_names(connection)?.contains("session_engram_observations") {
        return Err(reject_unsupported_state_schema(
            "`session_engram_observations` table under an unsupported predecessor floor",
        ));
    }
    let refuse = || {
        reject_unsupported_state_schema(
            "session observation storage marker under an unsupported predecessor floor",
        )
    };
    let mut statement = connection.prepare("SELECT value_json FROM sessions")?;
    let rows = statement.query_map([], |row| {
        Ok(row.get_ref(0)?.as_str().ok().map(str::to_owned))
    })?;
    for row in rows {
        let Some(encoded) = row? else {
            continue;
        };
        if let Ok(value) = serde_json::from_str::<Value>(&encoded)
            && session_value_has_observation_storage_marker(&value)
        {
            return Err(refuse());
        }
    }
    if version == "2" {
        let encoded: Option<String> = connection
            .query_row(
                "SELECT value_json FROM app_state WHERE key=?1",
                [SQLITE_METADATA_KEY],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(encoded) = encoded {
            let value: Value = serde_json::from_str(&encoded).map_err(|error| {
                reject_unsupported_state_schema(format!(
                    "persisted state metadata is not valid JSON: {error}"
                ))
            })?;
            if value
                .get("sessions")
                .and_then(Value::as_array)
                .is_some_and(|sessions| {
                    sessions
                        .iter()
                        .any(session_value_has_observation_storage_marker)
                })
            {
                return Err(refuse());
            }
        }
    }
    Ok(())
}

pub(super) fn advance_sqlite_session_observations_reader_floor(
    connection: &rusqlite::Connection,
) -> Result<()> {
    let version = required_state_meta_value(connection, "schema_version")?;
    let successor = match version.as_str() {
        SQLITE_SESSION_OBSERVATIONS_PREDECESSOR => SQLITE_SCHEMA_VERSION,
        SQLITE_SESSION_OBSERVATIONS_IMPORT_PREDECESSOR => {
            SQLITE_IMPORT_RECONCILIATION_SCHEMA_VERSION
        }
        _ => {
            return Err(reject_unsupported_state_schema(
                "unsupported session-observations predecessor",
            ));
        }
    };
    validate_sqlite_state_schema_for_version(connection, &version)?;
    reject_unversioned_session_observations(connection, &version)?;
    let previous = read_metadata_units(connection)?;
    validate_no_legacy_embedded_state(connection)?;
    let generation = metadata_unit_generation(connection)?
        .checked_add(1)
        .ok_or_else(|| anyhow!("metadata generation exhausted"))?;
    session_observations_floor_fault("validated")?;
    connection
        .execute_batch(SQLITE_SESSION_OBSERVATIONS_SCHEMA_SQL)
        .context("failed to create `session_engram_observations` table")?;
    session_observations_floor_fault("table")?;
    connection.execute(
        "UPDATE meta SET value=?1 WHERE key='metadata_units_generation'",
        [generation.to_string()],
    )?;
    advance_sqlite_reader_floor(connection, &version, successor)?;
    session_observations_floor_fault("header")?;
    validate_current_sqlite_state_schema(connection)?;
    if read_metadata_units(connection)? != previous
        || metadata_unit_generation(connection)? != generation
    {
        bail!("session-observations migration changed predecessor metadata");
    }
    validate_no_legacy_embedded_state(connection)?;
    session_observations_floor_fault("readback")?;
    Ok(())
}

#[derive(Clone, Debug)]
pub(crate) struct SerializedObservationUpsert {
    pub(crate) kind: EngramObservationKind,
    pub(crate) turn_ref: String,
    pub(crate) seq: i64,
    pub(crate) value_json: String,
}

#[derive(Clone, Debug)]
pub(crate) enum SerializedObservationWrite {
    NoOp,
    Delta {
        upserts: Vec<SerializedObservationUpsert>,
        deletes: Vec<EngramObservationKey>,
    },
    FullReplace {
        upserts: Vec<SerializedObservationUpsert>,
    },
}

pub(crate) fn write_serialized_session_observations(
    tx: &rusqlite::Connection,
    session_id: &str,
    write: &SerializedObservationWrite,
) -> Result<()> {
    match write {
        SerializedObservationWrite::NoOp => Ok(()),
        SerializedObservationWrite::FullReplace { upserts } => {
            tx.execute(
                "DELETE FROM session_engram_observations WHERE session_id = ?1",
                rusqlite::params![session_id],
            )
            .with_context(|| {
                format!("failed to clear persisted Engram observations for session `{session_id}`")
            })?;
            #[cfg(test)]
            record_test_observation_persist_stat(|stats| {
                stats.history_sql_deletes += 1;
            });
            if !upserts.is_empty() {
                let mut insert = tx
                    .prepare_cached(
                        "INSERT INTO session_engram_observations(session_id, kind, turn_ref, seq, value_json)
                         VALUES(?1, ?2, ?3, ?4, ?5)",
                    )
                    .context("failed to prepare Engram observation replace insert")?;
                for upsert in upserts {
                    insert
                        .execute(rusqlite::params![
                            session_id,
                            upsert.kind.as_sql_str(),
                            &upsert.turn_ref,
                            upsert.seq,
                            &upsert.value_json,
                        ])
                        .with_context(|| {
                            format!(
                                "failed to insert Engram observation `{}`/`{}` for session `{session_id}`",
                                upsert.kind.as_sql_str(),
                                upsert.turn_ref
                            )
                        })?;
                    #[cfg(test)]
                    record_test_observation_persist_stat(|stats| {
                        stats.history_sql_upserts += 1;
                        stats.history_sql_written_bytes += upsert.value_json.len();
                    });
                }
            }
            Ok(())
        }
        SerializedObservationWrite::Delta { upserts, deletes } => {
            if !deletes.is_empty() {
                let mut delete = tx
                    .prepare_cached(
                        "DELETE FROM session_engram_observations
                         WHERE session_id = ?1 AND kind = ?2 AND turn_ref = ?3",
                    )
                    .context("failed to prepare Engram observation delete")?;
                for key in deletes {
                    delete
                        .execute(rusqlite::params![
                            session_id,
                            key.kind.as_sql_str(),
                            &key.turn_ref,
                        ])
                        .with_context(|| {
                            format!(
                                "failed to delete Engram observation `{}`/`{}` for session `{session_id}`",
                                key.kind.as_sql_str(),
                                key.turn_ref
                            )
                        })?;
                    #[cfg(test)]
                    record_test_observation_persist_stat(|stats| {
                        stats.history_sql_deletes += 1;
                    });
                }
            }
            if !upserts.is_empty() {
                let mut upsert_stmt = tx
                    .prepare_cached(
                        "INSERT INTO session_engram_observations(session_id, kind, turn_ref, seq, value_json)
                         VALUES(?1, ?2, ?3, ?4, ?5)
                         ON CONFLICT(session_id, kind, turn_ref) DO UPDATE SET
                           seq = excluded.seq,
                           value_json = excluded.value_json",
                    )
                    .context("failed to prepare Engram observation upsert")?;
                for upsert in upserts {
                    upsert_stmt
                        .execute(rusqlite::params![
                            session_id,
                            upsert.kind.as_sql_str(),
                            &upsert.turn_ref,
                            upsert.seq,
                            &upsert.value_json,
                        ])
                        .with_context(|| {
                            format!(
                                "failed to upsert Engram observation `{}`/`{}` for session `{session_id}`",
                                upsert.kind.as_sql_str(),
                                upsert.turn_ref
                            )
                        })?;
                    #[cfg(test)]
                    record_test_observation_persist_stat(|stats| {
                        stats.history_sql_upserts += 1;
                        stats.history_sql_written_bytes += upsert.value_json.len();
                    });
                }
            }
            Ok(())
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct LoadedSessionObservations {
    pub(crate) closing_jobs: Vec<(u64, EngramRuntimeClosingJob)>,
    pub(crate) reports: Vec<(u64, EngramRuntimeObservationReport)>,
    pub(crate) raw_bytes: usize,
}

impl LoadedSessionObservations {
    pub(crate) fn sort_in_order(&mut self) {
        self.closing_jobs.sort_by(|(seq_a, a), (seq_b, b)| {
            seq_a
                .cmp(seq_b)
                .then_with(|| a.turn_ref().cmp(b.turn_ref()))
        });
        self.reports.sort_by(|(seq_a, a), (seq_b, b)| {
            seq_a
                .cmp(seq_b)
                .then_with(|| a.turn_ref().cmp(b.turn_ref()))
        });
    }
}

#[derive(Debug)]
pub(crate) enum LoadedSessionObservationsOutcome {
    Valid(LoadedSessionObservations),
    Invalid(String),
}

fn decode_observation_row_into(
    target: &mut LoadedSessionObservations,
    seen_keys: &mut HashSet<(EngramObservationKind, String)>,
    kind_raw: &str,
    turn_ref: &str,
    seq: i64,
    value_json: &str,
) -> std::result::Result<(), String> {
    let Some(kind) = EngramObservationKind::from_sql_str(kind_raw) else {
        return Err(format!("unknown observation kind `{kind_raw}`"));
    };
    let Ok(seq_u64) = u64::try_from(seq) else {
        return Err(format!("negative observation seq `{seq}`"));
    };
    if !seen_keys.insert((kind, turn_ref.to_owned())) {
        return Err(format!(
            "duplicate observation key `{}`/`{turn_ref}`",
            kind.as_sql_str()
        ));
    }
    target.raw_bytes += value_json.len();
    match kind {
        EngramObservationKind::ClosingJob => {
            let job: EngramRuntimeClosingJob = serde_json::from_str(value_json)
                .map_err(|err| format!("invalid closing_job payload for `{turn_ref}`: {err}"))?;
            if job.turn_ref() != turn_ref {
                return Err(format!(
                    "closing_job turn_ref mismatch: column `{turn_ref}` vs payload `{}`",
                    job.turn_ref()
                ));
            }
            target.closing_jobs.push((seq_u64, job));
        }
        EngramObservationKind::Report => {
            let report: EngramRuntimeObservationReport = serde_json::from_str(value_json)
                .map_err(|err| format!("invalid report payload for `{turn_ref}`: {err}"))?;
            if report.turn_ref() != turn_ref {
                return Err(format!(
                    "report turn_ref mismatch: column `{turn_ref}` vs payload `{}`",
                    report.turn_ref()
                ));
            }
            target.reports.push((seq_u64, report));
        }
    }
    Ok(())
}

/// Streams all rows from `session_engram_observations` in one query at boot,
/// decodes and validates each row, groups by `session_id`, and sorts each
/// session's decoded vectors in memory by `(seq, turn_ref)`.
pub(crate) fn load_all_session_observations_for_boot(
    connection: &rusqlite::Connection,
) -> Result<HashMap<String, LoadedSessionObservationsOutcome>> {
    #[cfg(test)]
    record_test_observation_persist_stat(|stats| {
        stats.history_boot_queries += 1;
    });
    let mut statement = connection
        .prepare(
            "SELECT session_id, kind, turn_ref, seq, value_json FROM session_engram_observations",
        )
        .context("failed to prepare boot query for `session_engram_observations`")?;
    let mut rows = statement
        .query([])
        .context("failed to query `session_engram_observations` at boot")?;
    let mut grouped: HashMap<
        String,
        std::result::Result<
            (
                LoadedSessionObservations,
                HashSet<(EngramObservationKind, String)>,
            ),
            String,
        >,
    > = HashMap::new();
    while let Some(row) = rows
        .next()
        .context("failed to step `session_engram_observations` at boot")?
    {
        let session_id: String = row
            .get(0)
            .context("invalid `session_id` in `session_engram_observations`")?;
        let entry = grouped
            .entry(session_id)
            .or_insert_with(|| Ok((LoadedSessionObservations::default(), HashSet::new())));
        let Ok((loaded, seen_keys)) = entry else {
            continue;
        };
        let kind_raw = match row.get_ref(1).ok().and_then(|value| value.as_str().ok()) {
            Some(value) => value,
            None => {
                *entry = Err("non-text `kind` column".to_owned());
                continue;
            }
        };
        let turn_ref = match row.get_ref(2).ok().and_then(|value| value.as_str().ok()) {
            Some(value) => value,
            None => {
                *entry = Err("non-text `turn_ref` column".to_owned());
                continue;
            }
        };
        let seq = match row.get::<_, i64>(3) {
            Ok(value) => value,
            Err(err) => {
                *entry = Err(format!("invalid `seq` column: {err}"));
                continue;
            }
        };
        let value_json = match row.get_ref(4).ok().and_then(|value| value.as_str().ok()) {
            Some(value) => value,
            None => {
                *entry = Err("non-text `value_json` column".to_owned());
                continue;
            }
        };
        #[cfg(test)]
        record_test_observation_persist_stat(|stats| {
            stats.history_sql_reads += 1;
            stats.history_sql_read_bytes += value_json.len();
        });
        if let Err(reason) =
            decode_observation_row_into(loaded, seen_keys, kind_raw, turn_ref, seq, value_json)
        {
            *entry = Err(reason);
        }
    }
    let mut out = HashMap::with_capacity(grouped.len());
    for (session_id, result) in grouped {
        match result {
            Ok((mut loaded, _)) => {
                loaded.sort_in_order();
                out.insert(session_id, LoadedSessionObservationsOutcome::Valid(loaded));
            }
            Err(reason) => {
                out.insert(
                    session_id,
                    LoadedSessionObservationsOutcome::Invalid(reason),
                );
            }
        }
    }
    Ok(out)
}

/// Loads all observation rows for one session inside an existing read snapshot.
pub(crate) fn load_session_observations_for_session_in_tx(
    connection: &rusqlite::Connection,
    session_id: &str,
) -> Result<LoadedSessionObservations> {
    let mut statement = connection
        .prepare(
            "SELECT kind, turn_ref, seq, value_json
             FROM session_engram_observations
             WHERE session_id = ?1",
        )
        .context("failed to prepare per-session Engram observation query")?;
    let mut rows = statement
        .query(rusqlite::params![session_id])
        .with_context(|| {
            format!("failed to query Engram observations for session `{session_id}`")
        })?;
    let mut loaded = LoadedSessionObservations::default();
    let mut seen_keys = HashSet::new();
    while let Some(row) = rows
        .next()
        .with_context(|| format!("failed to step Engram observations for session `{session_id}`"))?
    {
        let kind_raw: String = row.get(0)?;
        let turn_ref: String = row.get(1)?;
        let seq: i64 = row.get(2)?;
        let value_json: String = row.get(3)?;
        #[cfg(test)]
        record_test_observation_persist_stat(|stats| {
            stats.history_sql_reads += 1;
            stats.history_sql_read_bytes += value_json.len();
        });
        decode_observation_row_into(
            &mut loaded,
            &mut seen_keys,
            &kind_raw,
            &turn_ref,
            seq,
            &value_json,
        )
        .map_err(|reason| {
            anyhow!("invalid persisted Engram observation for session `{session_id}`: {reason}")
        })?;
    }
    loaded.sort_in_order();
    Ok(loaded)
}

/// Point-reads a single observation record by exact composite primary key inside
/// an existing read snapshot.
pub(crate) fn read_single_session_observation_in_tx(
    connection: &rusqlite::Connection,
    session_id: &str,
    kind: EngramObservationKind,
    turn_ref: &str,
) -> Result<Option<String>> {
    let encoded: Option<String> = connection
        .query_row(
            "SELECT value_json
             FROM session_engram_observations
             WHERE session_id = ?1 AND kind = ?2 AND turn_ref = ?3",
            rusqlite::params![session_id, kind.as_sql_str(), turn_ref],
            |row| row.get(0),
        )
        .optional()
        .with_context(|| {
            format!(
                "failed to point-read Engram observation `{}`/`{turn_ref}` for session `{session_id}`",
                kind.as_sql_str()
            )
        })?;
    #[cfg(test)]
    record_test_observation_persist_stat(|stats| {
        stats.history_sql_reads += 1;
        if let Some(encoded) = &encoded {
            stats.history_sql_read_bytes += encoded.len();
        }
    });
    Ok(encoded)
}
