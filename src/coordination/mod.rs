// Coordination between root sessions: the board, the `termal sessions` and
// `termal mailbox` command line, the protocol text agents are taught, and
// the schema of coordination.sqlite.
//
// - board: the repository-scoped coordination board store; its tests are
//   in board/tests.rs
// - board_routes: the board's HTTP surface
// - causal_completion_ready: exact original-key reads for completion-ready
//   scheduling
// - cli: the coordination command line; its tests are in cli/tests.rs
// - instructions: the shared host coordination teaching
// - persist: the current coordination.sqlite schema, with its children
//   persist/test_request_custody.rs, persist/remote_verification.rs and
//   persist/causal_pending.rs and its tests in persist/schema_work_tests.rs
//
// The six are named by path, as coordination::<child>::item; this module
// re-exports nothing.
//
// The children were files in src/, named coordination_<child>.rs, and
// board_routes was src/board_routes.rs. The children of persist were
// src/coordination_<name>.rs, and the three test files were
// src/coordination_board_tests.rs, src/coordination_cli_tests.rs and
// src/coordination_schema_work_tests.rs.

pub(crate) mod board;
pub(crate) mod board_routes;
pub(crate) mod causal_completion_ready;
pub(crate) mod cli;
pub(crate) mod instructions;
pub(crate) mod persist;
