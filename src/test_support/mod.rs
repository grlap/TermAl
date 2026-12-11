// Support code compiled only into the test binary; main.rs declares this
// module under cfg(test).
//
// Children:
// - temp_paths: the temporary directory the tests work under, the length
//   budget of a directory that holds Git fixtures on Windows, the sweep of
//   stale unmarked fixtures, and removing a test's directories.
// - temp_root: a test's temporary root, created and cleaned up so that its
//   lifetime follows the last state or runtime handle that can keep files
//   in it open.
// - panic_journal: the panic hook that records the test binary's panics in
//   the journal file the test launcher names, when it names one. Its header
//   names the targets it runs on; a failed write is ignored.
//
// No child is re-exported here. The items of temp_paths and temp_root are
// named by path, as test_support::<child>::item, or through the glob imports
// in main.rs. Nothing names panic_journal: it is entered through a load-time
// initializer, not by a call.
//
// New file. The three children were files at the top of src/:
// test_temp_paths.rs, test_temp_root.rs and test_panic_journal.rs.

pub(crate) mod panic_journal;
pub(crate) mod temp_paths;
pub(crate) mod temp_root;
