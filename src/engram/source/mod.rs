// The source of an Engram work item as the host deals with it: the
// producer's complete source_id with the command and the program that
// supply it, the worktree an agent names as a work's source root, the
// observations of a source that the host sends to Engram, and the capture
// of a source basis. The ten children share a name; their
// responsibilities are the four groups below.
//
// The source identity:
// - id: the producer's complete source_id value, its closed wire
//   admission, and the presentation of the differences between two of
//   them;
// - command: the adapter of the producer-owned `engram source --root ABS
//   --json` contract: the limits and the phase plan of one source call,
//   the envelope with its status, refusal, entry and observation, its
//   bounded admission, and the command's arguments;
// - owner: the configured program that supplies the source_id for a
//   requested root: its pin and the metadata form of that pin, its run,
//   the observation and the source_id taken from it, the session's owner
//   authority, the refusals of a project with no such program, and the
//   route that serves a session's source owner.
//
// The named source root:
// - roots: the worktree an agent names for a claimed work, one at a
//   time, and may rename or clear: the persisted entries and their
//   limit, the validation of a path, the lookup by claim and by work,
//   the rules that end an entry, the request behind
//   termal_name_source_root, which names, renames or clears, and its
//   budget, the host lines and notices about roots and about checks that
//   get no credit, the root a turn was admitted with, and the root and
//   the claim an acceptance evaluation was requested on, with the
//   refusals of their change; with a child of its own,
//   named_root_selection: the runtime-only selection of an acknowledged
//   name for the next turn and the settlement of the named predecessor.
//
// The source observations:
// - observation_protocol: the typed observation policy and its read, the
//   immutable facts of a request (the root basis, the interval, the
//   measured baseline and sighting, the observed change and outcome, the
//   occurrence and its causality), the validation of a measured
//   sighting, and the accounted receipt of the producer;
// - observation_removal: the custody of an ordinary observation at the
//   deletion of its session: the set of sessions a deletion covers, the
//   duty that blocks it, the retention of a session whose reporting has
//   not finished, with its notices, and the deferral, the preparation
//   and the durable confirmation of the delete;
// - sightings: the passive metadata of an original source sighting, kept
//   as its complete JSON.
//
// The capture of a source basis:
// - observation_capture: the basis of an ordinary observation, taken from
//   the configured source owner for a session and a place within a
//   budget, with its refusal, and the checks of a basis: that a new one
//   carries the owner's complete source_id and no revision text, that a
//   receipt read back carries that or, with no source_id, the legacy
//   revision text, that two have one format, and that a baseline and a
//   basis name one source;
// - naming_capture: the basis of a named root at its naming and at its
//   sealing, taken from the configured source owner within a budget or
//   until a deadline, for a root whose path and repository are still the
//   ones named;
// - turn_capture: the limit on the threads of one host that take source
//   bases at once, and the result type of the capture that tests install.
//
// Does not own: when a basis is taken (src/engram/turn_checks/lifecycle.rs,
// src/engram/unadmitted/closing.rs, src/acceptance/evaluation_api.rs), the
// binding of a named root to Engram (src/engram/named_root/), the report
// of a turn (src/engram/unadmitted/), the held-claims read
// (src/engram/host_adapter/held_claims.rs), or the MCP tool definition
// (src/delegation_mcp/source_root.rs).
//
// The first seven children were files in src/, named engram_source_*.rs.
// named_root_selection was src/engram_named_root_selection.rs.
// observation_capture was src/engram_observation_source.rs, naming_capture
// src/engram_naming_source.rs and turn_capture
// src/engram_turn_observations.rs.

mod command;
mod id;
mod naming_capture;
mod observation_capture;
mod observation_protocol;
mod observation_removal;
mod owner;
mod roots;
mod sightings;
mod turn_capture;

