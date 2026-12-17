// Owns the joint obligation reader floor after the complete ordinary-handoff
// contract. Does not rewrite session rows, infer grant state or settle duties.

use super::{
    PersistCheckpointMirrorLedgerMismatch, SQLITE_CHECKPOINT_RESULT_PREDECESSOR,
    SQLITE_DIRECT_PROMPT_DELIVERY_IMPORT_PREDECESSOR, SQLITE_DIRECT_PROMPT_DELIVERY_PREDECESSOR,
    SQLITE_DIRECT_PROMPT_IMPORT_PREDECESSOR, SQLITE_DIRECT_PROMPT_PREDECESSOR,
    SQLITE_METADATA_UNITS_VERSION, SQLITE_NATIVE_TEST_COMPLETION_IMPORT_PREDECESSOR,
    SQLITE_NATIVE_TEST_COMPLETION_PREDECESSOR, SQLITE_OBSERVATION_PREDECESSOR,
    SQLITE_OBSERVATION_SCHEMA_VERSION, SQLITE_PROMPT_HISTORY_STORAGE_KEY,
    SQLITE_PROMPT_HISTORY_STORAGE_VERSION, SQLITE_TEST_REQUEST_CUSTODY_IMPORT_PREDECESSOR,
    SQLITE_TEST_REQUEST_CUSTODY_PREDECESSOR,
};
use crate::engram::host_adapter::sha256_hex;
use crate::engram::session_obligations::{
    ENGRAM_SESSION_OBLIGATION_MAX_BYTES, EngramCheckpointAttemptResult, EngramCheckpointOperation,
    EngramSessionObligationLedger, EngramUnsettledControlImage,
};
use crate::persist::PersistedState;
use crate::persist::persist_observe_metadata_commit;
use crate::persist::validate_optional_federation_host_identity;
use crate::persist::{
    CURRENT_SQLITE_STATE_TABLE_COLUMNS, METADATA_UNIT_PREDECESSOR_FIELDS, PersistMetadataUnitCache,
    PersistMetadataUnitKey, PersistMetadataUnitSummaries, PersistMetadataUnitSummary,
    PersistMetadataUnitValue, PersistMetadataUnits, PersistMetadataVerifiedPrevious,
    SQLITE_METADATA_UNITS_SCHEMA, SerializedPersistedSession,
    advance_sqlite_native_test_completion_reader_floor, metadata_unit_generation,
    metadata_unit_matches_previous, metadata_units_to_value, metadata_value_to_units,
    prepare_sqlite_native_test_completion_reader_floor, project_metadata_units,
    read_metadata_units_for_field, read_metadata_units_unchecked, read_persisted_metadata_field,
    read_persisted_metadata_json, read_verified_previous_unit,
    reject_invalid_persisted_state_metadata_shape, reject_unsupported_state_schema,
    reject_unversioned_native_test_custody, required_state_meta_value, sqlite_state_schema_header,
    summarize_metadata_units, validate_current_sqlite_state_schema,
    validate_metadata_unit_inventory_for_floor, validate_no_legacy_embedded_state,
    validate_sqlite_state_schema_for_version, validate_sqlite_state_table_columns,
    write_metadata_units,
};
use crate::state::StateInner;
use anyhow::{Context, Result, anyhow, bail};
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_CHECKPOINT_MIRROR_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static TEST_BEFORE_OBLIGATION_MIGRATION_BEGIN: std::cell::RefCell<Option<Box<dyn FnOnce()>>>
        = const { std::cell::RefCell::new(None) };
}

// Safety metadata is read before ordinary session filtering. A discarded row
// cannot discard its metadata duty; a present mirror must match it exactly.
pub(crate) fn validate_sqlite_checkpoint_mirrors(
    connection: &rusqlite::Connection,
    ledger: &EngramSessionObligationLedger,
) -> Result<()> {
    let mut statement = connection.prepare(
        "SELECT id, json_extract(value_json, '$.engramCheckpointOperation') FROM sessions
         WHERE json_valid(value_json)
           AND json_type(value_json, '$.engramCheckpointOperation') IS NOT NULL
           AND json_type(value_json, '$.engramCheckpointOperation') != 'null'",
    )?;
    #[cfg(test)]
    TEST_CHECKPOINT_MIRROR_SCANS.with(|count| count.set(count.get() + 1));
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (session_id, encoded) = row?;
        validate_sqlite_checkpoint_mirror(&session_id, &encoded, ledger)?;
    }
    Ok(())
}

pub(super) fn validate_sqlite_checkpoint_mirror(
    session_id: &str,
    encoded: &str,
    ledger: &EngramSessionObligationLedger,
) -> Result<()> {
    let raw = decode_sqlite_checkpoint_mirror(encoded)?;
    let operation: EngramCheckpointOperation = serde_json::from_value(raw.clone())
        .map_err(reject_invalid_persisted_state_metadata_shape)?;
    if operation.protection.local_session_id != session_id
        || serde_json::to_value(&operation)? != raw
        || !ledger
            .checkpoint_operations
            .iter()
            .any(|protected| serde_json::to_value(protected).ok().as_ref() == Some(&raw))
    {
        return Err(reject_unsupported_state_schema(
            "existing checkpoint mirror lacks its exact metadata protection",
        ));
    }
    Ok(())
}

