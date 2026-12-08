// The host's side of Engram's named source roots: the worktree a session
// names for a claim, as the host records, retains, retires and releases
// it. Nothing here validates the path an agent names or takes its naming
// request (engram_source_roots.rs, with engram_named_root_selection.rs).
//
// One child per responsibility:
// - binding: the host-private named-root protocol: durable transition
//   intents, wire receipts, lifecycle reconciliation and capture
//   provenance;
// - journal: retention, compaction and the bounded host-memory counts of
//   the named-root journal;
// - reclamation: acknowledged host-side retirement of exact retained
//   roots; its own child is the candidate plan of the scheduler and of
//   recovery (snapshot);
// - release: what an operator sees of the global named-root table, and
//   the one audited release of a single retained root;
// - capacity: the rules that keep the global table from filling with
//   roots nobody can use;
// - test_transport: test-only work-service model for scripted host
//   tests.
//
// Does not own: the canonical authority (engram_root_authority.rs), the
// pinning of a test run's registration to a named binding
// (src/test_run/named_root.rs), or the tool an agent calls to release a
// root (src/delegation_mcp/named_root_release.rs).
//
// The children were files in src/, named engram_named_root_*.rs;
// reclamation's child was engram_root_reclamation_snapshot.rs.

mod binding;
mod capacity;
mod journal;
mod reclamation;
mod release;
#[cfg(test)]
mod test_transport;

pub(crate) use self::binding::{
    EngramAcknowledgedRootBinding, EngramNamedRootEndReason, EngramNamedRootEvent,
    EngramNamedRootJournal, EngramNamedRootKind, EngramNamedRootReadPosition,
    EngramNamedRootReadResponse, EngramNamedRootReceipt, EngramNamedRootState, EngramRootCapture,
    EngramRootIntentAssociation, EngramRootReadFence, EngramRootReconciliation,
    EngramRootRetirement, EngramSourceRootState, EngramWorkNamingBound, EngramWorkNamingChange,
    EngramWorkNamingHistory, EngramWorkNamingToken, engram_named_at_matches,
    engram_queue_root_cleanup, engram_record_naming_history, engram_root_capture_explained_locked,
    engram_root_capture_locked, engram_root_event_matches_state, engram_root_journal,
    engram_root_retirement_for_state, engram_turn_root_capture_explained_locked,
    engram_turn_root_capture_locked, engram_work_authority_transition_in_flight,
    engram_work_naming_change,
};
pub(crate) use self::capacity::{
    ENGRAM_NAMED_ROOT_RELEASE_AUTHORITY_BUDGET, ENGRAM_NAMED_ROOT_RELEASE_FLIGHT_WAIT,
    engram_named_root_read_refusal_closes_claim, engram_named_root_record_refused_claim_locked,
    engram_named_root_session_present, engram_root_claim_retirement_reason,
    release_own_engram_named_root_route,
};
pub(crate) use self::journal::{engram_compact_root_journal, get_engram_root_journal_diagnostics};
pub(crate) use self::reclamation::{
    ENGRAM_ROOT_RECLAMATION_INTERVAL, EngramReclamationSession, EngramRootReaderSnapshot,
    EngramRootReclamationRoute, EngramRootReclamationSchedule,
    acknowledge_engram_root_retirements_locked, engram_completed_own_root_clear_locked,
    engram_named_root_capacity, engram_named_root_current_binding, engram_named_root_current_owner,
    engram_publish_root_retirements_locked, engram_retire_exact_root_locked,
    engram_root_pass_attempt_text, engram_root_reclamation_emit,
    engram_root_reclamation_route_current, engram_root_retirement_reason,
};
pub(crate) use self::release::{
    ENGRAM_NAMED_ROOT_RELEASE_HOLDER_VERIFY_BUDGET, ENGRAM_NAMED_ROOT_RELEASE_PERSIST_BUDGET,
    EngramNamedRootReleaseAudit, EngramNamedRootReleasePhase, EngramNamedRootReleaseRoute,
    engram_named_root_association, engram_named_root_claim_holder,
    engram_named_root_own_session_authorized, engram_named_root_reclamation_text,
    engram_named_root_release_audit_recorded, engram_named_root_release_in_metadata,
    engram_named_root_release_selection_cleared, list_engram_named_roots,
    mark_stale_other_claim_holders_unheld_locked, release_engram_named_root,
};

#[cfg(test)]
pub(crate) use self::test_transport::*;
#[cfg(test)]
pub(crate) use self::{binding::*, capacity::*, journal::*, reclamation::*, release::*};
