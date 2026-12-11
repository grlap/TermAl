// Read-only reads the host itself performs, and the ownership of its
// read-only capture workers. Each child's own header says what it owns; the
// lines below are shortened from those headers.
//
// Children:
// - bounded_read: the shared finite read-command transport: a host-owned
//   read runs one child process under a read deadline, and what it keeps of
//   the child's output is bounded.
// - bounded_file_read: bounded same-entry file reads and reparse detection
//   for run artifacts and delegation paths.
// - pinned_git_read: pinned, bounded Git reads for source admission,
//   declared runs and ignore queries.
// - capture_lifetime: process-local ownership of read-only capture workers.
// - source_capture: shared ownership and capacity for read-only source
//   capture workers.
//
// No child is re-exported here. Their items are named by path, as
// host_reads::<child>::item, or through the test-build imports in main.rs.
//
// New file. bounded_read was the folder src/bounded_read/; the other four
// were files at the top of src/, each named <child>.rs.

pub(crate) mod bounded_file_read;
pub(crate) mod bounded_read;
pub(crate) mod capture_lifetime;
pub(crate) mod pinned_git_read;
pub(crate) mod source_capture;
