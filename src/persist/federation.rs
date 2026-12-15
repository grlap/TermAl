// Owns stable host metadata and validation of the domain's persisted projection.
// Does not own a writer, credentials, transport, or session execution. New
// persistence module used by persist/mod.rs and the ordinary state writer.

use crate::engram::host_adapter::sha256_hex;
use crate::federation::registry::{
    FederationHostIdentity, FederationQuarantineReason, federation_next_generation,
};
use crate::persist::PersistedState;
#[cfg(test)]
use crate::persist::record_test_metadata_write_stat;
use crate::persist::restore_federation_reference_publications;
use crate::persist::{
    PersistFederationCache, PersistFenceMetadataVersion, PersistMetadataUnits,
    PersistMetadataWriteCache, create_local_state_directory, ensure_sqlite_state_schema_for_path,
    lock_sqlite_state_writer, metadata_value_to_units, open_sqlite_state_connection_unconfigured,
    read_persisted_metadata_json, reject_existing_sqlite_state_path_redirection,
    sqlite_state_write_lock, verify_persist_commit_integrity, write_metadata_units,
};
use crate::persist::{
    federation_meta_version, federation_persist_image, normalize_federation_persist_image,
    read_federation_persist_image, verify_federation_image_marker,
};
use crate::state::{StateInner, normalize_local_user_facing_path};
use anyhow::{Context, Result, anyhow};
use serde_json::Value;
use std::fs;
use std::path::Path as FsPath;
use uuid::Uuid;

pub(crate) fn read_federation_host_identity(
    connection: &rusqlite::Connection,
) -> Result<FederationHostIdentity> {
    let read = |key: &str| -> Result<String> {
        connection
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
                row.get(0)
            })
            .with_context(|| format!("missing federation metadata `{key}`"))
    };
    let identity = FederationHostIdentity {
        host_id: read("federation_host_id")?,
        host_generation: read("federation_host_generation")?
            .parse()
            .context("invalid federation host generation")?,
    };
    identity
        .validate()
        .map_err(|_| anyhow!("invalid persisted federation host identity"))?;
    Ok(identity)
}

pub(crate) fn validate_optional_federation_host_identity(
    connection: &rusqlite::Connection,
) -> Result<()> {
    let count: u64 = connection.query_row(
        "SELECT count(*) FROM meta WHERE key IN ('federation_host_id', 'federation_host_generation')",
        [], |row| row.get(0),
    )?;
    if count != 0 {
        read_federation_host_identity(connection)?;
    }
    Ok(())
}

/// Called within the schema transaction. A partial identity is corruption,
/// never a reason to mint a replacement identity for an existing installation.
pub(crate) fn seed_federation_host_identity(connection: &rusqlite::Connection) -> Result<()> {
    let count: u64 = connection.query_row(
        "SELECT count(*) FROM meta WHERE key IN ('federation_host_id', 'federation_host_generation')",
        [], |row| row.get(0),
    )?;
    if count == 0 {
        connection.execute(
            "INSERT INTO meta(key,value) VALUES('federation_host_id',?1)",
            [Uuid::new_v4().to_string()],
        )?;
        connection.execute(
            "INSERT INTO meta(key,value) VALUES('federation_host_generation','1')",
            [],
        )?;
    }
    read_federation_host_identity(connection)?;
    Ok(())
}

pub(crate) fn ensure_federation_host_identity(connection: &rusqlite::Connection) -> Result<()> {
    let transaction =
        rusqlite::Transaction::new_unchecked(connection, rusqlite::TransactionBehavior::Immediate)?;
    seed_federation_host_identity(&transaction)?;
    transaction.commit()?;
    Ok(())
}

/// Warm-cache verification context for `write_federation_host_generation_with_cache`.
/// Both cache routes fail closed whenever `data_version`, `schema_version`,
/// `total_changes()`, or `metadata_units_generation` differs from the last
/// verified commit on this SQLite connection.
pub(crate) struct FederationWriteCacheContext<'a> {
    pub(crate) metadata_units: Option<(&'a PersistMetadataWriteCache, &'a PersistMetadataUnits)>,
    pub(crate) federation: Option<&'a PersistFederationCache>,
    pub(crate) tx_metadata_generation: u64,
    pub(crate) tx_version: &'a PersistFenceMetadataVersion,
}

