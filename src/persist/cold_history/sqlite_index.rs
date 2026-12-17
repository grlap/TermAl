// Disk-only SQLite derived index for the five cold-history metadata fields.
//
// `state_metadata_units` (`PRIMARY KEY (field_name, item_key)`) remains the
// single durable source of truth. `state_cold_history_index` is a derived,
// rebuildable WITHOUT ROWID index table storing only `(family, tuple_key,
// field_name, item_key)` with a reverse index `(field_name, item_key)` for
// O(memberships) changed-row maintenance and zero JSON payload duplication.
// No SQLite triggers are created.

use super::extract::{
    ACTIVE_CANDIDATE_FAMILIES, ACTIVE_CANDIDATE_TUPLE_KEY, COLD_HISTORY_FIELDS, ColdHistoryField,
    ColdHistoryIndexFamily, ColdHistoryMembership, ColdHistoryQuery, extract_unit_from_json,
    memberships_indicate_inherently_active,
};
use crate::engram::host_adapter::EngramAuthorityStoreKey;
use crate::persist::metadata_unit_generation;
use anyhow::{Context, Result, bail};
use rusqlite::OptionalExtension;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::ControlFlow;

pub(crate) const COLD_HISTORY_INDEX_TABLE: &str = "state_cold_history_index";
pub(crate) const COLD_HISTORY_REVERSE_INDEX: &str = "idx_state_cold_history_reverse";
pub(crate) const COLD_HISTORY_INDEX_VERSION_KEY: &str = "cold_history_index_version";
pub(crate) const COLD_HISTORY_INDEX_GENERATION_KEY: &str = "cold_history_index_generation";
pub(crate) const COLD_HISTORY_INDEX_VERSION: &str = "3";

pub(crate) const DEFAULT_COLD_HISTORY_PAGE_SIZE: usize = 256;

pub(crate) const SQLITE_COLD_HISTORY_INDEX_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS state_cold_history_index (
    family TEXT NOT NULL,
    tuple_key TEXT NOT NULL,
    field_name TEXT NOT NULL,
    item_key TEXT NOT NULL,
    PRIMARY KEY (family, tuple_key, field_name, item_key)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS idx_state_cold_history_reverse
    ON state_cold_history_index (field_name, item_key);
";

/// Canonical SQL statements executed by the derived index and PK readers,
/// shared directly with the EXPLAIN QUERY PLAN verification suite.
pub(crate) const SQL_PAGE_INDEX_KEYS: &str = "SELECT item_key
         FROM state_cold_history_index
         WHERE family = ?1 AND tuple_key = ?2 AND field_name = ?3 AND item_key > ?4
         ORDER BY item_key ASC
         LIMIT ?5";

pub(crate) const SQL_REVERSE_SELECT_MEMBERSHIPS: &str = "SELECT family, tuple_key
             FROM state_cold_history_index
             WHERE field_name = ?1 AND item_key = ?2";

pub(crate) const SQL_REVERSE_DELETE_MEMBERSHIPS: &str =
    "DELETE FROM state_cold_history_index WHERE field_name = ?1 AND item_key = ?2";

pub(crate) const SQL_PK_READ_UNIT: &str = "SELECT kind, value_json
             FROM state_metadata_units
             WHERE field_name = ?1 AND item_key = ?2";

pub(crate) const SQL_PAGE_FIELD_KEYS: &str = "SELECT item_key
         FROM state_metadata_units
         WHERE field_name = ?1 AND item_key > ?2
         ORDER BY item_key ASC
         LIMIT ?3";

pub(crate) const SQL_PAGE_DISTINCT_TUPLES_AFTER: &str = "SELECT DISTINCT tuple_key
                 FROM state_cold_history_index
                 WHERE family = ?1 AND field_name = ?2 AND tuple_key > ?3
                 ORDER BY tuple_key ASC
                 LIMIT ?4";

pub(crate) const SQL_PAGE_FAMILY_ENTRIES_AFTER: &str = "SELECT tuple_key, item_key
                 FROM state_cold_history_index
                 WHERE family = ?1
                   AND (tuple_key, field_name, item_key) > (?3, ?2, ?4)
                   AND +field_name = ?2
                 ORDER BY tuple_key ASC, field_name ASC, item_key ASC
                 LIMIT ?5";

/// Distinguishes a classified unit decoding/kind refusal (safe to invalidate
/// the derived index marker while the transaction remains live) from SQLite
/// statement/storage errors (which MUST propagate and abort the transaction).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ColdHistoryIndexUpsertOutcome {
    Updated,
    Unindexable(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ColdHistorySqliteStats {
    pub(crate) rebuild_count: usize,
    pub(crate) rebuild_rows_streamed: usize,
    pub(crate) rebuild_memberships_written: usize,
    pub(crate) rebuild_active_rows_restored: usize,
    pub(crate) delta_reverse_probes: usize,
    pub(crate) delta_memberships_deleted: usize,
    pub(crate) delta_memberships_inserted: usize,
    pub(crate) delta_unchanged_skips: usize,
    pub(crate) index_key_probes: usize,
    pub(crate) pk_unit_fetches: usize,
    pub(crate) stream_rows_visited: usize,
    pub(crate) closure_run_visits: usize,
    pub(crate) closure_unit_visits: usize,
    pub(crate) closure_edge_traversals: usize,
}

#[cfg(test)]
thread_local! {
    static TEST_COLD_HISTORY_SQLITE_STATS: std::cell::Cell<ColdHistorySqliteStats> =
        const { std::cell::Cell::new(ColdHistorySqliteStats {
            rebuild_count: 0,
            rebuild_rows_streamed: 0,
            rebuild_memberships_written: 0,
            rebuild_active_rows_restored: 0,
            delta_reverse_probes: 0,
            delta_memberships_deleted: 0,
            delta_memberships_inserted: 0,
            delta_unchanged_skips: 0,
            index_key_probes: 0,
            pk_unit_fetches: 0,
            stream_rows_visited: 0,
            closure_run_visits: 0,
            closure_unit_visits: 0,
            closure_edge_traversals: 0,
        }) };
}

#[cfg(test)]
pub(crate) fn reset_test_cold_history_sqlite_stats() {
    TEST_COLD_HISTORY_SQLITE_STATS.with(|cell| cell.set(ColdHistorySqliteStats::default()));
}

#[cfg(test)]
pub(crate) fn test_cold_history_sqlite_stats() -> ColdHistorySqliteStats {
    TEST_COLD_HISTORY_SQLITE_STATS.with(std::cell::Cell::get)
}

fn record_sqlite_stat(_update: impl FnOnce(&mut ColdHistorySqliteStats)) {
    #[cfg(test)]
    TEST_COLD_HISTORY_SQLITE_STATS.with(|cell| {
        let mut stats = cell.get();
        _update(&mut stats);
        cell.set(stats);
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ColdHistoryRebuildReason {
    MissingTable,
    IncompatibleSchema,
    IncompatibleVersion,
    MissingValidityMarker,
    GenerationMismatch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ColdHistoryIndexStatus {
    Current { generation: u64 },
    Absent,
    NeedsRebuild { reason: ColdHistoryRebuildReason },
}

/// Typed error returned when an indexed lookup is attempted while
/// `state_cold_history_index` is not `Current` in the caller's read snapshot,
/// keeping refusal explicitly distinguishable from a valid empty result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ColdHistoryIndexUnavailable(pub(crate) ColdHistoryIndexStatus);

impl std::fmt::Display for ColdHistoryIndexUnavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "cold-history index is not Current in this snapshot ({:?})",
            self.0
        )
    }
}

impl std::error::Error for ColdHistoryIndexUnavailable {}

fn read_meta_value(connection: &rusqlite::Connection, key: &str) -> Result<Option<String>> {
    connection
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            rusqlite::params![key],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .with_context(|| format!("failed to read meta key `{key}`"))
}

fn cold_history_index_table_exists(connection: &rusqlite::Connection) -> Result<bool> {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            rusqlite::params![COLD_HISTORY_INDEX_TABLE],
            |row| row.get::<_, bool>(0),
        )
        .context("failed to check state_cold_history_index presence")
}

fn validate_cold_history_index_schema(connection: &rusqlite::Connection) -> Result<bool> {
    let table_sql: Option<String> = connection
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
            rusqlite::params![COLD_HISTORY_INDEX_TABLE],
            |row| row.get(0),
        )
        .optional()
        .context("failed to inspect state_cold_history_index DDL")?;
    let Some(table_sql) = table_sql else {
        return Ok(false);
    };
    if !table_sql.to_ascii_uppercase().contains("WITHOUT ROWID") {
        return Ok(false);
    }
    let mut col_stmt = connection
        .prepare("PRAGMA table_info(state_cold_history_index)")
        .context("failed to inspect state_cold_history_index columns")?;
    let columns = col_stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(1)?,
                row.get::<_, i64>(5)?, // pk ordinal (1-based)
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()
        .context("failed to read state_cold_history_index columns")?;
    let expected_columns = vec![
        ("family".to_owned(), 1),
        ("tuple_key".to_owned(), 2),
        ("field_name".to_owned(), 3),
        ("item_key".to_owned(), 4),
    ];
    if columns != expected_columns {
        return Ok(false);
    }

    let reverse_exists: bool = connection
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM sqlite_master
                WHERE type = 'index' AND name = ?1 AND tbl_name = ?2
            )",
            rusqlite::params![COLD_HISTORY_REVERSE_INDEX, COLD_HISTORY_INDEX_TABLE],
            |row| row.get(0),
        )
        .context("failed to inspect idx_state_cold_history_reverse")?;
    if !reverse_exists {
        return Ok(false);
    }
    let mut idx_stmt = connection
        .prepare("PRAGMA index_info(idx_state_cold_history_reverse)")
        .context("failed to inspect idx_state_cold_history_reverse columns")?;
    let reverse_cols = idx_stmt
        .query_map([], |row| row.get::<_, String>(2))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .context("failed to read idx_state_cold_history_reverse columns")?;
    Ok(reverse_cols == ["field_name", "item_key"])
}

