// Metadata unit shape, bounded inventory and validated read projections.
//
// Owns the metadata-unit field inventories, the projection between metadata
// and units, and the validated reads of stored metadata. Does not own the unit
// types or the capture and write paths, which stay in persist/metadata_units/mod.rs.
// A child module of persist/metadata_units/mod.rs, which included this file with
// include!() before.

use super::fence_index::{PersistFenceMetadataIndex, PersistFenceMetadataKey};
#[cfg(test)]
use super::record_test_metadata_write_stat;
use super::{
    PersistMetadataCollectionPatch, PersistMetadataCollectionPatches, PersistMetadataUnitValue,
    PersistMetadataUnits, legacy_metadata_units_to_value,
};
use crate::engram::import::EngramImportReconciliationState;
use crate::engram::session_obligations::EngramSessionObligationLedger;
use crate::persist::PersistedState;
use crate::persist::{
    ENGRAM_IMPORT_RECONCILIATION_FIELD, SQLITE_IMPORT_RECONCILIATION_SCHEMA_VERSION,
    engram_import_reconciliation_units, validate_metadata_unit_inventory_for_store,
};
use crate::persist::{
    SQLITE_CHECKPOINT_RESULT_PREDECESSOR, SQLITE_DIRECT_PROMPT_DELIVERY_IMPORT_PREDECESSOR,
    SQLITE_DIRECT_PROMPT_DELIVERY_PREDECESSOR, SQLITE_DIRECT_PROMPT_IMPORT_PREDECESSOR,
    SQLITE_DIRECT_PROMPT_PREDECESSOR, SQLITE_METADATA_KEY, SQLITE_METADATA_UNITS_VERSION,
    SQLITE_NATIVE_TEST_COMPLETION_IMPORT_PREDECESSOR, SQLITE_NATIVE_TEST_COMPLETION_PREDECESSOR,
    SQLITE_OBSERVATION_PREDECESSOR, SQLITE_OBSERVATION_SCHEMA_VERSION, SQLITE_SCHEMA_VERSION,
    SQLITE_TEST_REQUEST_CUSTODY_IMPORT_PREDECESSOR, SQLITE_TEST_REQUEST_CUSTODY_PREDECESSOR,
    first_normalized_state_authority_table_with_rows, reject_unsupported_state_schema,
};
use anyhow::{Context, Result, anyhow};
use rusqlite::OptionalExtension;
use serde_json::Value;
use std::collections::BTreeMap;

// Frozen units-2/handoff inventory. Later safety fields are never accepted
// merely because the current writer knows how to project them.
pub(in crate::persist) const METADATA_UNIT_PREDECESSOR_FIELDS: &[&str] = &[
    "federation",
    "preferences",
    "revision",
    "nextSessionNumber",
    "nextMessageNumber",
    "projects",
    "engramRetiredWorkAuthorityGrants",
    "engramWorkSourceRoots",
    "engramNamedRootJournal",
    "engramWorkNamingHistory",
    "engramNamedRootReleaseAudit",
    "engramSourceSightings",
    "engramSourceRootGeneration",
    "pendingCoordinationScopeDeletions",
    "pendingResponseBoardProjectDetachments",
    "ignoredDiscoveredCodexThreadIds",
    "orchestratorInstances",
    "delegationWaits",
    "testRunCardsEpoch",
    "testRunCards",
    "testRunRegistrations",
    "testRunObservations",
    "testRunCompacted",
    "testRunWaits",
    "workspaceLayouts",
    "sessions",
    "codex",
];

// Frozen checkpoint-result predecessor inventory. It never includes native
// completion custody, even when the current writer projects that field.
const METADATA_UNIT_CHECKPOINT_FIELDS: &[&str] = &[
    "federation",
    "preferences",
    "revision",
    "nextSessionNumber",
    "nextMessageNumber",
    "projects",
    "engramRetiredWorkAuthorityGrants",
    "engramSessionObligations",
    "engramWorkSourceRoots",
    "engramNamedRootJournal",
    "engramWorkNamingHistory",
    "engramNamedRootReleaseAudit",
    "engramSourceSightings",
    "engramSourceRootGeneration",
    "pendingCoordinationScopeDeletions",
    "pendingResponseBoardProjectDetachments",
    "ignoredDiscoveredCodexThreadIds",
    "orchestratorInstances",
    "delegationWaits",
    "testRunCardsEpoch",
    "testRunCards",
    "testRunRegistrations",
    "testRunObservations",
    "testRunCompacted",
    "testRunWaits",
    "workspaceLayouts",
    "sessions",
    "codex",
];

