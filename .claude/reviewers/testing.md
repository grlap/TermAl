# Testing Review

Focus: Test coverage for changes, test quality, Vitest patterns.
## Development-Phase Compatibility Policy
- Legacy compatibility means supporting older persisted schema or older local/internal API shapes from previous development builds, such as obsolete orchestrator fields.
- Do NOT flag missing schema upgrades, migrations, or backward compatibility for ~/.termal/*.json, browser localStorage state, or local/internal API contracts from previous local-only development builds.
- Path normalization and canonicalization for current inputs are not legacy compatibility work.
- Intentional breaking changes are acceptable during development; only flag compatibility issues when they break current-tree behavior, current tests, or the current documented contract.
- Windows, macOS, and Linux are P0 platforms. Flag regressions on those platforms; do not require support beyond them unless the current change claims it.

## What to check

Apply the [seven test decisions](../../.agents/skills/test-discipline/SKILL.md#seven-decisions-before-adding-work-to-the-suite)
to every finding in this lens. Name the regression and the assertion that
would catch it. Missing coverage alone is at most Low. Rate actual defects
separately and preserve required evidence. Challenge unnecessary setup and
oversized fixtures. For demonstrated, unjustified recurring cost, report
Medium and show how to retain coverage more cheaply. A slow run alone cannot
establish that finding. SQL fixtures can exercise reachable states or promised
diagnostics under the [local database trust boundary](../../docs/architecture.md#local-database-trust-boundary).
The bans in item 3 are explicit project prohibitions: they keep the severity
stated there and are never deferred.

1. **New functionality coverage**: Changes that add new behavior should have tests:
   - New utility functions (workspace.ts, live-updates.ts, diff-preview.ts, etc.) need unit tests
   - New API response parsing logic needs tests with sample JSON
   - New state reconciliation paths need tests
   - Flag behavioral additions with no corresponding test

2. **Changed behavior**: If existing behavior changed, are tests updated?
   - Tests that still pass but test the old behavior = false confidence
   - Flag behavioral changes with no test updates
   - Flag modified functions whose existing tests don't cover the new code path

3. **Test quality**:
   - Tests assert something meaningful (not just "doesn't throw")
   - Test names describe the scenario (`it("preserves object identity when session unchanged")`)
   - No flaky tests (time-dependent, order-dependent)
   - Tests are independent (don't rely on shared mutable state between tests)
   - Flag `expect(result).toBeTruthy()` when a specific value check is possible
   - Flag as a finding any test that reads one of this repository's Markdown
     files and asserts that it contains given phrases, table rows or markers.
     General-purpose checks that process Markdown uniformly, such as link
     validation or review input fingerprinting, are not such tests
   - Flag as a finding any test that reads, pins or compares the content of
     AGENTS.md, CLAUDE.md or other agent instruction files (`.claude/commands/`,
     `.claude/reviewers/`, skills); a test of the product's handling of such
     files uses fixtures it creates itself
   - Flag as a finding any tautological test: one that only pins text or
     mirrors the implementation, so every change needs a second edit to the
     test without any behaviour being verified
   - Report each of these three at Medium, and recommend deleting the test.
     Never request such a test as a fix. Ask for a test of observable
     behaviour where one is needed (Greg, 2026-11-07, relayed by
     Engram::Asistant in TermAl mailbox 588693a8 #652, #654, #656 and #658,
     the last: 'Poprawic reviewers aby nigdy to nie wróciło.'; the rule and
     the other three quotes are in [TermAl test checks](../../.agents/skills/coder-test-execution/references/termal-checks.md))
   - Report a test that asserts on implementation text or shape instead of runtime behavior; do not request such a guard (`source_id` is exempt).
   - **No elapsed-time expectations and no stress tests:** Report as Medium, for rewrite or deletion, any test that:
     - expects an operation, child process, or check to finish within a time (for example within 5 or 60 seconds)
     - asserts or compares real-clock elapsed time, whether against an absolute limit, against another measurement, or with a "noise floor"
     - relies on a real-time timer or sleep, or sets its own wait limit instead of the project's shared deadlock guard
     - is a stress, load, or scale test in the unit-test suite; a boundary is proven with the smallest input that crosses it
   - The one allowed time limit is the shared deadlock guard (`TEST_PHASE_DEADLOCK_GUARD`): a single long constant that turns a hang into a failure. Do not report it, and do not accept a shorter or per-test limit in its place.
   - Report as Medium any acceptance criterion, evaluation instruction, or reviewer instruction that asks for proof by elapsed time, latency, or load. Ask for an observable result or a count of operations in its place.
   - Never ask for a timing, latency, or load test, never accept one as proof of an acceptance criterion, and never fix a test by extending its timeout. Test timeouts, expirations, and retries deterministically with an injected/controlled clock or explicit expiry delivery; test concurrency with explicit synchronization (barriers, channels, locks); test performance by counting observable operations (Greg, 2026-11-30 and 2026-12-05; the rule and his words are in [TermAl test checks](../../.agents/skills/coder-test-execution/references/termal-checks.md)).

4. **React component tests** (Vitest + React Testing Library):
   - Test user interactions, not implementation details
   - Flag tests that reach into component internals (checking state, calling hooks directly)
   - Flag missing `cleanup` or `unmount` after render
   - Flag `waitFor` without proper assertions inside
   - Use `screen.getByRole`, `getByText` over `getByTestId` where possible

5. **Edge cases for state management**:
   - Empty session list
   - Single pane workspace (can't split further or close last pane)
   - Stale revision handling (delta with gap, state with lower revision)
   - Rapid successive state updates
   - SSE reconnection scenarios
   - For reconnect fixes, require a test that distinguishes snapshot recovery from live-stream recovery: after a disconnect, `/api/state` may refresh visible state, but the app must keep recovering until SSE actually reopens
   - Flag missing coverage for the regression where a completed/latest assistant message stays hidden until the user sends another prompt or otherwise forces a rerender

6. **Snapshot / diff parsing tests**:
   - Unified diff parsing edge cases (empty diff, binary files, new files, deleted files)
   - Monaco diff reconstruction accuracy
   - Syntax highlighting for unusual file types

7. **Backend test considerations** (if Rust tests are added):
   - Session lifecycle state machine transitions
   - Concurrent state access patterns
   - JSON serialization round-trip correctness
   - Agent protocol message parsing

## What NOT to flag

- Missing end-to-end tests (not set up yet)
- Missing Rust unit tests (current focus is frontend tests)
- Low overall test coverage percentage (known — project is growing tests incrementally)
- Test file organization (tests co-located with source is the current pattern)