/// Checks whether the disk-only derived index is present, schema-compatible,
/// and synchronized with `metadata_units_generation` in the current snapshot.
pub(crate) fn cold_history_index_status(
    connection: &rusqlite::Connection,
) -> Result<ColdHistoryIndexStatus> {
    let table_exists = cold_history_index_table_exists(connection)?;
    let version = read_meta_value(connection, COLD_HISTORY_INDEX_VERSION_KEY)?;
    let generation_str = read_meta_value(connection, COLD_HISTORY_INDEX_GENERATION_KEY)?;
    if !table_exists {
        if version.is_none() && generation_str.is_none() {
            return Ok(ColdHistoryIndexStatus::Absent);
        }
        return Ok(ColdHistoryIndexStatus::NeedsRebuild {
            reason: ColdHistoryRebuildReason::MissingTable,
        });
    }
    if !validate_cold_history_index_schema(connection)? {
        return Ok(ColdHistoryIndexStatus::NeedsRebuild {
            reason: ColdHistoryRebuildReason::IncompatibleSchema,
        });
    }
    if version.as_deref() != Some(COLD_HISTORY_INDEX_VERSION) {
        return Ok(ColdHistoryIndexStatus::NeedsRebuild {
            reason: ColdHistoryRebuildReason::IncompatibleVersion,
        });
    }
    let Some(indexed_generation) = generation_str.and_then(|value| value.parse::<u64>().ok())
    else {
        return Ok(ColdHistoryIndexStatus::NeedsRebuild {
            reason: ColdHistoryRebuildReason::MissingValidityMarker,
        });
    };
    let current_generation = metadata_unit_generation(connection)?;
    if indexed_generation != current_generation {
        return Ok(ColdHistoryIndexStatus::NeedsRebuild {
            reason: ColdHistoryRebuildReason::GenerationMismatch,
        });
    }
    Ok(ColdHistoryIndexStatus::Current {
        generation: current_generation,
    })
}