pub(crate) const METADATA_UNIT_FIELDS: &[&str] = &[
    "federation",
    "preferences",
    "revision",
    "nextSessionNumber",
    "nextMessageNumber",
    "projects",
    "engramRetiredWorkAuthorityGrants",
    "engramSessionObligations",
    "engramWorkSourceRoots",
    "engramNamedRootJournal",
    "engramWorkNamingHistory",
    "engramNamedRootReleaseAudit",
    "engramSourceSightings",
    "engramSourceRootGeneration",
    "pendingCoordinationScopeDeletions",
    "pendingResponseBoardProjectDetachments",
    "ignoredDiscoveredCodexThreadIds",
    "orchestratorInstances",
    "delegationWaits",
    "testRunCardsEpoch",
    "testRunCards",
    "testRunRegistrations",
    "testRunObservations",
    "testRunCompacted",
    "testRunWaits",
    "remoteTestRunFacts",
    "workspaceLayouts",
    "sessions",
    "codex",
];

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_METADATA_SERIALIZED_FIELDS: std::cell::RefCell<Vec<&'static str>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

pub(crate) fn project_metadata_units(metadata: &PersistedState) -> Result<PersistMetadataUnits> {
    let (units, active_patches) = project_metadata_units_with_patches(metadata)?;
    if !active_patches.is_empty() {
        return Err(anyhow!(
            "patched metadata capture requires project_metadata_units_with_patches"
        ));
    }
    Ok(units)
}

pub(crate) fn project_metadata_units_with_patches(
    metadata: &PersistedState,
) -> Result<(PersistMetadataUnits, PersistMetadataCollectionPatches)> {
    // Project each field independently. There is no serialized global document
    // on the write path; collection members become independent durable rows.
    let mut units = BTreeMap::new();
    let mut active_patches = PersistMetadataCollectionPatches::new();
    macro_rules! field {
        ($name:literal, $value:expr) => {{
            if !metadata.metadata_collection_is_omitted($name) {
                #[cfg(test)]
                TEST_METADATA_SERIALIZED_FIELDS.with(|fields| fields.borrow_mut().push($name));
                let mut one = serde_json::Map::new();
                one.insert($name.to_owned(), serde_json::to_value($value)?);
                units.extend(metadata_value_to_units(Value::Object(one))?);
            }
        }};
    }
    macro_rules! patchable_map_field {
        ($name:literal, $value:expr) => {{
            if !metadata.metadata_collection_is_omitted($name) {
                if metadata.metadata_collection_patch_mutated_in_place($name) {
                    metadata.metadata_capture.require_recapture($name);
                    return Err(super::PersistMetadataSnapshotStale.into());
                }
                #[cfg(test)]
                TEST_METADATA_SERIALIZED_FIELDS.with(|fields| fields.borrow_mut().push($name));
                if let Some(patch @ PersistMetadataCollectionPatch::Map { total_len, .. }) =
                    metadata.metadata_collection_patch($name)
                {
                    units.insert(
                        ($name.to_owned(), String::new()),
                        ("object".into(), total_len.to_string()),
                    );
                    for (key, entry) in ($value).iter() {
                        #[cfg(test)]
                        record_test_metadata_write_stat(|stats| stats.entries_serialized += 1);
                        let canonical = serde_json::to_value(entry)?;
                        units.insert(
                            ($name.to_owned(), format!("/{key}")),
                            ("entry".into(), serde_json::to_string(&canonical)?),
                        );
                    }
                    active_patches.insert($name, patch.clone());
                } else {
                    #[cfg(test)]
                    record_test_metadata_write_stat(|stats| {
                        stats.entries_serialized += ($value).len();
                    });
                    let mut one = serde_json::Map::new();
                    one.insert($name.to_owned(), serde_json::to_value($value)?);
                    units.extend(metadata_value_to_units(Value::Object(one))?);
                }
            }
        }};
    }
    macro_rules! patchable_vec_field {
        ($name:literal, $value:expr) => {{
            if !metadata.metadata_collection_is_omitted($name) {
                if metadata.metadata_collection_patch_mutated_in_place($name) {
                    metadata.metadata_capture.require_recapture($name);
                    return Err(super::PersistMetadataSnapshotStale.into());
                }
                #[cfg(test)]
                TEST_METADATA_SERIALIZED_FIELDS.with(|fields| fields.borrow_mut().push($name));
                if let Some(
                    patch @ PersistMetadataCollectionPatch::Vec {
                        total_len, indices, ..
                    },
                ) = metadata.metadata_collection_patch($name)
                {
                    if indices.len() != ($value).len() {
                        return Err(anyhow!("patched vec metadata `{}` length mismatch", $name));
                    }
                    units.insert(
                        ($name.to_owned(), String::new()),
                        ("array".into(), total_len.to_string()),
                    );
                    for (&index, entry) in indices.iter().zip(($value).iter()) {
                        #[cfg(test)]
                        record_test_metadata_write_stat(|stats| stats.entries_serialized += 1);
                        let canonical = serde_json::to_value(entry)?;
                        units.insert(
                            ($name.to_owned(), format!("/{index:020}")),
                            ("entry".into(), serde_json::to_string(&canonical)?),
                        );
                    }
                    active_patches.insert($name, patch.clone());
                } else {
                    #[cfg(test)]
                    record_test_metadata_write_stat(|stats| {
                        stats.entries_serialized += ($value).len();
                    });
                    let mut one = serde_json::Map::new();
                    one.insert($name.to_owned(), serde_json::to_value($value)?);
                    units.extend(metadata_value_to_units(Value::Object(one))?);
                }
            }
        }};
    }
    field!("federation", &metadata.federation);
    field!("preferences", &metadata.preferences);
    field!("revision", &metadata.revision);
    field!("nextSessionNumber", &metadata.next_session_number);
    field!("nextMessageNumber", &metadata.next_message_number);
    field!("projects", &metadata.projects);
    field!(
        "engramRetiredWorkAuthorityGrants",
        &metadata.engram_retired_work_authority_grants
    );
    field!(
        "engramSessionObligations",
        &metadata.engram_session_obligations
    );
    field!("engramWorkSourceRoots", &metadata.engram_work_source_roots);
    patchable_vec_field!(
        "engramNamedRootJournal",
        &metadata.engram_named_root_journal
    );
    patchable_vec_field!(
        "engramWorkNamingHistory",
        &metadata.engram_work_naming_history
    );
    patchable_vec_field!(
        "engramNamedRootReleaseAudit",
        &metadata.engram_named_root_release_audit
    );
    patchable_vec_field!("engramSourceSightings", &metadata.engram_source_sightings);
    field!(
        "engramSourceRootGeneration",
        &metadata.engram_source_root_generation
    );
    field!(
        "pendingCoordinationScopeDeletions",
        &metadata.pending_coordination_scope_deletions
    );
    field!(
        "pendingResponseBoardProjectDetachments",
        &metadata.pending_response_board_project_detachments
    );
    field!(
        "ignoredDiscoveredCodexThreadIds",
        &metadata.ignored_discovered_codex_thread_ids
    );
    field!("orchestratorInstances", &metadata.orchestrator_instances);
    field!("delegationWaits", &metadata.delegation_waits);
    field!("testRunCardsEpoch", &metadata.test_run_cards_epoch);
    field!("testRunCards", &metadata.test_run_cards);
    patchable_map_field!("testRunRegistrations", &metadata.test_run_registrations);
    patchable_map_field!("testRunObservations", &metadata.test_run_observations);
    patchable_map_field!("testRunCompacted", &metadata.test_run_compacted);
    field!("testRunWaits", &metadata.test_run_waits);
    field!("remoteTestRunFacts", &metadata.remote_test_run_facts);
    field!("workspaceLayouts", &metadata.workspace_layouts);
    field!("sessions", &metadata.sessions);
    field!("codex", &metadata.codex);
    // Only an activated journal is projected, and only when the capture
    // carries it: an unchanged journal is omitted and serializes nothing.
    // The writer applies the store's floor (engram_import_reconciliation_writer_floor_retained).
    if let EngramImportReconciliationState::Activated(journal) =
        &*metadata.engram_import_reconciliation
        && !metadata.metadata_collection_is_omitted(ENGRAM_IMPORT_RECONCILIATION_FIELD)
    {
        units.extend(engram_import_reconciliation_units(journal)?);
    }
    Ok((units, active_patches))
}

