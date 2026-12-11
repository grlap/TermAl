// The host's reconciliation of an Engram import: what the host records
// about an import it has to reconcile, and what that record says about
// one dispatch. Two children:
// - reconciliation: the strict, versioned host import-reconciliation
//   journal: its four record variants (an enrolled responsibility owner, a
//   local import fence, a responsibility entry and a responsibility
//   snapshot), their identity and bounds, and the rules for recording one;
// - hold_decision: the pure exact-scope import-hold decision: given the
//   journal's state and one dispatch candidate's exact scope, whether the
//   candidate is held by import reconciliation, admitted, or unknown.
//   Nothing in production calls it yet.
//
// Does not own: the persistence and the activation of the journal, with
// its lazy successor reader floor (src/persist/import_reconciliation.rs);
// any lock, any dispatch or handoff path, any hold installation or
// release; any endpoint, enrollment, challenge or Ready path.
//
// reconciliation was src/engram_import_reconciliation.rs and hold_decision
// src/engram_import_hold_decision.rs.

mod hold_decision;
mod reconciliation;

pub(crate) use self::reconciliation::{
    EngramImportReconciliationJournal, EngramImportReconciliationRecord,
    EngramImportReconciliationState,
};

#[cfg(test)]
pub(crate) use self::{hold_decision::*, reconciliation::*};