/// External pin hints passed to a consistent legacy rebuild so the restored
/// active subset includes rows pinned by live waits or unresolved journals
/// even when the row's own terminal flag alone would look settled.
#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub(crate) struct ColdHistoryRebuildPinHints {
    pub(crate) active_run_ids: BTreeSet<String>,
    pub(crate) unresolved_naming_works: BTreeSet<(EngramAuthorityStoreKey, String)>,
}

/// Independent protection reasons carried on each restored active unit across
/// both streaming rebuild and current-index reopen. Inherent content activity
/// (`*Active`) is tracked separately by the unit's decoded memberships and
/// never fabricates a manual pin here.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ColdHistoryRestoredPins {
    /// Directly matched by `pin_hints.active_run_ids`.
    pub(crate) active_run_hint: bool,
    /// Matched by `pin_hints.unresolved_naming_works`.
    pub(crate) unresolved_authority_hint: bool,
    /// Pulled in by cross-row active-run dependency closure from a distinct
    /// active unit or transitive run link (never from a row's own sole
    /// self-reference).
    pub(crate) dependency: bool,
}

/// One restored active/hot unit returned from a single-pass rebuild. Settled
/// cold rows are NOT included here; they remain on disk in `state_metadata_units`.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RestoredActiveUnit {
    pub(crate) item_key: String,
    pub(crate) value_json: String,
    pub(crate) memberships: BTreeSet<ColdHistoryMembership>,
    pub(crate) restored_pins: ColdHistoryRestoredPins,
}

/// Outcome of a consistent streaming rebuild or verification pass.
#[allow(dead_code)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ColdHistoryRebuildReport {
    pub(crate) generation: u64,
    pub(crate) rebuilt: bool,
    pub(crate) logical_totals: BTreeMap<ColdHistoryField, usize>,
    pub(crate) active_subset: BTreeMap<ColdHistoryField, BTreeMap<String, RestoredActiveUnit>>,
    pub(crate) rows_streamed: usize,
    pub(crate) memberships_written: usize,
}

/// Ensures the derived index table and validity markers are current in the
/// active SQLite transaction. If already `Current`, performs zero history
/// scans (reads only the five tiny `""` header totals and restores the exact
/// active subset via indexed `*Active`/hint probes). If missing, incompatible,
/// or stale, streams one consistent rebuild over the five cold-history fields
/// and restores only the active subset.
#[allow(dead_code)]
pub(crate) fn ensure_cold_history_index_in_tx(
    connection: &rusqlite::Connection,
    pin_hints: &ColdHistoryRebuildPinHints,
    page_size: usize,
) -> Result<ColdHistoryRebuildReport> {
    let status = cold_history_index_status(connection)?;
    if let ColdHistoryIndexStatus::Current { generation } = status {
        let mut logical_totals = BTreeMap::new();
        for field in COLD_HISTORY_FIELDS {
            logical_totals.insert(field, read_field_header_total(connection, field)?);
        }
        let active_subset = restore_active_subset_from_current_index(connection, pin_hints)?;
        return Ok(ColdHistoryRebuildReport {
            generation,
            rebuilt: false,
            logical_totals,
            active_subset,
            rows_streamed: 0,
            memberships_written: 0,
        });
    }
    rebuild_cold_history_index_in_tx(connection, pin_hints, page_size)
}

/// Streams a single consistent rebuild of `state_cold_history_index` inside an
/// open transaction, restoring only the active subset into memory and updating
/// validity metadata atomically with the rebuilt index.
#[allow(dead_code)]
pub(crate) fn rebuild_cold_history_index_in_tx(
    connection: &rusqlite::Connection,
    pin_hints: &ColdHistoryRebuildPinHints,
    page_size: usize,
) -> Result<ColdHistoryRebuildReport> {
    let page_size = page_size.max(1);
    if !validate_cold_history_index_schema(connection)? {
        connection
            .execute_batch(
                "DROP TABLE IF EXISTS state_cold_history_index;
                 DROP INDEX IF EXISTS idx_state_cold_history_reverse;",
            )
            .context("failed to reset incompatible state_cold_history_index")?;
        connection
            .execute_batch(SQLITE_COLD_HISTORY_INDEX_SCHEMA)
            .context("failed to create state_cold_history_index schema")?;
    } else {
        connection
            .execute("DELETE FROM state_cold_history_index", [])
            .context("failed to clear stale state_cold_history_index")?;
    }

    let generation = metadata_unit_generation(connection)?;
    let mut logical_totals = BTreeMap::new();
    let mut active_subset: BTreeMap<ColdHistoryField, BTreeMap<String, RestoredActiveUnit>> =
        BTreeMap::new();
    let mut inherent_run_origins: BTreeMap<String, BTreeSet<(ColdHistoryField, String)>> =
        BTreeMap::new();
    let mut rows_streamed = 0usize;
    let mut memberships_written = 0usize;

    {
        let mut insert_stmt = connection.prepare_cached(
            "INSERT OR IGNORE INTO state_cold_history_index(family, tuple_key, field_name, item_key)
             VALUES(?1, ?2, ?3, ?4)",
        )?;
        for field in COLD_HISTORY_FIELDS {
            let header_total = read_field_header_total(connection, field)?;
            logical_totals.insert(field, header_total);
            let mut cursor = String::new();
            let mut counted_entries = 0usize;
            loop {
                let page = read_field_entry_page(connection, field, cursor.as_str(), page_size)?;
                if page.is_empty() {
                    break;
                }
                for (item_key, value_json) in page {
                    cursor = item_key.clone();
                    counted_entries += 1;
                    rows_streamed += 1;
                    let extracted = extract_unit_from_json(field, &value_json)?;
                    for membership in &extracted.memberships {
                        insert_stmt.execute(rusqlite::params![
                            membership.family.as_str(),
                            membership.tuple_key.as_str(),
                            field.as_str(),
                            item_key.as_str(),
                        ])?;
                        memberships_written += 1;
                    }
                    let pinned_naming_work = extracted
                        .naming_work_key
                        .as_ref()
                        .is_some_and(|work| pin_hints.unresolved_naming_works.contains(work));
                    if extracted.inherently_active {
                        for run_id in extracted.referenced_run_ids {
                            inherent_run_origins
                                .entry(run_id)
                                .or_default()
                                .insert((field, item_key.clone()));
                        }
                    }
                    if extracted.inherently_active || pinned_naming_work {
                        active_subset.entry(field).or_default().insert(
                            item_key.clone(),
                            RestoredActiveUnit {
                                item_key,
                                value_json,
                                memberships: extracted.memberships,
                                restored_pins: ColdHistoryRestoredPins {
                                    unresolved_authority_hint: pinned_naming_work,
                                    ..ColdHistoryRestoredPins::default()
                                },
                            },
                        );
                    }
                }
            }
            if header_total != counted_entries {
                bail!(
                    "cold-history rebuild header mismatch for `{}`: header={header_total}, entries={counted_entries}",
                    field.as_str()
                );
            }
        }
    }

    // Expand all active-run dependencies (both hinted and discovered from
    // inherently active rows) using the freshly built index so rebuild and
    // current-index reopen compute the exact same order-independent closure
    // and restored-pin provenance.
    expand_active_run_dependencies_from_index(
        connection,
        &mut active_subset,
        &pin_hints.active_run_ids,
        &inherent_run_origins,
    )?;

    write_cold_history_index_validity(connection, generation)?;
    let restored_count: usize = active_subset.values().map(BTreeMap::len).sum();
    record_sqlite_stat(|stats| {
        stats.rebuild_count += 1;
        stats.rebuild_rows_streamed += rows_streamed;
        stats.rebuild_memberships_written += memberships_written;
        stats.rebuild_active_rows_restored += restored_count;
    });
    Ok(ColdHistoryRebuildReport {
        generation,
        rebuilt: true,
        logical_totals,
        active_subset,
        rows_streamed,
        memberships_written,
    })
}