pub(crate) fn metadata_value_to_units(value: Value) -> Result<PersistMetadataUnits> {
    let Value::Object(fields) = value else {
        return Err(anyhow!("persisted metadata must be an object"));
    };
    let mut units = BTreeMap::new();
    for (field, value) in fields {
        match value {
            Value::Object(entries) => {
                units.insert(
                    (field.clone(), String::new()),
                    ("object".into(), entries.len().to_string()),
                );
                for (key, value) in entries {
                    units.insert(
                        (field.clone(), format!("/{key}")),
                        ("entry".into(), serde_json::to_string(&value)?),
                    );
                }
            }
            Value::Array(entries) => {
                units.insert(
                    (field.clone(), String::new()),
                    ("array".into(), entries.len().to_string()),
                );
                for (index, value) in entries.into_iter().enumerate() {
                    units.insert(
                        (field.clone(), format!("/{index:020}")),
                        ("entry".into(), serde_json::to_string(&value)?),
                    );
                }
            }
            value => {
                units.insert(
                    (field, String::new()),
                    ("value".into(), serde_json::to_string(&value)?),
                );
            }
        }
    }
    Ok(units)
}

pub(crate) fn read_metadata_units(
    connection: &rusqlite::Connection,
) -> Result<PersistMetadataUnits> {
    let units = read_metadata_units_unchecked(connection)?;
    if units.is_empty() && metadata_units_are_uninitialized(connection)? {
        return Ok(units);
    }
    validate_metadata_unit_inventory_for_store(connection, &units)?;
    metadata_units_to_value(&units)?;
    Ok(units)
}

pub(crate) fn validate_metadata_unit_inventory(units: &PersistMetadataUnits) -> Result<()> {
    validate_metadata_unit_inventory_for_fields(units, METADATA_UNIT_FIELDS)
}

