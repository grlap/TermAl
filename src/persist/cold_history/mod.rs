// Cold-history SQLite derived index, shared membership extractors, and bounded
// resident storage/off-lock-reader layer for the five cold-history fields:
// `testRunRegistrations`, `testRunObservations`, `testRunCompacted`,
// `engramWorkNamingHistory`, and `engramSourceSightings`.
//
// `state_metadata_units` remains the single durable source of truth. In Phase 1,
// production refresh eviction stays disabled behind existing accessors.

pub(crate) mod extract;
pub(crate) mod resident;
pub(crate) mod sqlite_index;