pub(super) fn validate_sqlite_obligation_metadata(connection: &rusqlite::Connection) -> Result<()> {
    let value = read_persisted_metadata_field(connection, "engramSessionObligations")?.ok_or_else(
        || {
            reject_unsupported_state_schema(
                "missing mandatory Engram session obligation ledger".to_owned(),
            )
        },
    )?;
    let encoded = serde_json::to_string(&value)?;
    if encoded.len() > ENGRAM_SESSION_OBLIGATION_MAX_BYTES {
        return Err(reject_unsupported_state_schema(
            "Engram obligation ledger capacity exceeded".to_owned(),
        ));
    }
    serde_json::from_str::<EngramSessionObligationLedger>(&encoded)
        .map_err(reject_invalid_persisted_state_metadata_shape)?;
    Ok(())
}

// The existing metadata cache keeps only owner/digest lookups for its exact
// ledger field. A warm unchanged field shares the index (or keeps it deferred
// as `None` when prior cuts took the clean no-mirror fast path); changed units
// rebuild it once. This adds no session inventory scan to the writer.
pub(crate) type PersistCheckpointMirrorIndex = BTreeMap<String, (String, String)>;

// A mirror from its stored text, refused as the startup guard refuses one
// it cannot decode.
fn decode_sqlite_checkpoint_mirror(stored: &str) -> Result<Value> {
    serde_json::from_str(stored).map_err(reject_invalid_persisted_state_metadata_shape)
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TestCheckpointWriteCutStats {
    pub(crate) fast_path_skips: usize,
    pub(crate) full_validations: usize,
    pub(crate) ledger_parses: usize,
    pub(crate) index_builds: usize,
    pub(crate) committed_id_collections: usize,
    pub(crate) written_map_entries: usize,
    pub(crate) owners_visited: usize,
    pub(crate) statements_prepared: usize,
    pub(crate) mirror_decodes: usize,
    pub(crate) digest_checks: usize,
    pub(crate) row_probes: usize,
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_CHECKPOINT_WRITE_CUT_WORK: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
    pub(crate) static TEST_CHECKPOINT_WRITE_CUT_STATS: std::cell::Cell<TestCheckpointWriteCutStats> =
        const {
            std::cell::Cell::new(TestCheckpointWriteCutStats {
                fast_path_skips: 0,
                full_validations: 0,
                ledger_parses: 0,
                index_builds: 0,
                committed_id_collections: 0,
                written_map_entries: 0,
                owners_visited: 0,
                statements_prepared: 0,
                mirror_decodes: 0,
                digest_checks: 0,
                row_probes: 0,
            })
        };
}

#[cfg(test)]
pub(crate) fn reset_test_checkpoint_write_cut_stats() {
    TEST_CHECKPOINT_WRITE_CUT_WORK.with(|work| work.set((0, 0)));
    TEST_CHECKPOINT_WRITE_CUT_STATS.with(|stats| stats.set(TestCheckpointWriteCutStats::default()));
}

#[cfg(test)]
pub(crate) fn test_checkpoint_write_cut_stats() -> TestCheckpointWriteCutStats {
    TEST_CHECKPOINT_WRITE_CUT_STATS.with(|stats| stats.get())
}

#[cfg(test)]
pub(crate) fn record_test_checkpoint_write_cut_stat(
    update: impl FnOnce(&mut TestCheckpointWriteCutStats),
) {
    TEST_CHECKPOINT_WRITE_CUT_STATS.with(|slot| {
        let mut stats = slot.get();
        update(&mut stats);
        slot.set(stats);
    });
}

pub(super) fn checkpoint_ledger_units(
    units: &PersistMetadataUnits,
) -> impl Iterator<Item = (&PersistMetadataUnitKey, &PersistMetadataUnitValue)> {
    let field = "engramSessionObligations";
    units
        .range((field.to_owned(), String::new())..)
        .take_while(move |((name, _), _)| name == field)
}

fn checkpoint_ledger_summaries(
    units: &PersistMetadataUnitSummaries,
) -> impl Iterator<Item = (&PersistMetadataUnitKey, &PersistMetadataUnitSummary)> {
    let field = "engramSessionObligations";
    units
        .range((field.to_owned(), String::new())..)
        .take_while(move |((name, _), _)| name == field)
}

fn has_checkpoint_ledger_summaries(units: &PersistMetadataUnitSummaries) -> bool {
    checkpoint_ledger_summaries(units).next().is_some()
}

fn checkpoint_ledger_matches_previous(
    connection: Option<&rusqlite::Connection>,
    previous: &PersistMetadataUnitSummaries,
    loaded_previous: Option<&PersistMetadataUnits>,
    verified_previous: &mut PersistMetadataVerifiedPrevious,
    desired: &PersistMetadataUnits,
) -> Result<bool> {
    let mut prev_iter = checkpoint_ledger_summaries(previous);
    let mut des_iter = checkpoint_ledger_units(desired);
    loop {
        match (prev_iter.next(), des_iter.next()) {
            (Some((prev_key, prev_summary)), Some((des_key, des_val))) => {
                if prev_key != des_key
                    || !metadata_unit_matches_previous(
                        connection,
                        loaded_previous,
                        verified_previous,
                        prev_key,
                        prev_summary,
                        des_val,
                    )?
                {
                    return Ok(false);
                }
            }
            (None, None) => return Ok(true),
            _ => return Ok(false),
        }
    }
}

fn read_previous_obligation_units(
    connection: &rusqlite::Connection,
    previous: &PersistMetadataUnitSummaries,
    verified_previous: &mut PersistMetadataVerifiedPrevious,
) -> Result<PersistMetadataUnits> {
    let mut stored = PersistMetadataUnits::new();
    for (key, _) in checkpoint_ledger_summaries(previous) {
        if let Some(value) = read_verified_previous_unit(connection, verified_previous, key)? {
            stored.insert(key.clone(), value.clone());
        }
    }
    Ok(stored)
}

fn checkpoint_index_from_connection(
    connection: &rusqlite::Connection,
) -> Result<Option<Arc<PersistCheckpointMirrorIndex>>> {
    let stored = read_metadata_units_for_field(connection, "engramSessionObligations")?;
    checkpoint_index_from_units(&stored)
}

pub(super) fn parse_checkpoint_ledger_units(
    units: &PersistMetadataUnits,
) -> Result<Option<EngramSessionObligationLedger>> {
    let field = "engramSessionObligations";
    // Reuse the ordinary object/count/entry codec. The ledger is a descriptor
    // plus member units, including the aggregate checkpointOperations array.
    let selected = checkpoint_ledger_units(units)
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect::<PersistMetadataUnits>();
    if selected.is_empty() {
        return Ok(None);
    }
    #[cfg(test)]
    record_test_checkpoint_write_cut_stat(|stats| stats.ledger_parses += 1);
    let mut fields = metadata_units_to_value(&selected)?;
    let value = fields
        .as_object_mut()
        .and_then(|fields| fields.remove(field))
        .ok_or_else(|| anyhow!("missing Engram obligation ledger descriptor"))?;
    if serde_json::to_vec(&value)?.len() > ENGRAM_SESSION_OBLIGATION_MAX_BYTES {
        bail!("Engram obligation ledger capacity exceeded");
    }
    let ledger: EngramSessionObligationLedger =
        serde_json::from_value(value).map_err(reject_invalid_persisted_state_metadata_shape)?;
    Ok(Some(ledger))
}

fn checkpoint_index_from_ledger(
    ledger: EngramSessionObligationLedger,
) -> Result<Arc<PersistCheckpointMirrorIndex>> {
    #[cfg(test)]
    TEST_CHECKPOINT_WRITE_CUT_WORK.with(|work| {
        let (builds, probes) = work.get();
        work.set((builds + 1, probes));
    });
    #[cfg(test)]
    record_test_checkpoint_write_cut_stat(|stats| stats.index_builds += 1);
    let mut index = BTreeMap::new();
    for operation in ledger.checkpoint_operations {
        let raw = serde_json::to_value(&operation)?;
        #[cfg(test)]
        record_test_checkpoint_write_cut_stat(|stats| stats.digest_checks += 1);
        index.insert(
            operation.original.id,
            (
                operation.protection.local_session_id,
                sha256_hex(&serde_json::to_vec(&raw)?),
            ),
        );
    }
    Ok(Arc::new(index))
}

pub(crate) fn checkpoint_index_from_units(
    units: &PersistMetadataUnits,
) -> Result<Option<Arc<PersistCheckpointMirrorIndex>>> {
    let Some(ledger) = parse_checkpoint_ledger_units(units)? else {
        return Ok(None);
    };
    Ok(Some(checkpoint_index_from_ledger(ledger)?))
}

#[cfg(test)]
pub(crate) fn checkpoint_write_cut_index(
    previous: &PersistMetadataUnits,
    desired: &PersistMetadataUnits,
    cached: Option<&PersistMetadataUnitCache>,
) -> Result<(Option<Arc<PersistCheckpointMirrorIndex>>, BTreeSet<String>)> {
    let (index, _deferred, owners) = checkpoint_write_cut_index_with_previous(
        previous,
        desired,
        cached.and_then(|cache| cache.checkpoint_index.as_ref()),
        cached.is_some(),
    )?;
    Ok((index, owners))
}

#[cfg(test)]
pub(crate) fn checkpoint_write_cut_index_with_previous(
    previous: &PersistMetadataUnits,
    desired: &PersistMetadataUnits,
    cached_previous_index: Option<&Arc<PersistCheckpointMirrorIndex>>,
    has_validated_previous_ledger: bool,
) -> Result<(
    Option<Arc<PersistCheckpointMirrorIndex>>,
    Option<EngramSessionObligationLedger>,
    BTreeSet<String>,
)> {
    let previous_summaries = summarize_metadata_units(previous);
    let mut verified_previous = PersistMetadataVerifiedPrevious::new();
    checkpoint_write_cut_index_with_summary_previous(
        None,
        &previous_summaries,
        Some(previous),
        &mut verified_previous,
        desired,
        cached_previous_index,
        has_validated_previous_ledger,
    )
}

pub(crate) fn checkpoint_write_cut_index_with_summary_previous(
    connection: Option<&rusqlite::Connection>,
    previous: &PersistMetadataUnitSummaries,
    loaded_previous: Option<&PersistMetadataUnits>,
    verified_previous: &mut PersistMetadataVerifiedPrevious,
    desired: &PersistMetadataUnits,
    cached_previous_index: Option<&Arc<PersistCheckpointMirrorIndex>>,
    has_validated_previous_ledger: bool,
) -> Result<(
    Option<Arc<PersistCheckpointMirrorIndex>>,
    Option<EngramSessionObligationLedger>,
    BTreeSet<String>,
)> {
    let field = "engramSessionObligations";
    if checkpoint_ledger_matches_previous(
        connection,
        previous,
        loaded_previous,
        verified_previous,
        desired,
    )? {
        if has_validated_previous_ledger {
            return Ok((cached_previous_index.cloned(), None, BTreeSet::new()));
        }
        // Unchanged ledger on a cold cache or full write: validate its
        // descriptor, capacity, and schema once without hashing retained
        // operations, and pass the validated ledger to the same transaction's
        // write-cut validator so a fallback check builds the index directly
        // without re-decoding.
        let deferred = parse_checkpoint_ledger_units(desired)?;
        return Ok((None, deferred, BTreeSet::new()));
    }
    let previous_ledger = if has_validated_previous_ledger {
        None
    } else {
        match loaded_previous {
            Some(loaded) => parse_checkpoint_ledger_units(loaded)?,
            None => match connection {
                Some(connection) => {
                    let stored =
                        read_previous_obligation_units(connection, previous, verified_previous)?;
                    parse_checkpoint_ledger_units(&stored)?
                }
                None => None,
            },
        }
    };
    let next_ledger = parse_checkpoint_ledger_units(desired)?;
    let checkpoint_ops_key = (field.to_owned(), "/checkpointOperations".to_owned());
    let previous_has_ledger = if has_validated_previous_ledger {
        has_checkpoint_ledger_summaries(previous)
    } else {
        previous_ledger.is_some()
    };
    let checkpoint_ops_unchanged = if previous_has_ledger && next_ledger.is_some() {
        match (
            previous.get(&checkpoint_ops_key),
            desired.get(&checkpoint_ops_key),
        ) {
            (Some(prev_ops), Some(des_ops)) => metadata_unit_matches_previous(
                connection,
                loaded_previous,
                verified_previous,
                &checkpoint_ops_key,
                prev_ops,
                des_ops,
            )?,
            _ => false,
        }
    } else if !previous_has_ledger {
        next_ledger
            .as_ref()
            .is_some_and(|ledger| ledger.checkpoint_operations.is_empty())
    } else {
        false
    };
    if checkpoint_ops_unchanged {
        // Non-checkpoint ledger fields (such as `entries`) changed, or an
        // initial empty ledger was created, while `checkpointOperations`
        // remained unchanged. Preserve full ledger validation above without
        // building or hashing the checkpoint index or traversing owners.
        if has_validated_previous_ledger
            && previous_has_ledger
            && let Some(index) = cached_previous_index
        {
            return Ok((Some(Arc::clone(index)), None, BTreeSet::new()));
        }
        return Ok((None, next_ledger, BTreeSet::new()));
    }
    let previous_index = match (
        has_validated_previous_ledger,
        cached_previous_index,
        previous_ledger,
    ) {
        (true, Some(index), _) => Some(Arc::clone(index)),
        (true, None, _) => match loaded_previous {
            Some(loaded) => checkpoint_index_from_units(loaded)?,
            None => match connection {
                Some(connection) => {
                    let stored =
                        read_previous_obligation_units(connection, previous, verified_previous)?;
                    checkpoint_index_from_units(&stored)?
                }
                None => None,
            },
        },
        (false, _, Some(ledger)) => Some(checkpoint_index_from_ledger(ledger)?),
        (false, _, None) => None,
    };
    let next_index = next_ledger.map(checkpoint_index_from_ledger).transpose()?;
    let mut owners = BTreeSet::new();
    if let Some(old) = &previous_index {
        for (id, value) in old.iter() {
            if next_index.as_ref().and_then(|next| next.get(id)) != Some(value) {
                owners.insert(value.0.clone());
            }
        }
    }
    if let Some(next) = &next_index {
        for (id, value) in next.iter() {
            if previous_index.as_ref().and_then(|old| old.get(id)) != Some(value) {
                owners.insert(value.0.clone());
            }
        }
    }
    Ok((next_index, None, owners))
}

/// Summary of the session writes submitted in this transaction for the
/// pre-commit checkpoint write-cut check.
pub(crate) enum CheckpointWriteCutWrites<'a> {
    /// Every submitted session serialized and committed its savepoint;
    /// `any_visible_mirror` was derived during the existing serialization pass.
    AllCommitted { any_visible_mirror: bool },
    /// General path used when a submitted row failed serialization or rolled
    /// back its savepoint, or when a caller supplies an explicit committed ID
    /// list (including duplicate IDs with mixed outcomes).
    CommittedIds(&'a [&'a str]),
}