pub(crate) fn validate_metadata_unit_inventory_for_floor(
    units: &PersistMetadataUnits,
    requires_obligations: bool,
) -> Result<()> {
    let fields = if requires_obligations {
        METADATA_UNIT_CHECKPOINT_FIELDS
    } else {
        METADATA_UNIT_PREDECESSOR_FIELDS
    };
    validate_metadata_unit_inventory_for_fields(units, fields)
}

fn validate_metadata_unit_inventory_for_fields(
    units: &PersistMetadataUnits,
    fields: &[&str],
) -> Result<()> {
    for field in fields {
        let Some((kind, encoded)) = units.get(&(field.to_string(), String::new())) else {
            return Err(anyhow!("missing required metadata descriptor `{field}`"));
        };
        let expected = match *field {
            "revision"
            | "nextSessionNumber"
            | "nextMessageNumber"
            | "engramSourceRootGeneration"
            | "testRunCardsEpoch" => "value",
            "federation"
            | "engramSessionObligations"
            | "preferences"
            | "pendingResponseBoardProjectDetachments"
            | "testRunCards"
            | "testRunRegistrations"
            | "testRunObservations"
            | "testRunCompacted"
            | "remoteTestRunFacts"
            | "workspaceLayouts"
            | "codex" => "object",
            _ => "array",
        };
        if kind != expected {
            return Err(anyhow!("invalid metadata descriptor kind for `{field}`"));
        }
        if kind == "value" {
            if *field == "testRunCardsEpoch" {
                let _: Option<String> = serde_json::from_str(encoded)?;
            } else {
                let _: u64 = serde_json::from_str(encoded)?;
            }
        } else {
            let _: usize = serde_json::from_str(encoded)?;
        }
    }
    if units
        .keys()
        .any(|(field, _)| !fields.contains(&field.as_str()))
    {
        return Err(anyhow!("unsupported metadata field"));
    }
    Ok(())
}

pub(super) fn metadata_units_are_uninitialized(connection: &rusqlite::Connection) -> Result<bool> {
    if metadata_unit_generation(connection)? != 0 {
        return Ok(false);
    }
    let has_provenance: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM app_state WHERE key=?1)",
        [SQLITE_METADATA_KEY],
        |row| row.get(0),
    )?;
    Ok(!has_provenance && first_normalized_state_authority_table_with_rows(connection)?.is_none())
}

pub(crate) fn read_metadata_units_unchecked(
    connection: &rusqlite::Connection,
) -> Result<PersistMetadataUnits> {
    let mut statement = connection.prepare(
        "SELECT field_name, item_key, kind, value_json FROM state_metadata_units
         ORDER BY field_name, item_key",
    )?;
    #[cfg(test)]
    let before = snapshot_statement_steps(&statement);
    let rows = statement.query_map([], |row| {
        #[cfg(test)]
        count_metadata_unit_row_read();
        Ok((
            (row.get::<_, String>(0)?, row.get::<_, String>(1)?),
            (row.get::<_, String>(2)?, row.get::<_, String>(3)?),
        ))
    })?;
    let units = rows
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()
        .context("failed to read normalized metadata units")?;
    #[cfg(test)]
    record_statement_step_delta(&statement, before);
    Ok(units)
}

pub(crate) fn metadata_units_to_value(units: &PersistMetadataUnits) -> Result<Value> {
    let mut fields = serde_json::Map::new();
    let mut counts = BTreeMap::new();
    for ((field, key), (kind, encoded)) in units {
        if !key.is_empty() {
            continue;
        }
        if kind == "object" || kind == "array" {
            let count: usize =
                serde_json::from_str(encoded).context("invalid metadata collection count")?;
            counts.insert(field, count);
        }
        let value = match kind.as_str() {
            "object" => Value::Object(serde_json::Map::new()),
            "array" => Value::Array(Vec::new()),
            "value" => {
                let value: Value = serde_json::from_str(encoded)?;
                if value.is_object() || value.is_array() {
                    return Err(anyhow!("collection encoded as a scalar metadata unit"));
                }
                value
            }
            _ => return Err(anyhow!("invalid metadata field descriptor")),
        };
        fields.insert(field.clone(), value);
    }
    for ((field, key), (kind, encoded)) in units {
        if key.is_empty() {
            continue;
        }
        if kind != "entry" {
            return Err(anyhow!("invalid metadata entry kind"));
        }
        let key = key
            .strip_prefix('/')
            .ok_or_else(|| anyhow!("invalid metadata entry key"))?;
        let value = serde_json::from_str(encoded)?;
        match fields.get_mut(field) {
            Some(Value::Object(entries)) => {
                entries.insert(key.to_owned(), value);
            }
            Some(Value::Array(entries)) => {
                let position: usize = key.parse().context("invalid metadata array position")?;
                if key != format!("{position:020}") || position != entries.len() {
                    return Err(anyhow!("metadata array has a gap or noncanonical position"));
                }
                entries.push(value);
            }
            _ => return Err(anyhow!("metadata entry has no collection descriptor")),
        }
    }
    for (field, expected) in counts {
        let actual = match &fields[field] {
            Value::Array(entries) => entries.len(),
            Value::Object(entries) => entries.len(),
            _ => return Err(anyhow!("invalid metadata collection descriptor")),
        };
        if actual != expected {
            return Err(anyhow!(
                "metadata collection `{field}` has missing or extra entries"
            ));
        }
    }
    Ok(Value::Object(fields))
}