fn metadata_field_units_match(
    next: &PersistMetadataUnits,
    cached: &PersistMetadataUnits,
    field: &str,
) -> bool {
    let mut next_iter = next
        .range((field.to_owned(), String::new())..)
        .take_while(|((name, _), _)| name == field);
    let mut cached_iter = cached
        .range((field.to_owned(), String::new())..)
        .take_while(|((name, _), _)| name == field);
    let Some(first_next) = next_iter.next() else {
        return false;
    };
    let Some(first_cached) = cached_iter.next() else {
        return false;
    };
    if first_next != first_cached || !first_next.0.1.is_empty() {
        return false;
    }
    next_iter.eq(cached_iter)
}

/// Fast-paths `write_federation_host_generation` when this connection's warm
/// cache matches the current committed generation and neither federation nor
/// preferences federation state changed. Returns `Ok(true)` on a cache hit
/// (skipping `state_metadata_units` readback, JSON normalization, SHA-256, and
/// redundant `meta` DML) and `Ok(false)` after running the full check.
pub(crate) fn write_federation_host_generation_with_cache(
    transaction: &rusqlite::Transaction<'_>,
    metadata: &PersistedState,
    cache: FederationWriteCacheContext<'_>,
) -> Result<bool> {
    let has_complete_fields = !metadata.metadata_collection_is_omitted("federation")
        && !metadata.metadata_collection_is_omitted("preferences");
    let units_cache_hit = has_complete_fields
        && cache
            .metadata_units
            .is_some_and(|(unit_cache, next_units)| match unit_cache {
                PersistMetadataWriteCache::Current(cached) => {
                    cached.generation == cache.tx_metadata_generation
                        && cached.fence_metadata_version.as_ref() == Some(cache.tx_version)
                        && metadata_field_units_match(next_units, &cached.units, "federation")
                        && metadata_field_units_match(next_units, &cached.units, "preferences")
                }
                PersistMetadataWriteCache::Revalidate(_) => false,
            });
    let federation_cache_hit = units_cache_hit
        || (has_complete_fields
            && cache.federation.is_some_and(|cached| {
                cached.data_version == cache.tx_version.data_version
                    && cached.schema_version == cache.tx_version.schema_version
                    && cached.total_changes == cache.tx_version.total_changes
                    && cached.metadata_generation == cache.tx_metadata_generation
                    && cached.federation == metadata.federation
                    && cached.preferences_federation == metadata.preferences.federation
            }));
    if federation_cache_hit {
        #[cfg(test)]
        record_test_metadata_write_stat(|stats| stats.federation_cache_hits += 1);
        return Ok(true);
    }
    #[cfg(test)]
    record_test_metadata_write_stat(|stats| stats.federation_full_checks += 1);
    write_federation_host_generation(transaction, metadata)?;
    Ok(false)
}