/// Test-only shim forwarding an explicit committed-ID slice into
/// [`validate_sqlite_checkpoint_write_cut_with_writes`].
#[cfg(test)]
pub(crate) fn validate_sqlite_checkpoint_write_cut(
    connection: &rusqlite::Connection,
    metadata: &mut PersistMetadataUnitCache,
    sessions: &[SerializedPersistedSession],
    committed_session_ids: &[&str],
) -> Result<()> {
    validate_sqlite_checkpoint_write_cut_with_writes(
        connection,
        metadata,
        sessions,
        CheckpointWriteCutWrites::CommittedIds(committed_session_ids),
    )
}

// Validate the effective transaction after writes/deletes, before COMMIT.
// Check only changed rows and owners of changed/retired ledger operations.
// Deferred and quarantined owners are included by the ledger diff. A rejected
// cut leaves source stamps/watermark unadopted for a fresh collector retry.
//
// Callers must pass `CheckpointWriteCutWrites::AllCommitted` only when every
// submitted session serialized and committed its savepoint without rejection
// or rollback, with `any_visible_mirror` reflecting whether any serialized row
// kept a SQLite-visible `checkpoint_mirror`. When the mandatory obligation
// ledger is present, no checkpoint owner changed in this cut, and `writes` is
// `AllCommitted { any_visible_mirror: false }`, the cut is a provable no-op
// and returns without building the digest index, per-batch maps, owner
// traversal, readback statement, mirror decoding, or probes.
//
// Otherwise, a session whose every write in this transaction committed holds
// exactly the last row serialized for it, so its mirror is checked from memory.
// Every other owner is read back: a session with a rolled-back write keeps an
// earlier image, and a ledger owner outside the batch was never serialized
// here.
//
// By either route the mirror judged is the one the startup guard
// (`validate_sqlite_checkpoint_mirrors`) finds in the row, decoded from its
// stored text, so a cut that passes leaves a store that opens.
pub(crate) fn validate_sqlite_checkpoint_write_cut_with_writes(
    connection: &rusqlite::Connection,
    metadata: &mut PersistMetadataUnitCache,
    sessions: &[SerializedPersistedSession],
    writes: CheckpointWriteCutWrites<'_>,
) -> Result<()> {
    let deferred_ledger = metadata.deferred_checkpoint_ledger.take();
    if metadata.checkpoint_index.is_none()
        && deferred_ledger.is_none()
        && !has_checkpoint_ledger_summaries(&metadata.units)
    {
        return Err(anyhow!(
            "missing mandatory Engram session obligation ledger"
        ));
    }
    if metadata.changed_checkpoint_owners.is_empty()
        && matches!(
            writes,
            CheckpointWriteCutWrites::AllCommitted {
                any_visible_mirror: false,
            }
        )
    {
        #[cfg(test)]
        record_test_checkpoint_write_cut_stat(|stats| stats.fast_path_skips += 1);
        return Ok(());
    }
    let index = match &metadata.checkpoint_index {
        Some(index) => Arc::clone(index),
        None => {
            let built = match deferred_ledger {
                Some(ledger) => checkpoint_index_from_ledger(ledger)?,
                None => checkpoint_index_from_connection(connection)?
                    .ok_or_else(|| anyhow!("missing mandatory Engram session obligation ledger"))?,
            };
            metadata.checkpoint_index = Some(Arc::clone(&built));
            built
        }
    };
    #[cfg(test)]
    record_test_checkpoint_write_cut_stat(|stats| stats.full_validations += 1);
    // Each serialized session's last row, and how many of its writes are
    // still to be matched by a committed one.
    let mut written = HashMap::<&str, (&SerializedPersistedSession, usize)>::new();
    match writes {
        CheckpointWriteCutWrites::AllCommitted { .. } => {
            for session in sessions {
                written.insert(session.session_id.as_str(), (session, 0));
            }
        }
        CheckpointWriteCutWrites::CommittedIds(committed_session_ids) => {
            for session in sessions {
                let count = written
                    .get(session.session_id.as_str())
                    .map_or(0, |(_, count)| *count);
                written.insert(session.session_id.as_str(), (session, count + 1));
            }
            for session_id in committed_session_ids {
                if let Some((_, uncommitted)) = written.get_mut(session_id) {
                    *uncommitted = uncommitted.saturating_sub(1);
                }
            }
        }
    }
    #[cfg(test)]
    record_test_checkpoint_write_cut_stat(|stats| stats.written_map_entries += written.len());
    let mut owners = metadata.changed_checkpoint_owners.clone();
    owners.extend(sessions.iter().map(|session| session.session_id.clone()));
    let mut statement = connection.prepare_cached("SELECT value_json FROM sessions WHERE id=?1")?;
    #[cfg(test)]
    record_test_checkpoint_write_cut_stat(|stats| stats.statements_prepared += 1);
    for owner in owners {
        #[cfg(test)]
        record_test_checkpoint_write_cut_stat(|stats| stats.owners_visited += 1);
        let committed = written
            .get(owner.as_str())
            .filter(|(_, uncommitted)| *uncommitted == 0)
            .map(|(row, _)| *row);
        let mirror = if let Some(row) = committed {
            row.checkpoint_mirror
                .as_deref()
                .map(|stored| {
                    #[cfg(test)]
                    record_test_checkpoint_write_cut_stat(|stats| stats.mirror_decodes += 1);
                    decode_sqlite_checkpoint_mirror(stored)
                })
                .transpose()?
        } else {
            #[cfg(test)]
            TEST_CHECKPOINT_WRITE_CUT_WORK.with(|work| {
                let (builds, probes) = work.get();
                work.set((builds, probes + 1));
            });
            #[cfg(test)]
            record_test_checkpoint_write_cut_stat(|stats| stats.row_probes += 1);
            let encoded: Option<String> =
                statement.query_row([&owner], |row| row.get(0)).optional()?;
            // Missing rows can retain independent teardown duties.
            match encoded.map(|encoded| serde_json::from_str::<Value>(&encoded)) {
                None => None,
                Some(Ok(mut row)) => row
                    .get_mut("engramCheckpointOperation")
                    .map(Value::take)
                    .filter(|mirror| !mirror.is_null()),
                // The startup reader quarantines a row it cannot decode
                // whole, but the startup guard still finds the row's mirror
                // and refuses the store over it. Take the mirror from the
                // rows that guard reads, as the JSON text stored: `->` keeps
                // a mirror that is a string a string, as decoding the row
                // would.
                Some(Err(_)) => connection
                    .query_row(
                        "SELECT value_json -> '$.engramCheckpointOperation' FROM sessions
                         WHERE id=?1 AND json_valid(value_json)
                           AND json_type(value_json, '$.engramCheckpointOperation') IS NOT NULL
                           AND json_type(value_json, '$.engramCheckpointOperation') != 'null'",
                        [&owner],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()?
                    .as_deref()
                    .map(|stored| {
                        #[cfg(test)]
                        record_test_checkpoint_write_cut_stat(|stats| stats.mirror_decodes += 1);
                        decode_sqlite_checkpoint_mirror(stored)
                    })
                    .transpose()?,
            }
        };
        let Some(mirror) = mirror else {
            continue;
        };
        let operation: EngramCheckpointOperation = serde_json::from_value(mirror.clone())
            .map_err(reject_invalid_persisted_state_metadata_shape)?;
        if operation.protection.local_session_id != owner
            || serde_json::to_value(&operation)? != mirror
        {
            bail!("existing checkpoint mirror lacks its exact metadata protection");
        }
        #[cfg(test)]
        record_test_checkpoint_write_cut_stat(|stats| stats.digest_checks += 1);
        // Owner-correct and canonical, yet not what this cut's ledger selects:
        // a relational race the next coherent collection repairs, typed so
        // its fences wait for that retry (`PersistCheckpointMirrorLedgerMismatch`).
        if index.get(&operation.original.id)
            != Some(&(owner, sha256_hex(&serde_json::to_vec(&mirror)?)))
        {
            return Err(PersistCheckpointMirrorLedgerMismatch.into());
        }
    }
    Ok(())
}

pub(super) fn is_sqlite_obligation_predecessor(version: &str) -> bool {
    matches!(
        version,
        "2" | "2-metadata-units-1"
            | SQLITE_METADATA_UNITS_VERSION
            | SQLITE_OBSERVATION_PREDECESSOR
            | SQLITE_OBSERVATION_SCHEMA_VERSION
    )
}

pub(super) fn prepare_sqlite_obligation_reader_floor(
    connection: &rusqlite::Connection,
    for_load: bool,
) -> Result<Option<PersistedState>> {
    let (_, version) = sqlite_state_schema_header(connection)?;
    if matches!(
        version.as_str(),
        SQLITE_NATIVE_TEST_COMPLETION_PREDECESSOR
            | SQLITE_TEST_REQUEST_CUSTODY_PREDECESSOR
            | SQLITE_TEST_REQUEST_CUSTODY_IMPORT_PREDECESSOR
            | SQLITE_NATIVE_TEST_COMPLETION_IMPORT_PREDECESSOR
            | SQLITE_DIRECT_PROMPT_PREDECESSOR
            | SQLITE_DIRECT_PROMPT_IMPORT_PREDECESSOR
            | SQLITE_DIRECT_PROMPT_DELIVERY_PREDECESSOR
            | SQLITE_DIRECT_PROMPT_DELIVERY_IMPORT_PREDECESSOR
    ) {
        return prepare_sqlite_native_test_completion_reader_floor(connection, for_load);
    }
    if version == SQLITE_CHECKPOINT_RESULT_PREDECESSOR {
        return prepare_sqlite_checkpoint_result_reader_floor(connection, for_load);
    }
    if !is_sqlite_obligation_predecessor(&version) {
        validate_current_sqlite_state_schema(connection)?;
        return if for_load {
            validate_no_legacy_embedded_state(connection)
        } else {
            validate_sqlite_obligation_metadata(connection)?;
            Ok(None)
        };
    }
    #[cfg(test)]
    {
        let hook = TEST_BEFORE_OBLIGATION_MIGRATION_BEGIN.with(|hook| hook.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }
    let transaction =
        rusqlite::Transaction::new_unchecked(connection, rusqlite::TransactionBehavior::Immediate)
            .context("failed to begin joint state reader-floor migration")?;
    let (actual_tables, mut version) = sqlite_state_schema_header(&transaction)?;
    if is_sqlite_obligation_predecessor(&version) {
        reject_unversioned_native_test_custody(&transaction, &version)?;
        let known = CURRENT_SQLITE_STATE_TABLE_COLUMNS
            .iter()
            .map(|(name, _)| (*name).to_owned())
            .collect::<BTreeSet<_>>();
        // Keep the landed ignored coordination-table exception; other unknown
        // tables can carry authority that this reader cannot safely interpret.
        if actual_tables.difference(&known).any(|table| {
            !matches!(
                table.as_str(),
                "mailboxes" | "mailbox_participants" | "mailbox_messages"
            )
        }) {
            return Err(reject_unsupported_state_schema(
                "reader-floor predecessor has unknown state tables",
            ));
        }
        let tables: Vec<_> = CURRENT_SQLITE_STATE_TABLE_COLUMNS
            .iter()
            .filter(|(name, _)| version != "2" || *name != "state_metadata_units")
            .copied()
            .collect();
        validate_sqlite_state_table_columns(&transaction, &tables, true)?;
        if required_state_meta_value(&transaction, SQLITE_PROMPT_HISTORY_STORAGE_KEY)?
            != SQLITE_PROMPT_HISTORY_STORAGE_VERSION
        {
            return Err(reject_unsupported_state_schema(
                "invalid predecessor prompt-history storage",
            ));
        }
        validate_optional_federation_host_identity(&transaction)?;
        if version != SQLITE_OBSERVATION_SCHEMA_VERSION {
            // Check the locked original source before any legacy normalization
            // can erase even null or empty observation-custody keys.
            let unversioned: Option<String> = transaction
                .query_row(
                    "SELECT id FROM sessions WHERE json_valid(value_json) AND (
                    json_type(value_json,'$.engramRuntimeCheckpoint') IS NOT NULL OR
                    json_type(value_json,'$.engramUnadmittedActiveTurn') IS NOT NULL OR
                    json_type(value_json,'$.engramUnadmittedClosingJobs') IS NOT NULL OR
                    json_type(value_json,'$.engramUnadmittedReports') IS NOT NULL) LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .optional()?;
            if unversioned.is_some() {
                return Err(reject_unsupported_state_schema(
                    "observation custody is present under an unsupported predecessor floor",
                ));
            }
        }
        // Temporary absence is admitted only under a known predecessor header.
        // The full typed scan (including safety mirrors) precedes all writes.
        let previous = validate_no_legacy_embedded_state(&transaction)?;
        if matches!(version.as_str(), "2" | "2-metadata-units-1") {
            // This inherited normalization targets units-2 exactly, without
            // exposing the later obligation inventory under its old marker.
            let raw = read_persisted_metadata_json(&transaction)?
                .map(|encoded| serde_json::from_str::<Value>(&encoded))
                .transpose()?;
            let typed =
                previous.unwrap_or_else(|| PersistedState::metadata_from_inner(&StateInner::new()));
            let mut complete = metadata_units_to_value(&project_metadata_units(&typed)?)?;
            complete
                .as_object_mut()
                .unwrap()
                .remove("remoteTestRunFacts");
            complete
                .as_object_mut()
                .unwrap()
                .remove("engramSessionObligations");
            if let Some(raw) = raw {
                for (field, value) in raw
                    .as_object()
                    .ok_or_else(|| anyhow!("metadata is not an object"))?
                {
                    if field == "delegations" && value.as_array().is_some_and(Vec::is_empty) {
                        continue;
                    }
                    if !METADATA_UNIT_PREDECESSOR_FIELDS.contains(&field.as_str()) {
                        return Err(anyhow!("unsupported predecessor metadata field `{field}`"));
                    }
                    complete[field] = value.clone();
                }
            }
            let desired = metadata_value_to_units(complete)?;
            validate_metadata_unit_inventory_for_floor(&desired, false)?;
            metadata_units_to_value(&desired)?;
            if version == "2" {
                transaction.execute_batch(SQLITE_METADATA_UNITS_SCHEMA)?;
            }
            write_metadata_units(&transaction, desired, None, &[], None, false)?;
            advance_sqlite_reader_floor(&transaction, &version, "2-metadata-units-2")?;
            version = "2-metadata-units-2".to_owned();
        }
        if version == "2-metadata-units-2" {
            validate_sqlite_state_schema_for_version(&transaction, &version)?;
            validate_no_legacy_embedded_state(&transaction)?;
            advance_sqlite_reader_floor(&transaction, &version, "2-metadata-units-2-handoff-1")?;
            version = "2-metadata-units-2-handoff-1".to_owned();
        }
        // The landed outbox is already normalized. Its session rows and exact
        // request custody remain untouched while only ledger units are added.
        validate_sqlite_state_schema_for_version(&transaction, &version)?;
        validate_no_legacy_embedded_state(&transaction)?;
        let mut desired = read_metadata_units_unchecked(&transaction)?;
        let install_complete = desired.is_empty();
        if install_complete {
            // Only the validated genuinely uninitialized predecessor can reach
            // this branch. Its full current inventory is installed atomically.
            desired =
                project_metadata_units(&PersistedState::metadata_from_inner(&StateInner::new()))?;
            desired.retain(|(field, _), _| field != "remoteTestRunFacts");
        } else {
            validate_metadata_unit_inventory_for_floor(&desired, false)?;
            // Extend the raw map: unrelated rows remain byte exact.
            desired.extend(metadata_value_to_units(json!({
                "engramSessionObligations": EngramSessionObligationLedger::empty()
            }))?);
        }
        validate_metadata_unit_inventory_for_floor(&desired, true)?;
        let prospective: PersistedState =
            serde_json::from_value(metadata_units_to_value(&desired)?)
                .map_err(reject_invalid_persisted_state_metadata_shape)?;
        validate_sqlite_checkpoint_mirrors(&transaction, &prospective.engram_session_obligations)?;
        let generation = metadata_unit_generation(&transaction)?
            .checked_add(1)
            .ok_or_else(|| anyhow!("metadata generation exhausted"))?;
        // Do not route this extension through ordinary counter reservation:
        // even valid noncanonical whitespace in unrelated values stays exact.
        for ((field, key), (kind, encoded)) in &desired {
            if field == "engramSessionObligations" || install_complete {
                transaction.execute(
                    "INSERT INTO state_metadata_units(field_name,item_key,kind,value_json) VALUES(?1,?2,?3,?4)",
                    rusqlite::params![field,key,kind,encoded],
                )?;
            }
        }
        transaction.execute(
            "INSERT INTO meta(key,value) VALUES('metadata_units_generation',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [generation.to_string()],
        )?;
        advance_sqlite_reader_floor(
            &transaction,
            &version,
            SQLITE_NATIVE_TEST_COMPLETION_PREDECESSOR,
        )?;
    } else {
        // A concurrent opener may have finished the whole ordered migration.
        validate_current_sqlite_state_schema(&transaction)?;
    }
    advance_sqlite_native_test_completion_reader_floor(&transaction)?;
    validate_current_sqlite_state_schema(&transaction)?;
    let persisted = if for_load {
        validate_no_legacy_embedded_state(&transaction)?
    } else {
        validate_sqlite_obligation_metadata(&transaction)?;
        None
    };
    transaction
        .commit()
        .context("failed to commit joint state reader-floor migration")?;
    persist_observe_metadata_commit();
    Ok(persisted)
}

// This successor changes only the understood result vocabulary. The complete
// old ledger and safety mirrors are validated under the locked old header;
// their raw units and session rows are never rewritten. The following native
// completion extension advances the generation in the same transaction.
fn prepare_sqlite_checkpoint_result_reader_floor(
    connection: &rusqlite::Connection,
    for_load: bool,
) -> Result<Option<PersistedState>> {
    let transaction =
        rusqlite::Transaction::new_unchecked(connection, rusqlite::TransactionBehavior::Immediate)?;
    let version = required_state_meta_value(&transaction, "schema_version")?;
    if version == SQLITE_CHECKPOINT_RESULT_PREDECESSOR {
        reject_unversioned_native_test_custody(&transaction, &version)?;
        validate_sqlite_state_schema_for_version(&transaction, &version)?;
        let previous = validate_no_legacy_embedded_state(&transaction)?.ok_or_else(|| {
            reject_unsupported_state_schema("missing predecessor obligation metadata")
        })?;
        let has_refused = |operation: &EngramCheckpointOperation| {
            operation.attempts.iter().any(|attempt| {
                matches!(
                    attempt.result,
                    Some(EngramCheckpointAttemptResult::Refused { .. })
                )
            })
        };
        if previous
            .engram_session_obligations
            .checkpoint_operations
            .iter()
            .any(has_refused)
            || previous
                .engram_session_obligations
                .entries
                .iter()
                .any(|entry| {
                    serde_json::from_value::<EngramUnsettledControlImage>(
                        entry.frozen_request.clone(),
                    )
                    .ok()
                    .and_then(|image| image.existing_checkpoint)
                    .as_ref()
                    .is_some_and(has_refused)
                })
        {
            return Err(reject_unsupported_state_schema(
                "checkpoint Refused result under predecessor floor",
            ));
        }
        advance_sqlite_reader_floor(
            &transaction,
            &version,
            SQLITE_NATIVE_TEST_COMPLETION_PREDECESSOR,
        )?;
    } else {
        validate_current_sqlite_state_schema(&transaction)?;
    }
    advance_sqlite_native_test_completion_reader_floor(&transaction)?;
    validate_current_sqlite_state_schema(&transaction)?;
    let persisted = if for_load {
        validate_no_legacy_embedded_state(&transaction)?
    } else {
        validate_sqlite_obligation_metadata(&transaction)?;
        None
    };
    transaction.commit()?;
    persist_observe_metadata_commit();
    Ok(persisted)
}

pub(crate) fn advance_sqlite_reader_floor(
    connection: &rusqlite::Connection,
    predecessor: &str,
    successor: &str,
) -> Result<()> {
    let updated = connection
        .execute(
            "UPDATE meta SET value=?1 WHERE key='schema_version' AND value=?2",
            rusqlite::params![successor, predecessor],
        )
        .context("failed to advance ordered state reader floor")?;
    if updated != 1 {
        bail!("state reader-floor predecessor changed");
    }
    Ok(())
}
