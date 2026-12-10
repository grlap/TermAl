// Declared test commands (docs/features/declared-test-commands.md): what
// TermAl does with a test command a repository declares, one child per
// part:
// - commands: the repository's `termal-tests.toml`, the reading of a
//   declared command line, the exact match that makes a command a declared
//   test check at its start, and the binding a check keeps from it;
// - trx: the result artifact, its start image and its inspection when the
//   command ends, the TRX reading, and the outcome a declared check ends
//   with;
// - dart: Dart test's JSON reporter, read from a declared artifact;
// - diagnostics: the bounded diagnostics of the artifact owner's
//   completion.
//
// The four are private. This module re-exports by name what production
// code in the rest of termal takes from them, and under cfg(test) it
// re-exports commands, dart and trx whole, which the crate root globbed
// for the test tree. The one item of diagnostics that other modules use
// is among those re-exported by name.
//
// The built-in recognition is not here; it is in src/engram_check/. The
// check lifecycle that calls in here is in src/engram_turn_checks/lifecycle.rs.
//
// The children were modules of src/: engram_declared_tests.rs,
// engram_trx_artifact.rs, engram_dart_artifact.rs and
// engram_declared_diagnostics.rs.

mod commands;
mod dart;
mod diagnostics;
mod trx;

pub(crate) use self::commands::{
    ENGRAM_DECLARATION_FILE, EngramDeclaration, EngramDeclaredBinding,
    engram_declaration_unchanged, engram_declared_candidate, engram_declared_start,
    engram_declared_words, engram_load_declaration,
};
pub(crate) use self::diagnostics::engram_write_declared_diagnostic;
pub(crate) use self::trx::{
    EngramDeclaredResult, EngramTrxVerdict, engram_artifact_start_image,
    engram_declared_artifact_result, engram_declared_outcome, engram_declared_refs,
    engram_declared_result, engram_declared_summary,
};

#[cfg(test)]
pub(crate) use self::{commands::*, dart::*, trx::*};