pub(crate) fn persisted_metadata_storage_version(
    connection: &rusqlite::Connection,
) -> Result<String> {
    let version: Option<String> = connection
        .query_row(
            "SELECT value FROM meta WHERE key='schema_version'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| {
            reject_unsupported_state_schema(format!(
                "cannot read metadata storage version: {error}"
            ))
        })?;
    match version.as_deref() {
        Some(
            version @ ("2"
            | "2-metadata-units-1"
            | SQLITE_METADATA_UNITS_VERSION
            | SQLITE_OBSERVATION_PREDECESSOR
            | SQLITE_OBSERVATION_SCHEMA_VERSION
            | SQLITE_CHECKPOINT_RESULT_PREDECESSOR
            | SQLITE_NATIVE_TEST_COMPLETION_PREDECESSOR
            | SQLITE_NATIVE_TEST_COMPLETION_IMPORT_PREDECESSOR
            | SQLITE_TEST_REQUEST_CUSTODY_PREDECESSOR
            | SQLITE_TEST_REQUEST_CUSTODY_IMPORT_PREDECESSOR
            | SQLITE_SCHEMA_VERSION
            | SQLITE_DIRECT_PROMPT_PREDECESSOR
            | SQLITE_DIRECT_PROMPT_IMPORT_PREDECESSOR
            | SQLITE_DIRECT_PROMPT_DELIVERY_PREDECESSOR
            | SQLITE_DIRECT_PROMPT_DELIVERY_IMPORT_PREDECESSOR
            | SQLITE_IMPORT_RECONCILIATION_SCHEMA_VERSION),
        ) => Ok(version.to_owned()),
        Some(version) => Err(reject_unsupported_state_schema(format!(
            "unsupported metadata storage version `{version}`"
        ))),
        None => Err(reject_unsupported_state_schema(
            "missing metadata storage version",
        )),
    }
}

