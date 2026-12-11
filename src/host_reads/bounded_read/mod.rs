// The shared finite read-command transport: a host-owned read runs one child
// process under a read deadline, and what it keeps of the child's output is
// bounded.
//
// One child per responsibility:
// - process: the child, the bounded observation of its pipes, and the entry
//   points a caller runs a read through; it drives the cleanup of what a
//   read launched;
// - cleanup: the read worker's group-signal, reap and probe boundary on
//   unix; the worker stays the sole waiter;
// - retained: bounded diagnostic retention of child handles whose end is
//   unresolved.
//
// The three are private. This module re-exports by name what production
// code in the rest of termal takes from them and, under cfg(test), the
// three whole.
//
// Does not own: caller authority, command construction or response parsing
// (its callers do), terminal commands, or any Windows Job Object mechanism:
// process drives the ones of other modules and implements none.
//
// The children were files in src/, named bounded_read_*.rs.

mod cleanup;
mod process;
mod retained;

#[cfg(not(windows))]
pub(crate) use self::process::bounded_read_command;
pub(crate) use self::process::{
    BoundedReadCommand, run_bounded_read_command, run_bounded_read_input,
    run_engram_bounded_read_command, run_engram_bounded_read_command_with_stderr_limit,
};

#[cfg(test)]
pub(crate) use self::{cleanup::*, process::*, retained::*};