/// The epoch and the domain mutation commit in the SAME existing state writer
/// transaction. A stale snapshot cannot lower the epoch or change host_id.
pub(crate) fn write_federation_host_generation(
    transaction: &rusqlite::Transaction<'_>,
    metadata: &PersistedState,
) -> Result<()> {
    let version = federation_meta_version(transaction)?;
    if version > metadata.federation.version {
        return Err(anyhow!("stale federation content in state write"));
    }
    let image = (version > 0 || metadata.federation.version > 0)
        .then(|| federation_persist_image(metadata));
    if version > 0 {
        let raw = read_federation_persist_image(transaction)?
            .ok_or_else(|| anyhow!("missing committed federation image"))?;
        verify_federation_image_marker(transaction, &raw)?;
        if version == metadata.federation.version
            && normalize_federation_persist_image(&raw)? != *image.as_ref().expect("version > 0")
        {
            return Err(anyhow!("stale federation content in state write"));
        }
    }
    let Some(expected) = metadata.federation.local.as_ref() else {
        return Ok(());
    };
    let stored = read_federation_host_identity(transaction)?;
    if stored.host_id != expected.host_id || stored.host_generation > expected.host_generation {
        return Err(anyhow!("stale federation identity in state write"));
    }
    expected
        .validate()
        .map_err(|_| anyhow!("invalid federation identity in state write"))?;
    transaction.execute(
        "UPDATE meta SET value=?1 WHERE key='federation_host_generation'",
        [expected.host_generation.to_string()],
    )?;
    if metadata.federation.version > 0 {
        let digest = sha256_hex(&serde_json::to_vec(
            image.as_ref().expect("metadata.federation.version > 0"),
        )?);
        for (key, value) in [
            (
                "federation_state_version",
                metadata.federation.version.to_string(),
            ),
            ("federation_image_digest", digest),
        ] {
            transaction.execute("INSERT INTO meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                rusqlite::params![key, value])?;
        }
    }
    Ok(())
}

pub(crate) fn bind_loaded_federation(
    inner: &mut StateInner,
    connection: &rusqlite::Connection,
    path: &FsPath,
) -> Result<()> {
    let local = read_federation_host_identity(connection)?;
    if let Some(saved) = &inner.federation.local {
        if saved != &local {
            return Err(anyhow!("federation metadata identity mismatch"));
        }
    } else if inner.federation.version != 0
        || !inner.federation.peers.is_empty()
        || !inner.federation.placements.is_empty()
    {
        return Err(anyhow!("federation state has no host identity"));
    }
    inner.federation.local = Some(local.clone());
    let stored_version = federation_meta_version(connection)?;
    if inner.federation.version > 0 || stored_version > 0 {
        let raw = read_federation_persist_image(connection)?
            .ok_or_else(|| anyhow!("missing committed federation image"))?;
        verify_federation_image_marker(connection, &raw)?;
        if stored_version != inner.federation.version {
            return Err(anyhow!("federation committed content marker mismatch"));
        }
    }
    let binding = normalize_local_user_facing_path(&fs::canonicalize(path)?.to_string_lossy());
    if inner.federation.store_binding.is_empty() {
        if !inner.federation.peers.is_empty() || !inner.federation.placements.is_empty() {
            return Err(anyhow!("enrolled federation state has no store binding"));
        }
        inner.federation.store_binding = binding;
    } else {
        inner.federation_continuity_lost = inner.federation.store_binding != binding;
    }
    inner
        .preferences
        .federation
        .validate(&local)
        .map_err(|_| anyhow!("invalid persisted federation configuration"))?;
    inner.federation.validate()?;
    restore_federation_reference_publications(inner, connection)?;
    if inner.federation_continuity_lost && inner.federation.admission_quarantine.is_none() {
        persist_detected_federation_quarantine(inner, connection, path)?;
    }
    inner.set_federation_durable(true, "boot_loaded");
    Ok(())
}

/// Boot reuses its validated connection and the existing writer admission.
/// Persist the loss before publishing any state, even if the store is later
/// moved back to its original pathname. Preserve unrelated metadata fields.
fn persist_detected_federation_quarantine(
    inner: &mut StateInner,
    connection: &rusqlite::Connection,
    path: &FsPath,
) -> Result<()> {
    reject_existing_sqlite_state_path_redirection(path)?;
    let writer = sqlite_state_write_lock(path);
    let guard = lock_sqlite_state_writer(&writer);
    let transaction =
        rusqlite::Transaction::new_unchecked(connection, rusqlite::TransactionBehavior::Immediate)?;
    let encoded = read_persisted_metadata_json(&transaction)?
        .ok_or_else(|| anyhow!("missing committed metadata during quarantine"))?;
    let mut raw: Value = serde_json::from_str(&encoded)?;
    let mut current: PersistedState = serde_json::from_value(raw.clone())?;
    if federation_persist_image(&current)
        != federation_persist_image(&PersistedState::metadata_from_inner(inner))
    {
        return Err(anyhow!("federation changed during continuity quarantine"));
    }
    let mut quarantined = inner.federation.clone();
    quarantined.admission_quarantine = Some(FederationQuarantineReason::StoreBindingChanged);
    quarantined.version = federation_next_generation(quarantined.version)
        .map_err(|_| anyhow!("federation generation exhausted during quarantine"))?;
    current.federation = quarantined.clone();
    raw["federation"] = serde_json::to_value(&quarantined)?;
    raw["preferences"]["federation"] = serde_json::to_value(&current.preferences.federation)?;
    write_federation_host_generation(&transaction, &current)?;
    let committed_metadata = write_metadata_units(
        &transaction,
        metadata_value_to_units(raw)?,
        None,
        &[],
        None,
        false,
    )?;
    transaction.commit()?;
    drop(guard);
    verify_persist_commit_integrity(path)?;
    inner.metadata_predecessor.store(
        committed_metadata.generation,
        std::sync::atomic::Ordering::Release,
    );
    inner.federation = quarantined;
    Ok(())
}

pub(crate) fn prepare_federation_boot(
    inner: &mut StateInner,
    path: &FsPath,
    connection: &mut Option<rusqlite::Connection>,
) -> Result<()> {
    if connection.is_none() {
        if let Some(parent) = path.parent() {
            create_local_state_directory(parent)?;
        }
        let fresh = open_sqlite_state_connection_unconfigured(path)?;
        ensure_sqlite_state_schema_for_path(&fresh, path)?;
        *connection = Some(fresh);
    }
    bind_loaded_federation(
        inner,
        connection.as_ref().expect("boot connection prepared"),
        path,
    )
}