/// Restores the exact same active subset (inherently active rows via indexed
/// `*Active` families, pin-hinted rows, and cross-field active-run dependency
/// closure) from an already-`Current` index with zero whole-history scan.
#[allow(dead_code)]
pub(crate) fn restore_active_subset_from_current_index(
    connection: &rusqlite::Connection,
    pin_hints: &ColdHistoryRebuildPinHints,
) -> Result<BTreeMap<ColdHistoryField, BTreeMap<String, RestoredActiveUnit>>> {
    let mut active_subset: BTreeMap<ColdHistoryField, BTreeMap<String, RestoredActiveUnit>> =
        BTreeMap::new();
    let mut inherent_run_origins: BTreeMap<String, BTreeSet<(ColdHistoryField, String)>> =
        BTreeMap::new();

    // 1. Restore inherently active rows from indexed `*Active` families.
    for family in ACTIVE_CANDIDATE_FAMILIES {
        let field = family.field();
        let keys = page_index_keys(
            connection,
            family,
            ACTIVE_CANDIDATE_TUPLE_KEY,
            field,
            None,
            usize::MAX,
        )?;
        if keys.is_empty() {
            continue;
        }
        let fetched = read_units_by_pks(connection, field, &keys)?;
        for (item_key, value_json) in fetched {
            let extracted = extract_unit_from_json(field, &value_json)?;
            for run_id in extracted.referenced_run_ids {
                inherent_run_origins
                    .entry(run_id)
                    .or_default()
                    .insert((field, item_key.clone()));
            }
            active_subset.entry(field).or_default().insert(
                item_key.clone(),
                RestoredActiveUnit {
                    item_key,
                    value_json,
                    memberships: extracted.memberships,
                    restored_pins: ColdHistoryRestoredPins::default(),
                },
            );
        }
    }

    // 2. Restore externally pin-hinted naming works, merging the independent
    //    `unresolved_authority_hint` reason onto keys already restored as
    //    inherently active without re-fetching or double counting them.
    for (store, work_id) in &pin_hints.unresolved_naming_works {
        let query = ColdHistoryQuery::NamingWork(store, work_id);
        let field = query.field();
        let membership = query.membership()?;
        let keys = page_index_keys(
            connection,
            membership.family,
            &membership.tuple_key,
            field,
            None,
            usize::MAX,
        )?;
        let mut missing = Vec::new();
        for key in keys {
            if let Some(existing) = active_subset
                .get_mut(&field)
                .and_then(|rows| rows.get_mut(&key))
            {
                existing.restored_pins.unresolved_authority_hint = true;
            } else {
                missing.push(key);
            }
        }
        if missing.is_empty() {
            continue;
        }
        let fetched = read_units_by_pks(connection, field, &missing)?;
        for (item_key, value_json) in fetched {
            let extracted = extract_unit_from_json(field, &value_json)?;
            active_subset.entry(field).or_default().insert(
                item_key.clone(),
                RestoredActiveUnit {
                    item_key,
                    value_json,
                    memberships: extracted.memberships,
                    restored_pins: ColdHistoryRestoredPins {
                        unresolved_authority_hint: true,
                        ..ColdHistoryRestoredPins::default()
                    },
                },
            );
        }
    }

    // 3. Expand all active-run dependencies (both hinted and inherently active).
    expand_active_run_dependencies_from_index(
        connection,
        &mut active_subset,
        &pin_hints.active_run_ids,
        &inherent_run_origins,
    )?;
    Ok(active_subset)
}