pub(crate) use self::command::{
    ENGRAM_SOURCE_COMMAND_BUDGET, ENGRAM_SOURCE_JSON_LIMIT, ENGRAM_SOURCE_METADATA_BUDGET,
    ENGRAM_SOURCE_PROCESS_BUDGET, EngramSourcePhasePlan, EngramSourceStatus,
    engram_source_before_deadline, engram_source_now,
};
pub(crate) use self::id::{
    EngramSourceId, EngramSourceIdDifference, engram_source_id_change_detail,
    engram_source_id_differences, engram_source_id_oid,
};
pub(crate) use self::observation_capture::{
    EngramObservationSourceRefusal, engram_observation_identity_valid,
    engram_observation_same_source, engram_observation_source_formats_match,
};
pub(crate) use self::observation_protocol::{
    EngramInterTurnObservation, EngramInterTurnOccurrence, EngramMeasuredBaseline,
    EngramMeasuredSighting, EngramObservationAccounting, EngramObservationCausality,
    EngramObservationInterval, EngramObservationPolicyBasis, EngramObservationRootBasis,
    EngramObservedSourceChange, EngramObservedTurnOutcome, EngramSourceObservationReceipt,
    engram_observation_object_id, read_engram_observation_policy,
    validate_engram_measured_source_sighting,
};
pub(crate) use self::observation_removal::{
    SOURCE_OBSERVATION_ACTIVE_DELETE_RETAINED, SOURCE_OBSERVATION_DELETE_RETAINED,
    retain_source_observation_removal_locked, runtime_observation_has_removal_duty,
    runtime_observation_terminal_removal_notice, source_observation_removal_blocker,
    source_observation_removal_content, source_observation_removal_set,
    source_observation_terminal_removal_notice,
};
pub(crate) use self::owner::{
    EngramSourceOwnerAuthority, EngramSourceOwnerPin, SourceOwnerMetadataWire,
    engram_source_binary, engram_source_id_until, engram_source_observation_with,
    engram_source_owner_authority_locked, engram_source_owner_observe_with,
    engram_source_owner_registration_refusal, engram_source_owner_run, get_session_source_owner,
    test_run_request_source_owner,
};
pub(crate) use self::roots::{
    ACCEPTANCE_EVALUATION_AUTHORITY_IN_FLIGHT, ACCEPTANCE_EVALUATION_IN_FLIGHT_RETRIES,
    AcceptanceEvaluationSourceClaim, AcceptanceEvaluationSourceRoot,
    ENGRAM_ADOPTED_PREDECESSOR_REASON, ENGRAM_NAMED_ROOT_SIGHTING_PRECONDITION,
    ENGRAM_SOURCE_ROOT_NAMING_BUDGET, ENGRAM_WORK_SOURCE_ROOT_LIMIT, EngramBasisPlace,
    EngramControlSourceRootCard, EngramOpeningPrompt, EngramPendingNamingSelection,
    EngramRemedyFacts, EngramSourceRootEvaluationNotice, EngramSourceRootNotice,
    EngramSourceRootNoticeKind, EngramSourceRootResponse, EngramTurnSourceRoot,
    EngramUnconfirmedReason, EngramWorkSourceRoot, acceptance_evaluation_claim_named_since,
    acceptance_evaluation_in_flight_context_locked, acceptance_evaluation_naming_refusal,
    acceptance_evaluation_other_claim_named_since, acceptance_evaluation_root_change_locked,
    acceptance_evaluation_submission_root_refusal_locked,
    acceptance_evaluation_token_in_flight_context_locked,
    acknowledge_engram_source_root_notices_locked, apply_engram_named_root_selection_locked,
    engram_end_orphaned_work_source_roots, engram_evaluation_source_root,
    engram_named_predecessor_status, engram_named_root_selection_applicable_locked,
    engram_named_selection_capture_pending, engram_source_root_common_dir,
    engram_source_root_display, engram_source_root_evaluation_notice_locked,
    engram_source_root_unconfirmed_line, engram_source_root_unconfirmed_line_direct,
    engram_source_root_withheld_line, engram_source_root_withheld_line_direct,
    engram_turn_capture_pending, engram_work_source_root_for_claim,
    engram_work_source_root_for_work, finish_engram_named_root_selection_locked,
    name_engram_source_root, refresh_engram_source_root_notices_locked,
    refresh_engram_source_root_prompt_locked, settle_engram_named_predecessor_locked,
};
pub(crate) use self::sightings::EngramSourceSightingOwner;
pub(crate) use self::turn_capture::ENGRAM_TURN_BASIS_CAPTURE_LIMIT;

#[cfg(test)]
pub(crate) use self::{
    command::*, id::*, observation_protocol::*, observation_removal::*, owner::*, roots::*,
    turn_capture::*,
};
