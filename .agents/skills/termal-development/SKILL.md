---
name: termal-development
description: Apply TermAl UI, Rust, and documentation conventions while implementing or refactoring repository changes.
---

# TermAl development

Use [coder test execution](../coder-test-execution/SKILL.md) for test selection and evidence. For Rust, follow the [Rust reviewer conventions](../../../.claude/reviewers/rust.md), keep `cargo check` clean, and pass or explain the applicable `cargo test --bin termal` results.

UI source lives in `ui/src/`. Keep modules focused. When splitting a file, identify its ownership, what it leaves to other modules, and its original file in a header comment. Preserve public behavior in a pure move and keep renames, signature changes, unrelated imports, and features out of the split. Keep `npx tsc --noEmit` and `npx vitest run` green in `ui/` before the commit prompt. Investigate nondeterminism as a test, resource, or product defect.

Keep feature briefs under [docs/features](../../../docs/features/) and cross-link related briefs in both directions. Use Engram for bugs and implementation tasks.