#[allow(dead_code)]
fn expand_active_run_dependencies_from_index(
    connection: &rusqlite::Connection,
    active_subset: &mut BTreeMap<ColdHistoryField, BTreeMap<String, RestoredActiveUnit>>,
    hinted_active_runs: &BTreeSet<String>,
    inherent_run_origins: &BTreeMap<String, BTreeSet<(ColdHistoryField, String)>>,
) -> Result<()> {
    let mut unit_referenced_runs: BTreeMap<(ColdHistoryField, String), BTreeSet<String>> =
        BTreeMap::new();
    for (run_id, origins) in inherent_run_origins {
        for origin in origins {
            unit_referenced_runs
                .entry(origin.clone())
                .or_default()
                .insert(run_id.clone());
        }
    }

    let mut seed_runs: BTreeSet<String> = hinted_active_runs.clone();
    seed_runs.extend(inherent_run_origins.keys().cloned());

    // Single-pass linear O(V + E) bipartite connected-component BFS across
    // reachable `(run_id <-> unit)` components. Marking on enqueue guarantees
    // every reachable run and every reachable unit is visited at most once,
    // avoiding O(N^2) root-set growth when one proof links many hinted runs.
    let mut visited_runs: BTreeSet<String> = BTreeSet::new();
    let mut visited_units: BTreeSet<(ColdHistoryField, String)> = BTreeSet::new();

    for seed_run in seed_runs {
        if !visited_runs.insert(seed_run.clone()) {
            continue;
        }
        let mut run_queue: VecDeque<String> = VecDeque::new();
        run_queue.push_back(seed_run);

        let mut component_hint_count: usize = 0;
        let mut component_inherent_units: Vec<(ColdHistoryField, String)> = Vec::new();
        let mut component_units: BTreeSet<(ColdHistoryField, String)> = BTreeSet::new();
        let mut direct_hint_counts: BTreeMap<(ColdHistoryField, String), usize> = BTreeMap::new();

        while let Some(run_id) = run_queue.pop_front() {
            record_sqlite_stat(|stats| stats.closure_run_visits += 1);
            let is_hinted = hinted_active_runs.contains(&run_id);
            if is_hinted {
                component_hint_count += 1;
            }

            let queries = [
                ColdHistoryQuery::RegRun(&run_id),
                ColdHistoryQuery::ObsSummaryRun(&run_id),
                ColdHistoryQuery::ObsArtifactRun(&run_id),
                ColdHistoryQuery::CmpReferencedRun(&run_id),
            ];
            let mut matched_units: BTreeSet<(ColdHistoryField, String)> = BTreeSet::new();
            for query in queries {
                let field = query.field();
                let membership = query.membership()?;
                let keys = page_index_keys(
                    connection,
                    membership.family,
                    &membership.tuple_key,
                    field,
                    None,
                    usize::MAX,
                )?;
                let missing_keys = keys
                    .iter()
                    .filter(|item_key| {
                        !active_subset
                            .get(&field)
                            .is_some_and(|rows| rows.contains_key(item_key.as_str()))
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                if !missing_keys.is_empty() {
                    let fetched = read_units_by_pks(connection, field, &missing_keys)?;
                    for (item_key, value_json) in fetched {
                        let extracted = extract_unit_from_json(field, &value_json)?;
                        unit_referenced_runs
                            .entry((field, item_key.clone()))
                            .or_default()
                            .extend(extracted.referenced_run_ids);
                        active_subset.entry(field).or_default().insert(
                            item_key.clone(),
                            RestoredActiveUnit {
                                item_key,
                                value_json,
                                memberships: extracted.memberships,
                                restored_pins: ColdHistoryRestoredPins::default(),
                            },
                        );
                    }
                }
                for item_key in keys {
                    if active_subset
                        .get(&field)
                        .is_some_and(|rows| rows.contains_key(&item_key))
                    {
                        matched_units.insert((field, item_key));
                    }
                }
            }

            for (field, item_key) in matched_units {
                record_sqlite_stat(|stats| stats.closure_edge_traversals += 1);
                let unit_id = (field, item_key.clone());
                if is_hinted {
                    *direct_hint_counts.entry(unit_id.clone()).or_default() += 1;
                }
                if visited_units.insert(unit_id.clone()) {
                    record_sqlite_stat(|stats| stats.closure_unit_visits += 1);
                    component_units.insert(unit_id.clone());
                    let is_inherently_active = active_subset
                        .get(&field)
                        .and_then(|rows| rows.get(&item_key))
                        .is_some_and(|unit| {
                            memberships_indicate_inherently_active(&unit.memberships)
                        });
                    if is_inherently_active && component_inherent_units.len() < 2 {
                        component_inherent_units.push(unit_id.clone());
                    }
                    if let Some(referenced) = unit_referenced_runs.get(&unit_id) {
                        for linked_run in referenced {
                            if visited_runs.insert(linked_run.clone()) {
                                run_queue.push_back(linked_run.clone());
                            }
                        }
                    }
                }
            }
        }

        // Derive independent restored-pin provenance once per unit in this
        // component while preserving any non-graph pins already present.
        for unit_id in component_units {
            let direct_hints = direct_hint_counts.get(&unit_id).copied().unwrap_or(0);
            let has_indirect_hint = component_hint_count > direct_hints;
            let has_other_inherent = component_inherent_units
                .iter()
                .any(|inherent_id| inherent_id != &unit_id);
            let (field, item_key) = unit_id;
            if let Some(unit) = active_subset
                .get_mut(&field)
                .and_then(|rows| rows.get_mut(&item_key))
            {
                unit.restored_pins.active_run_hint |= direct_hints > 0;
                unit.restored_pins.dependency |= has_indirect_hint || has_other_inherent;
            }
        }
    }
    Ok(())
}

pub(crate) fn write_cold_history_index_validity(
    connection: &rusqlite::Connection,
    generation: u64,
) -> Result<()> {
    connection
        .execute(
            "INSERT INTO meta(key, value) VALUES(?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![COLD_HISTORY_INDEX_VERSION_KEY, COLD_HISTORY_INDEX_VERSION],
        )
        .context("failed to write cold_history_index_version")?;
    write_cold_history_index_generation(connection, generation)
}

pub(crate) fn write_cold_history_index_generation(
    connection: &rusqlite::Connection,
    generation: u64,
) -> Result<()> {
    connection
        .execute(
            "INSERT INTO meta(key, value) VALUES(?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![COLD_HISTORY_INDEX_GENERATION_KEY, generation.to_string()],
        )
        .context("failed to write cold_history_index_generation")?;
    Ok(())
}

/// Removes all derived index memberships for one deleted `(field, item_key)`
/// using the reverse index `(field_name, item_key)`.
pub(crate) fn delete_cold_history_index_entry_in_tx(
    connection: &rusqlite::Connection,
    field: ColdHistoryField,
    item_key: &str,
) -> Result<()> {
    if item_key.is_empty() {
        return Ok(());
    }
    let mut delete_stmt = connection.prepare_cached(SQL_REVERSE_DELETE_MEMBERSHIPS)?;
    let deleted = delete_stmt
        .execute(rusqlite::params![field.as_str(), item_key])
        .with_context(|| {
            format!(
                "failed to delete cold-history index entries for `{}` `{item_key}`",
                field.as_str()
            )
        })?;
    record_sqlite_stat(|stats| {
        stats.delta_reverse_probes += 1;
        stats.delta_memberships_deleted += deleted;
    });
    Ok(())
}

/// Diffs and updates derived index memberships for one upserted cold-history
/// entry inside the active writer transaction. Reads existing memberships ONLY
/// from the covering reverse index `(field_name, item_key)` (never re-reading
/// `state_metadata_units.value_json`).
///
/// Classifies kind/JSON extraction failures as `Ok(Unindexable(_))` BEFORE
/// executing any SQL so the caller can safely invalidate the index marker while
/// the transaction is live; every SQLite error propagates as `Err(_)` so
/// transaction atomicity is never broken.
pub(crate) fn upsert_cold_history_index_entry_in_tx(
    connection: &rusqlite::Connection,
    field: ColdHistoryField,
    item_key: &str,
    kind: &str,
    value_json: &str,
) -> Result<ColdHistoryIndexUpsertOutcome> {
    if item_key.is_empty() {
        return Ok(ColdHistoryIndexUpsertOutcome::Updated);
    }
    if kind != "entry" {
        let reason = format!(
            "unexpected cold-history unit kind `{kind}` for `{}` `{item_key}`",
            field.as_str()
        );
        return Ok(ColdHistoryIndexUpsertOutcome::Unindexable(reason));
    }
    let next_memberships = match extract_unit_from_json(field, value_json) {
        Ok(extracted) => extracted.memberships,
        Err(err) => {
            return Ok(ColdHistoryIndexUpsertOutcome::Unindexable(format!(
                "{err:#}"
            )));
        }
    };
    let existing_memberships = {
        let mut select_stmt = connection.prepare_cached(SQL_REVERSE_SELECT_MEMBERSHIPS)?;
        let rows = select_stmt.query_map(rusqlite::params![field.as_str(), item_key], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut existing = BTreeSet::new();
        for row in rows {
            let (family_str, tuple_key) = row?;
            let Some(family) = ColdHistoryIndexFamily::from_str(&family_str) else {
                return Ok(ColdHistoryIndexUpsertOutcome::Unindexable(format!(
                    "unknown cold-history index family `{family_str}`"
                )));
            };
            existing.insert(ColdHistoryMembership::new(family, tuple_key));
        }
        existing
    };
    record_sqlite_stat(|stats| stats.delta_reverse_probes += 1);

    if existing_memberships == next_memberships {
        record_sqlite_stat(|stats| stats.delta_unchanged_skips += 1);
        return Ok(ColdHistoryIndexUpsertOutcome::Updated);
    }

    let mut delete_stmt = connection.prepare_cached(
        "DELETE FROM state_cold_history_index
         WHERE family = ?1 AND tuple_key = ?2 AND field_name = ?3 AND item_key = ?4",
    )?;
    let mut deleted = 0usize;
    for obsolete in existing_memberships.difference(&next_memberships) {
        deleted += delete_stmt.execute(rusqlite::params![
            obsolete.family.as_str(),
            obsolete.tuple_key.as_str(),
            field.as_str(),
            item_key,
        ])?;
    }

    let mut insert_stmt = connection.prepare_cached(
        "INSERT OR IGNORE INTO state_cold_history_index(family, tuple_key, field_name, item_key)
         VALUES(?1, ?2, ?3, ?4)",
    )?;
    let mut inserted = 0usize;
    for added in next_memberships.difference(&existing_memberships) {
        inserted += insert_stmt.execute(rusqlite::params![
            added.family.as_str(),
            added.tuple_key.as_str(),
            field.as_str(),
            item_key,
        ])?;
    }

    record_sqlite_stat(|stats| {
        stats.delta_memberships_deleted += deleted;
        stats.delta_memberships_inserted += inserted;
    });
    Ok(ColdHistoryIndexUpsertOutcome::Updated)
}

/// Invalidates the derived index validity marker so readers never rely on
/// partial/unindexed negatives if an unindexable row was written.
pub(crate) fn invalidate_cold_history_index_in_tx(connection: &rusqlite::Connection) -> Result<()> {
    connection
        .execute(
            "DELETE FROM meta WHERE key = ?1",
            rusqlite::params![COLD_HISTORY_INDEX_GENERATION_KEY],
        )
        .context("failed to invalidate cold_history_index_generation")?;
    Ok(())
}

/// Reads the logical collection total from the `""` header row in
/// `state_metadata_units` via primary-key seek.
#[allow(dead_code)]
pub(crate) fn read_field_header_total(
    connection: &rusqlite::Connection,
    field: ColdHistoryField,
) -> Result<usize> {
    let row: Option<(String, String)> = connection
        .query_row(
            "SELECT kind, value_json
             FROM state_metadata_units
             WHERE field_name = ?1 AND item_key = ''",
            rusqlite::params![field.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .with_context(|| format!("failed to read header total for `{}`", field.as_str()))?;
    let Some((kind, encoded)) = row else {
        return Ok(0);
    };
    if kind != field.header_kind() {
        bail!(
            "invalid metadata header kind `{kind}` for `{}` (expected `{}`)",
            field.as_str(),
            field.header_kind()
        );
    }
    encoded.parse::<usize>().with_context(|| {
        format!(
            "invalid metadata header total `{encoded}` for `{}`",
            field.as_str()
        )
    })
}

/// Point-reads one unit's `value_json` from `state_metadata_units` by exact PK.
#[allow(dead_code)]
pub(crate) fn read_unit_by_pk(
    connection: &rusqlite::Connection,
    field: ColdHistoryField,
    item_key: &str,
) -> Result<Option<String>> {
    if item_key.is_empty() {
        return Ok(None);
    }
    record_sqlite_stat(|stats| stats.pk_unit_fetches += 1);
    let row: Option<(String, String)> = connection
        .query_row(
            SQL_PK_READ_UNIT,
            rusqlite::params![field.as_str(), item_key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .with_context(|| {
            format!(
                "failed to PK-read metadata unit `{}` `{item_key}`",
                field.as_str()
            )
        })?;
    match row {
        None => Ok(None),
        Some((kind, value_json)) if kind == "entry" => Ok(Some(value_json)),
        Some((kind, _)) => bail!(
            "unexpected metadata unit kind `{kind}` for `{}` `{item_key}`",
            field.as_str()
        ),
    }
}

/// PK-fetches only the requested `item_key`s from `state_metadata_units`,
/// avoiding scanning unrelated rows or large unrelated payloads.
#[allow(dead_code)]
pub(crate) fn read_units_by_pks(
    connection: &rusqlite::Connection,
    field: ColdHistoryField,
    item_keys: &[String],
) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    if item_keys.is_empty() {
        return Ok(out);
    }
    let mut stmt = connection.prepare_cached(SQL_PK_READ_UNIT)?;
    for item_key in item_keys {
        if item_key.is_empty() {
            continue;
        }
        record_sqlite_stat(|stats| stats.pk_unit_fetches += 1);
        let row: Option<(String, String)> = stmt
            .query_row(rusqlite::params![field.as_str(), item_key], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()
            .with_context(|| {
                format!(
                    "failed to PK-fetch metadata unit `{}` `{item_key}`",
                    field.as_str()
                )
            })?;
        if let Some((kind, value_json)) = row {
            if kind != "entry" {
                bail!(
                    "unexpected metadata unit kind `{kind}` for `{}` `{item_key}`",
                    field.as_str()
                );
            }
            out.insert(item_key.clone(), value_json);
        }
    }
    Ok(out)
}

/// Ordered keyset page of entry `item_key`s directly from `state_metadata_units`
/// (excluding the `""` header row).
#[allow(dead_code)]
pub(crate) fn page_field_keys(
    connection: &rusqlite::Connection,
    field: ColdHistoryField,
    after_item_key: Option<&str>,
    limit: usize,
) -> Result<Vec<String>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let after = after_item_key.unwrap_or("");
    let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut stmt = connection.prepare_cached(SQL_PAGE_FIELD_KEYS)?;
    let rows = stmt.query_map(rusqlite::params![field.as_str(), after, limit_i64], |row| {
        row.get::<_, String>(0)
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .with_context(|| format!("failed to page keys for `{}`", field.as_str()))
}

fn read_field_entry_page(
    connection: &rusqlite::Connection,
    field: ColdHistoryField,
    after_item_key: &str,
    limit: usize,
) -> Result<Vec<(String, String)>> {
    let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut stmt = connection.prepare_cached(
        "SELECT item_key, kind, value_json
         FROM state_metadata_units
         WHERE field_name = ?1 AND item_key > ?2
         ORDER BY item_key ASC
         LIMIT ?3",
    )?;
    let rows = stmt.query_map(
        rusqlite::params![field.as_str(), after_item_key, limit_i64],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        },
    )?;
    let mut out = Vec::new();
    for row in rows {
        let (item_key, kind, value_json) = row?;
        if kind != "entry" {
            bail!(
                "unexpected metadata unit kind `{kind}` while streaming `{}` `{item_key}`",
                field.as_str()
            );
        }
        out.push((item_key, value_json));
    }
    Ok(out)
}

/// Ordered keyset page of matching `item_key`s from `state_cold_history_index`
/// for one `(family, tuple_key, field_name)`. Preserves exact `item_key` order
/// (identical to `BTreeMap` key order and vector ordinal order).
#[allow(dead_code)]
pub(crate) fn page_index_keys(
    connection: &rusqlite::Connection,
    family: ColdHistoryIndexFamily,
    tuple_key: &str,
    field: ColdHistoryField,
    after_item_key: Option<&str>,
    limit: usize,
) -> Result<Vec<String>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    record_sqlite_stat(|stats| stats.index_key_probes += 1);
    let after = after_item_key.unwrap_or("");
    let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut stmt = connection.prepare_cached(SQL_PAGE_INDEX_KEYS)?;
    let rows = stmt.query_map(
        rusqlite::params![family.as_str(), tuple_key, field.as_str(), after, limit_i64],
        |row| row.get::<_, String>(0),
    )?;
    rows.collect::<rusqlite::Result<Vec<_>>>().with_context(|| {
        format!(
            "failed to page cold-history index keys for `{}` `{}`",
            family.as_str(),
            field.as_str()
        )
    })
}

/// Ordered keyset page of distinct `tuple_key` values for one index family
/// (e.g., `ObsTerminalArtifactRun`, `ObsUnfinishedArtifactRun`).
#[allow(dead_code)]
pub(crate) fn page_index_distinct_tuples(
    connection: &rusqlite::Connection,
    family: ColdHistoryIndexFamily,
    field: ColdHistoryField,
    after_tuple: Option<&str>,
    limit: usize,
) -> Result<Vec<String>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    record_sqlite_stat(|stats| stats.index_key_probes += 1);
    let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
    let collected: rusqlite::Result<Vec<String>> = match after_tuple {
        Some(after) => {
            let mut stmt = connection.prepare_cached(SQL_PAGE_DISTINCT_TUPLES_AFTER)?;
            let rows = stmt.query_map(
                rusqlite::params![family.as_str(), field.as_str(), after, limit_i64],
                |row| row.get::<_, String>(0),
            )?;
            rows.collect()
        }
        None => {
            let mut stmt = connection.prepare_cached(
                "SELECT DISTINCT tuple_key
                 FROM state_cold_history_index
                 WHERE family = ?1 AND field_name = ?2
                 ORDER BY tuple_key ASC
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(
                rusqlite::params![family.as_str(), field.as_str(), limit_i64],
                |row| row.get::<_, String>(0),
            )?;
            rows.collect()
        }
    };
    collected.with_context(|| {
        format!(
            "failed to page distinct tuples for `{}` `{}`",
            family.as_str(),
            field.as_str()
        )
    })
}

/// Ordered keyset page of `(tuple_key, item_key)` pairs across an entire
/// family (e.g., `all_terminal_keys` across all projects).
#[allow(dead_code)]
pub(crate) fn page_index_family_entries(
    connection: &rusqlite::Connection,
    family: ColdHistoryIndexFamily,
    field: ColdHistoryField,
    after_cursor: Option<(&str, &str)>,
    limit: usize,
) -> Result<Vec<(String, String)>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    record_sqlite_stat(|stats| stats.index_key_probes += 1);
    let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
    match after_cursor {
        Some((after_tuple, after_item)) => {
            let mut stmt = connection.prepare_cached(SQL_PAGE_FAMILY_ENTRIES_AFTER)?;
            let rows = stmt.query_map(
                rusqlite::params![
                    family.as_str(),
                    field.as_str(),
                    after_tuple,
                    after_item,
                    limit_i64
                ],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .context("failed to page family entries")
        }
        None => {
            let mut stmt = connection.prepare_cached(
                "SELECT tuple_key, item_key
                 FROM state_cold_history_index
                 WHERE family = ?1 AND +field_name = ?2
                 ORDER BY tuple_key ASC, field_name ASC, item_key ASC
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(
                rusqlite::params![family.as_str(), field.as_str(), limit_i64],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .context("failed to page family entries")
        }
    }
}

/// Streams all entries of one cold-history field in key/ordinal order inside
/// the caller's single SQLite transaction using bounded keyset pages, without
/// materializing the whole field in memory.
#[allow(dead_code)]
pub(crate) fn stream_field_units(
    tx: &rusqlite::Transaction<'_>,
    field: ColdHistoryField,
    page_size: usize,
    mut visitor: impl FnMut(&str, &str) -> Result<ControlFlow<()>>,
) -> Result<()> {
    let page_size = page_size.max(1);
    let mut cursor = String::new();
    loop {
        let page = read_field_entry_page(tx, field, cursor.as_str(), page_size)?;
        if page.is_empty() {
            break;
        }
        for (item_key, value_json) in page {
            cursor = item_key.clone();
            record_sqlite_stat(|stats| stats.stream_rows_visited += 1);
            if let ControlFlow::Break(()) = visitor(&item_key, &value_json)? {
                return Ok(());
            }
        }
    }
    Ok(())
}

/// Resolves exact `serde_json::Value` equality matches in `engramSourceSightings`
/// within the caller's single SQLite read transaction by verifying that the
/// derived index is `Current` in that snapshot, paging candidate ordinals from
/// `SightingTag`, and PK-fetching only those candidates for exact equality
/// verification. Returns `ColdHistoryIndexUnavailable` when the derived index
/// is `Absent` or `NeedsRebuild` rather than falling back or returning an
/// unverified empty result.
#[allow(dead_code)]
pub(crate) fn find_sighting_exact_indexed(
    tx: &rusqlite::Transaction<'_>,
    target: &Value,
    page_size: usize,
) -> Result<Vec<String>> {
    match cold_history_index_status(tx)? {
        ColdHistoryIndexStatus::Current { .. } => {}
        status => return Err(ColdHistoryIndexUnavailable(status).into()),
    }
    let page_size = page_size.max(1);
    let query = ColdHistoryQuery::SightingExact(target);
    let membership = query.membership()?;
    let mut matches = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let candidates = page_index_keys(
            tx,
            membership.family,
            &membership.tuple_key,
            ColdHistoryField::EngramSourceSightings,
            cursor.as_deref(),
            page_size,
        )?;
        if candidates.is_empty() {
            break;
        }
        cursor = candidates.last().cloned();
        let fetched = read_units_by_pks(tx, ColdHistoryField::EngramSourceSightings, &candidates)?;
        for item_key in candidates {
            let Some(encoded) = fetched.get(&item_key) else {
                bail!(
                    "indexed sighting `{item_key}` missing from state_metadata_units in Current snapshot"
                );
            };
            let decoded: Value = serde_json::from_str(encoded)
                .context("failed to decode sighting unit for exact verification")?;
            if &decoded == target {
                matches.push(item_key);
            }
        }
    }
    Ok(matches)
}

/// Streaming exact `serde_json::Value` equality scan within the caller's single
/// SQLite transaction for unkeyed/legacy `engramSourceSightings` values without
/// depending on the derived index or loading the full vector into memory.
#[allow(dead_code)]
pub(crate) fn find_sighting_exact_streaming(
    tx: &rusqlite::Transaction<'_>,
    target: &Value,
    page_size: usize,
) -> Result<Vec<String>> {
    let mut matches = Vec::new();
    stream_field_units(
        tx,
        ColdHistoryField::EngramSourceSightings,
        page_size,
        |item_key, encoded| {
            let decoded: Value = serde_json::from_str(encoded)
                .context("failed to decode sighting unit during streaming exact check")?;
            if &decoded == target {
                matches.push(item_key.to_owned());
            }
            Ok(ControlFlow::Continue(()))
        },
    )?;
    Ok(matches)
}

/// Returns the `detail` lines from SQLite `EXPLAIN QUERY PLAN` for one query.
#[cfg(test)]
pub(crate) fn explain_query_plan(
    connection: &rusqlite::Connection,
    sql: &str,
    params: &[&dyn rusqlite::ToSql],
) -> Result<Vec<String>> {
    let explain_sql = format!("EXPLAIN QUERY PLAN {sql}");
    let mut stmt = connection.prepare(&explain_sql)?;
    let rows = stmt.query_map(params, |row| row.get::<_, String>(3))?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .context("failed to collect EXPLAIN QUERY PLAN details")
}
