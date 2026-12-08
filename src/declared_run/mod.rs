// Observation of declared test runs.
//
// One child per responsibility, as each file's own header states it:
// - source: the native S0 preimages of source, declaration and artifact, and
//   the source endpoints; it uses the pinned producer-owned source_id;
// - observer: pre-prompt native reservations, the provider's start and END
//   wiring, endpoint comparison and the immutable terminal handoff to
//   registration;
// - task_end: the ordinary declared task END, which reuses the original
//   observation's start binding and the existing artifact reader.
//
// The three are private. This module re-exports by name what production
// code in the rest of termal takes from them and, under cfg(test), source
// and observer whole.
//
// Does not own: full source identity (Engram's pinned source adapter) or
// artifact verdicts (the existing readers).
//
// The children were files in src/, named declared_run_*.rs; observer
// declared task_end as its own child through a #[path] attribute.

mod observer;
mod source;
mod task_end;

pub(crate) use self::observer::{
    DeclaredRunExecution, DeclaredRunReservation, DeclaredRunTerminal, DeclaredRunTurn,
    declared_run_opening_notice, declared_run_result_state,
};

#[cfg(test)]
pub(crate) use self::{observer::*, source::*};
