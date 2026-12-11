// The host's code for Engram. Each child's own header says what it owns;
// the lines below are shortened from those headers.
//
// Children:
// - check: recognised checks: what TermAl can tell about a test command a
//   runtime reported, without the runtime's help.
// - control: the persistent `engram control` child TermAl keeps per
//   session, and what a failed call on it lets the host report.
// - declared_tests: what TermAl does with a test command a repository
//   declares.
// - host_adapter: Engram's host adapter; the ordinary host-private
//   work-session protocol is one of its children.
// - import: the host's reconciliation of an Engram import.
// - mcp_config: Engram's per-session MCP stdio descriptor for local agent
//   runtimes.
// - named_root: the host's side of Engram's named source roots.
// - readiness: Engram readiness and Full Audit.
// - remote_verification: remote verification through Engram.
// - session_obligations: the session obligation ledger.
// - source: the source of an Engram work item as the host deals with it.
// - turn_checks: the checks a turn ran, as the host keeps them for Engram.
// - unadmitted: the host's observation report to Engram, made without
//   admitting the turn and without a grant.
// - verification_record: the sender of Engram's `verification_record`
//   operation for a registered launcher run.
//
// No child is re-exported here. Their items are named by path, as
// engram::<child>::item, or through the imports in main.rs.
//
// New file. Thirteen of the children were folders at the top of src/, each
// named engram_<child>/; mcp_config was the file src/engram_mcp_config.rs.

pub(crate) mod check;
pub(crate) mod control;
pub(crate) mod declared_tests;
pub(crate) mod host_adapter;
pub(crate) mod import;
pub(crate) mod mcp_config;
pub(crate) mod named_root;
pub(crate) mod readiness;
pub(crate) mod remote_verification;
pub(crate) mod session_obligations;
pub(crate) mod source;
pub(crate) mod turn_checks;
pub(crate) mod unadmitted;
pub(crate) mod verification_record;
