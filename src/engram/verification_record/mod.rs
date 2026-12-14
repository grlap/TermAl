// The TermAl sender of Engram's `verification_record` operation for a
// registered, bound, ordinary committed-input launcher run (`"input":
// "commit"` in its request; src/test_run/named_root.rs).
//
// Owns: which registered runs emit (bound to a named root's claim, request
// input "commit", terminal results, a coherent committed-input record with a
// post-run classification); the record body built once from the run's own
// files (registration, input, run, one check per stage with its check
// fingerprint over the stage's actual argv, post-run classification), frozen
// in a file beside the run and resent byte for byte under the idempotency key
// "termal-run:<run id>"; the route: the initiating session's ordinary
// work-session connection, with its exact store identity and child generation;
// the refusal to send while that connection's work-session answer does not list
// `verification_record_v1` (src/engram/host_adapter/capabilities.rs), kept as a typed
// pending reason beside the run; which Engram refusals are definite (the
// record is rejected) and which are deferred (the same frozen body is sent
// again under the same key); the reading and checking of Engram's receipt,
// held once valid on the run's registration in state
// (`TestRunVerificationAck`, which the state file beside the run only
// mirrors) and never sent for again; handing its
// records to the shared association settlement
// (`settle_test_run_producer_records_locked` in src/test_run/evidence.rs) as
// its second source, and marking the record settled only once they reached
// the run's own launch observation and that write is read back durable; and
// the frozen body checked on every read-back against the record rebuilt from
// the host's registration and the run's files, and a held receipt against
// that body, before either is sent or settled from; and the tick's own budget
// (`ENGRAM_VERIFICATION_RECORD_TICK_BUDGET`) and round-robin cursor
// (`EngramVerificationRecordCursor`), with its in-memory per-run backoff;
// and, in the child tick_thread, the thread that drives the tick until the
// host shuts down.
//
// Also owns, in the child unclassified: the final local disposition of a
// completed registered run with a stage that has no recognized check: the
// refusal held on the run's registration in place of a receipt
// (`TestRunVerificationAck::LocalUnclassified`), written only while no body
// is frozen beside the run and the run still prepares to the same
// unclassified stages, and its presentation: the mirror in the state file
// beside the run and the one line queued for the run's owning session, each
// retried by the cursor until done. It sends nothing and grants no credit.
//
// Does not own: registration, binding or the named root
// (src/test_run/registration.rs, src/test_run/named_root.rs); the launcher's
// committed-input classification (src/test_run/committed_input.rs,
// scripts/test-launcher.mjs); command recognition and the check fingerprint
// (src/engram/check/recognition.rs via `EngramHost::check_fingerprint`); the
// control transport (the trait and the adapter in
// src/engram/host_adapter/work_session.rs, the process transport in
// src/engram/control/transport.rs) and its capability reading
// (src/engram/host_adapter/capabilities.rs); the call that starts the tick thread in the
// post-listen boot (src/state/app_boot.rs); any credit, acceptance or tracker
// decision, which stay Engram's.

// This file is the module's parent: it declares the child modules, one per
// area, split from the former single engram_verification_record.rs, and
// re-exports what the rest of termal names. unclassified was
// src/engram_verification_unclassified.rs; only cursor and tick take a name
// from it, so the parent re-exports none of its names by name. tick_thread
// was src/engram_retry_schedule.rs; it holds one method of AppState and a
// private constant, so the parent re-exports nothing of it.

mod binding_retry;
mod body;
mod build;
mod classify;
mod complete;
mod cursor;
mod files;
mod look;
mod prepare;
mod progress;
mod receipt;
mod send;
mod settle;
mod tick;
mod tick_thread;
mod unclassified;
mod view;

// What the rest of termal uses from the child modules.
pub(crate) use self::body::{
    EngramVerificationRecordBody, EngramVerificationRecordCheck, EngramVerificationRecordCheckKind,
    EngramVerificationRecordCheckOutcome, EngramVerificationRecordInput,
    EngramVerificationRecordMode, EngramVerificationRecordReceipt, EngramVerificationRecordRoot,
    EngramVerificationRecordRootState, EngramVerificationRecordRunOutcome,
    EngramVerificationRecordVerification,
};
pub(crate) use self::build::{
    engram_verification_record_body, engram_verification_record_build_body,
    engram_verification_record_declared_check, engram_verification_record_parse,
    engram_verification_record_results_are_terminal,
};
pub(crate) use self::classify::{
    engram_verification_record_check_kind, engram_verification_record_planned_argv,
    engram_verification_record_registration_unclassified_stages,
    engram_verification_record_unclassified_stages,
};
pub(crate) use self::files::{
    ENGRAM_VERIFICATION_RECORD_BODY_FILE, engram_verification_record_frozen,
    engram_verification_record_is_host_body, engram_verification_record_progress,
    engram_verification_record_write,
};
pub(crate) use self::look::EngramVerificationRecordLook;
pub(crate) use self::prepare::engram_verification_record_registration_bound;
pub(crate) use self::progress::{
    EngramVerificationRecordPending, EngramVerificationRecordProgress, TestRunVerificationAck,
    engram_verification_record_body_digest, engram_verification_record_digest_answers,
};
pub(crate) use self::receipt::{
    engram_verification_record_producer_refusal, engram_verification_record_receipt_check,
};
pub(crate) use self::send::engram_verification_rejected_by_producer;
pub(crate) use self::settle::{
    engram_verification_record_row_matches, engram_verification_record_unassociable_locked,
};
pub(crate) use self::tick::{
    ENGRAM_VERIFICATION_RUN_DIRECTORY_MISSING, engram_verification_record_tick_eligible,
};
pub(crate) use self::view::{
    TestRunVerificationRecordView, test_run_verification_read,
    test_run_verification_record_for_detail, verification_binding_retry_detail,
};

// The test tree reaches the children's items through the crate root.
#[cfg(test)]
pub(crate) use self::complete::{MirrorRunDirPresence, classify_mirror_run_dir};
#[cfg(test)]
pub(crate) use self::tick::{
    ENGRAM_VERIFICATION_RECORD_TICK_BUDGET, engram_verification_tick_counters,
    reset_engram_verification_tick_counters,
};
#[cfg(test)]
pub(crate) use self::{
    body::*, build::*, classify::*, cursor::*, files::*, prepare::*, progress::*, receipt::*,
    send::*, unclassified::*,
};
