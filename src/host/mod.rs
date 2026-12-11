// Services of the host process itself: how it launches commands, records
// its own lifecycle, writes its console log and measures the machine it
// runs on.
//
// - command: the `Command` every host launch is built with; on Windows it
//   serializes the inheritable-handle window. Its child
//   command/telemetry.rs is compiled only in Windows test builds
// - lifecycle: the host lifecycle journal and its diagnostics route
// - log: the host console's stderr lines, which the crate-level `eprintln!`
//   in main.rs routes here
// - utilization: the bounded utilization snapshot and its freshness cache,
//   with its children utilization/native.rs and utilization/runtime.rs
//
// The four are named by path, as host::<child>::item; this module
// re-exports nothing.
//
// The children were files in src/, named host_<child>.rs.
// command/telemetry.rs was src/host_command_telemetry.rs, and the children
// of utilization were in src/host_utilization/.

pub(crate) mod command;
pub(crate) mod lifecycle;
pub(crate) mod log;
pub(crate) mod utilization;