pub(crate) fn read_persisted_metadata_json(
    connection: &rusqlite::Connection,
) -> Result<Option<String>> {
    let version = persisted_metadata_storage_version(connection)?;
    if version == "2-metadata-units-1" {
        let units = read_metadata_units_unchecked(connection)?;
        if units.is_empty() {
            if metadata_units_are_uninitialized(connection)? {
                return Ok(None);
            }
            return Err(anyhow!("missing units-1 metadata authority"));
        }
        return Ok(Some(serde_json::to_string(
            &legacy_metadata_units_to_value(units)?,
        )?));
    }
    if version == "2" {
        return connection
            .query_row(
                "SELECT value_json FROM app_state WHERE key=?1",
                [SQLITE_METADATA_KEY],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into);
    }
    let units = if matches!(
        version.as_str(),
        SQLITE_SCHEMA_VERSION
            | SQLITE_TEST_REQUEST_CUSTODY_PREDECESSOR
            | SQLITE_TEST_REQUEST_CUSTODY_IMPORT_PREDECESSOR
            | SQLITE_CHECKPOINT_RESULT_PREDECESSOR
            | SQLITE_DIRECT_PROMPT_PREDECESSOR
            | SQLITE_DIRECT_PROMPT_IMPORT_PREDECESSOR
            | SQLITE_DIRECT_PROMPT_DELIVERY_PREDECESSOR
            | SQLITE_DIRECT_PROMPT_DELIVERY_IMPORT_PREDECESSOR
            | SQLITE_NATIVE_TEST_COMPLETION_PREDECESSOR
            | SQLITE_NATIVE_TEST_COMPLETION_IMPORT_PREDECESSOR
            | SQLITE_IMPORT_RECONCILIATION_SCHEMA_VERSION
    ) {
        read_metadata_units(connection)?
    } else {
        let units = read_metadata_units_unchecked(connection)?;
        if !units.is_empty() || !metadata_units_are_uninitialized(connection)? {
            validate_metadata_unit_inventory_for_floor(&units, false)?;
            metadata_units_to_value(&units)?;
        }
        units
    };
    if units.is_empty() {
        return Ok(None);
    }
    Ok(Some(serde_json::to_string(&metadata_units_to_value(
        &units,
    )?)?))
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TestMetadataUnitQueryStats {
    /// Number of `state_metadata_units` rows decoded into Rust by metadata-unit
    /// read paths (companion to the SQLite VM/fullscan counters below).
    pub(crate) rows_decoded: usize,
    /// Cumulative SQLite `SQLITE_STMTSTATUS_FULLSCAN_STEP` increments recorded
    /// across metadata-unit queries.
    pub(crate) fullscan_steps: usize,
    /// Cumulative SQLite `SQLITE_STMTSTATUS_VM_STEP` increments recorded across
    /// metadata-unit queries.
    pub(crate) vm_steps: usize,
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_METADATA_UNIT_QUERY_STATS: std::cell::Cell<TestMetadataUnitQueryStats> =
        const { std::cell::Cell::new(TestMetadataUnitQueryStats {
            rows_decoded: 0,
            fullscan_steps: 0,
            vm_steps: 0,
        }) };
}

#[cfg(test)]
fn count_metadata_unit_row_read() {
    TEST_METADATA_UNIT_QUERY_STATS.with(|cell| {
        let mut stats = cell.get();
        stats.rows_decoded += 1;
        cell.set(stats);
    });
}

#[cfg(test)]
fn snapshot_statement_steps(statement: &rusqlite::Statement<'_>) -> (i32, i32) {
    (
        statement.get_status(rusqlite::StatementStatus::FullscanStep),
        statement.get_status(rusqlite::StatementStatus::VmStep),
    )
}

#[cfg(test)]
fn record_statement_step_delta(statement: &rusqlite::Statement<'_>, before: (i32, i32)) {
    let (after_fullscan, after_vm) = snapshot_statement_steps(statement);
    let fullscan_delta = after_fullscan.saturating_sub(before.0).max(0) as usize;
    let vm_delta = after_vm.saturating_sub(before.1).max(0) as usize;
    TEST_METADATA_UNIT_QUERY_STATS.with(|cell| {
        let mut stats = cell.get();
        stats.fullscan_steps += fullscan_delta;
        stats.vm_steps += vm_delta;
        cell.set(stats);
    });
}

/// Reads every distinct `field_name` root descriptor (`item_key = ''`) via a
/// loose index scan over `PRIMARY KEY(field_name, item_key)`.
/// Each step performs one primary-key index seek to the next distinct
/// `field_name`, avoiding a full multi-megabyte table scan of
/// `state_metadata_units` while still catching missing required descriptors and
/// unknown/unsupported fields.
fn read_metadata_unit_root_inventory(
    connection: &rusqlite::Connection,
) -> Result<PersistMetadataUnits> {
    let mut inventory = PersistMetadataUnits::new();
    let mut first = connection.prepare_cached(
        "SELECT field_name, item_key, kind, value_json
         FROM state_metadata_units
         ORDER BY field_name, item_key
         LIMIT 1",
    )?;
    let mut next = connection.prepare_cached(
        "SELECT field_name, item_key, kind, value_json
         FROM state_metadata_units
         WHERE field_name > ?1
         ORDER BY field_name, item_key
         LIMIT 1",
    )?;
    #[cfg(test)]
    let before_first = snapshot_statement_steps(&first);
    let mut row = first
        .query_row([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .optional()?;
    #[cfg(test)]
    record_statement_step_delta(&first, before_first);
    while let Some((field_name, item_key, kind, value_json)) = row {
        #[cfg(test)]
        count_metadata_unit_row_read();
        let cursor = field_name.clone();
        inventory.insert((field_name, item_key), (kind, value_json));
        #[cfg(test)]
        let before_next = snapshot_statement_steps(&next);
        row = next
            .query_row([&cursor], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .optional()?;
        #[cfg(test)]
        record_statement_step_delta(&next, before_next);
    }
    Ok(inventory)
}

fn validated_metadata_unit_inventory(
    connection: &rusqlite::Connection,
) -> Result<Option<PersistMetadataUnits>> {
    let inventory = read_metadata_unit_root_inventory(connection)?;
    if inventory.is_empty() && metadata_units_are_uninitialized(connection)? {
        return Ok(None);
    }
    validate_metadata_unit_inventory_for_store(connection, &inventory)?;
    Ok(Some(inventory))
}

pub(crate) fn read_metadata_units_for_field(
    connection: &rusqlite::Connection,
    field: &str,
) -> Result<PersistMetadataUnits> {
    let mut statement = connection.prepare_cached(
        "SELECT item_key,kind,value_json FROM state_metadata_units WHERE field_name=?1 ORDER BY item_key",
    )?;
    #[cfg(test)]
    let before = snapshot_statement_steps(&statement);
    let rows = statement.query_map([field], |row| {
        #[cfg(test)]
        count_metadata_unit_row_read();
        Ok((
            (field.to_owned(), row.get::<_, String>(0)?),
            (row.get::<_, String>(1)?, row.get::<_, String>(2)?),
        ))
    })?;
    let units = rows.collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
    #[cfg(test)]
    record_statement_step_delta(&statement, before);
    Ok(units)
}

fn read_persisted_metadata_field_validated(
    connection: &rusqlite::Connection,
    field: &str,
) -> Result<Option<Value>> {
    let units = read_metadata_units_for_field(connection, field)?;
    let mut value = metadata_units_to_value(&units)?;
    Ok(value
        .as_object_mut()
        .and_then(|fields| fields.remove(field)))
}

pub(super) fn read_metadata_unit_at(
    connection: &rusqlite::Connection,
    field: &str,
    item_key: &str,
) -> Result<Option<PersistMetadataUnitValue>> {
    let mut statement = connection.prepare_cached(
        "SELECT kind,value_json FROM state_metadata_units WHERE field_name=?1 AND item_key=?2",
    )?;
    #[cfg(test)]
    let before = snapshot_statement_steps(&statement);
    let stored = statement
        .query_row(rusqlite::params![field, item_key], |row| {
            #[cfg(test)]
            count_metadata_unit_row_read();
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;
    #[cfg(test)]
    record_statement_step_delta(&statement, before);
    Ok(stored)
}

/// The caller established that the index belongs to this read snapshot.
pub(super) fn read_indexed_fence_metadata(
    connection: &rusqlite::Connection,
    fields: &[&str],
    key: &PersistFenceMetadataKey<'_>,
    index: &PersistFenceMetadataIndex,
) -> Result<Option<PersistedState>> {
    let Some(inventory) = validated_metadata_unit_inventory(connection)? else {
        return Ok(None);
    };
    let mut selected = serde_json::Map::new();
    for &field in fields {
        let Some((kind, descriptor)) = inventory.get(&(field.to_owned(), String::new())) else {
            return Ok(None);
        };
        if field == "engramSourceRootGeneration" && kind == "value" {
            selected.insert(field.to_owned(), serde_json::from_str(descriptor)?);
            continue;
        }
        if kind != "array" {
            return Err(anyhow!("invalid metadata array descriptor for `{field}`"));
        }
        let count: usize =
            serde_json::from_str(descriptor).context("invalid metadata collection count")?;
        let mut values = Vec::new();
        for address in index.entries(field, key)? {
            let ordinal = address
                .strip_prefix('/')
                .and_then(|ordinal| ordinal.parse::<usize>().ok());
            if ordinal.is_none_or(|ordinal| ordinal >= count) {
                return Err(anyhow!("invalid metadata array address for `{field}`"));
            }
            let Some((kind, encoded)) = read_metadata_unit_at(connection, field, address)? else {
                return Err(anyhow!("missing indexed metadata entry for `{field}`"));
            };
            if kind != "entry" {
                return Err(anyhow!("invalid metadata entry kind"));
            }
            values.push(serde_json::from_str(&encoded)?);
        }
        selected.insert(field.to_owned(), Value::Array(values));
    }
    metadata_for_fence_from_fields(selected, fields)
}

/// Reads a selected set of metadata fields under one schema and root-inventory
/// check. Returns `Ok(None)` only when persisted metadata is uninitialized.
pub(crate) fn read_persisted_metadata_fields(
    connection: &rusqlite::Connection,
    fields: &[&str],
) -> Result<Option<serde_json::Map<String, Value>>> {
    let version = persisted_metadata_storage_version(connection)?;
    if !matches!(
        version.as_str(),
        SQLITE_SCHEMA_VERSION | SQLITE_IMPORT_RECONCILIATION_SCHEMA_VERSION
    ) {
        return read_persisted_metadata_json(connection)?
            .map(|encoded| -> Result<serde_json::Map<String, Value>> {
                let mut value: Value = serde_json::from_str(&encoded)?;
                let mut selected = serde_json::Map::new();
                if let Some(object) = value.as_object_mut() {
                    for field in fields {
                        if let Some(field_value) = object.remove(*field) {
                            selected.insert((*field).to_owned(), field_value);
                        }
                    }
                }
                Ok(selected)
            })
            .transpose();
    }
    if validated_metadata_unit_inventory(connection)?.is_none() {
        return Ok(None);
    }
    let mut selected = serde_json::Map::new();
    for field in fields {
        if let Some(field_value) = read_persisted_metadata_field_validated(connection, field)? {
            selected.insert((*field).to_owned(), field_value);
        }
    }
    Ok(Some(selected))
}

pub(crate) fn read_persisted_metadata_field(
    connection: &rusqlite::Connection,
    field: &str,
) -> Result<Option<Value>> {
    Ok(read_persisted_metadata_fields(connection, &[field])?
        .and_then(|mut fields| fields.remove(field)))
}

/// Reusable validated read context for keyed lookups inside a single SQLite
/// read transaction, validating schema version and whole-store root inventory
/// (or parsing the legacy metadata JSON document) once across all lookups.
pub(crate) struct PersistedMetadataObjectReader<'a> {
    connection: &'a rusqlite::Connection,
    backend: PersistedMetadataObjectReaderBackend,
}

enum PersistedMetadataObjectReaderBackend {
    LegacyJson(Value),
    Units(PersistMetadataUnits),
}

impl<'a> PersistedMetadataObjectReader<'a> {
    /// Opens a validated keyed reader over `connection`. Returns `Ok(None)`
    /// when metadata storage is uninitialized.
    pub(crate) fn open(connection: &'a rusqlite::Connection) -> Result<Option<Self>> {
        let version = persisted_metadata_storage_version(connection)?;
        let backend = if !matches!(
            version.as_str(),
            SQLITE_SCHEMA_VERSION | SQLITE_IMPORT_RECONCILIATION_SCHEMA_VERSION
        ) {
            let Some(encoded) = read_persisted_metadata_json(connection)? else {
                return Ok(None);
            };
            PersistedMetadataObjectReaderBackend::LegacyJson(serde_json::from_str(&encoded)?)
        } else {
            let Some(inventory) = validated_metadata_unit_inventory(connection)? else {
                return Ok(None);
            };
            PersistedMetadataObjectReaderBackend::Units(inventory)
        };
        Ok(Some(Self {
            connection,
            backend,
        }))
    }

    /// Reads a single keyed entry from an object-typed metadata collection via
    /// one primary-key lookup against the already-validated store inventory.
    pub(crate) fn read_entry<T: serde::de::DeserializeOwned>(
        &self,
        field: &str,
        key: &str,
    ) -> Result<Option<T>> {
        match &self.backend {
            PersistedMetadataObjectReaderBackend::LegacyJson(value) => {
                let entry = value
                    .as_object()
                    .and_then(|fields| fields.get(field))
                    .and_then(Value::as_object)
                    .and_then(|entries| entries.get(key));
                entry
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()
                    .map_err(Into::into)
            }
            PersistedMetadataObjectReaderBackend::Units(inventory) => {
                let Some((descriptor_kind, descriptor_encoded)) =
                    inventory.get(&(field.to_owned(), String::new()))
                else {
                    return Err(anyhow!("missing required metadata descriptor `{field}`"));
                };
                if descriptor_kind != "object" {
                    return Err(anyhow!("invalid metadata descriptor kind for `{field}`"));
                }
                let count: usize = serde_json::from_str(descriptor_encoded)
                    .context("invalid metadata collection count")?;
                let item_key = format!("/{key}");
                let Some((kind, encoded)) =
                    read_metadata_unit_at(self.connection, field, &item_key)?
                else {
                    return Ok(None);
                };
                if kind != "entry" {
                    return Err(anyhow!("invalid metadata entry kind"));
                }
                if count == 0 {
                    return Err(anyhow!(
                        "metadata collection `{field}` has missing or extra entries"
                    ));
                }
                Ok(Some(serde_json::from_str(&encoded)?))
            }
        }
    }
}

/// Reads a single keyed entry from an object-typed metadata collection via one
/// primary-key lookup. Intentionally validates schema version, whole-store root
/// inventory, the collection's `"object"` descriptor and non-zero count, and
/// the looked-up entry without scanning sibling entries in the collection
/// (matching `read_native_completion_unit`). Callers verifying keyed durability
/// must still assert that the decoded entry's embedded identifier matches `key`.
/// Returns `Ok(None)` when metadata is uninitialized, `Ok(Some(None))` when
/// the entry is absent, and `Ok(Some(Some(entry)))` when present and valid.
pub(crate) fn read_persisted_metadata_object_entry<T: serde::de::DeserializeOwned>(
    connection: &rusqlite::Connection,
    field: &str,
    key: &str,
) -> Result<Option<Option<T>>> {
    let Some(reader) = PersistedMetadataObjectReader::open(connection)? else {
        return Ok(None);
    };
    reader.read_entry(field, key).map(Some)
}

pub(crate) fn metadata_unit_generation(connection: &rusqlite::Connection) -> Result<u64> {
    let encoded: Option<String> = connection
        .query_row(
            "SELECT value FROM meta WHERE key='metadata_units_generation'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    encoded
        .map(|value| value.parse().context("invalid metadata unit generation"))
        .transpose()
        .map(|value| value.unwrap_or(0))
}

// Caller holds a read/write transaction so multi-field fence proofs share one
// committed cut. Only required collections are decoded, never app_state.
pub(crate) fn read_metadata_for_fence(
    connection: &rusqlite::Connection,
    fields: &[&str],
) -> Result<Option<PersistedState>> {
    let Some(loaded) = read_persisted_metadata_fields(connection, fields)? else {
        return Ok(None);
    };
    metadata_for_fence_from_fields(loaded, fields)
}

fn metadata_for_fence_from_fields(
    mut loaded: serde_json::Map<String, Value>,
    fields: &[&str],
) -> Result<Option<PersistedState>> {
    let mut value = serde_json::json!({
        "nextSessionNumber": 0, "nextMessageNumber": 0, "projects": [], "sessions": [],
        // This selected-field projection is never a whole-store reader.
        // A containment fence explicitly replaces this field below.
        "engramSessionObligations": EngramSessionObligationLedger::empty()
    });
    for field in fields {
        let Some(field_value) = loaded.remove(*field) else {
            return Ok(None);
        };
        value[*field] = field_value;
    }
    Ok(Some(serde_json::from_value(value)?))
}
