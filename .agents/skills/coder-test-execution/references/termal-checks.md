# Hard engineering bans

Choose and review tests by [test discipline](../../test-discipline/SKILL.md). The bans below are explicit project prohibitions: a violation blocks landing and is never deferred from a later review round.

## No tautological or Markdown-pinning tests

Greg's words (2026-11-07, relayed by Engram::Asistant in TermAl mailbox 588693a8 #652, #654, and #656, and by Termal::Fable2 in TermAl mailbox 03723eab #5217, #5219, and #5220):
'USUNAC TESTY sprawdzajace claud.md czy agents.md Natychmiast!! Nigdy ich niedodawac'; 'Zero tautologi. Tak marnujemy cykle. Te testy nic nie wnosza. Teraz kazda zmiana wymusza zmiane testow. Czyli edycja 2 razy. O ile zlapiemy to odrazu. Absurd! Nigdy wiecej.'; and 'Nie ma testów czytających pliki md i sprawdzania czy mają okreslone frazy. Usunąć natychmiast.'

- No test reads this repository's Markdown files and checks them for phrases, table rows, or markers.
- No test reads, pins, or compares the content of `AGENTS.md`, `CLAUDE.md`, or other agent instruction files (`.claude/commands/`, `.claude/reviewers/`, skills). A test of the product's own handling of such files uses fixtures it creates itself. General-purpose link validation and Git input-identity checks are exempt.
- No tautological tests: never write a test that only pins text or mirrors the implementation without verifying observable behavior.

## No elapsed-time expectations and no stress tests

Greg's rule (2026-11-30, tightened 2026-12-05): 'zadnych stress testow w unit testach'; 'zabezpieczenie przed deadlockiem jest OK / bardziej chodzi aby nie robic stress testow oczekujacych, ze cos skonczy sie w 5 sekund.. 1. to nie dziala, powoduje same problemy 2. patrzac po bledach i tak wychodza w normalnym uzytkowaniu termal/engram. cos jest wolne widze i robimy inwestygacje'.

- **No elapsed-time expectations.** A test never expects an operation, child process, or check to finish within a time, and never compares measured times: not against an absolute limit, not against another measurement, and not with a "noise floor". Never rely on real-time timers or sleeps. Test timeouts, expirations, and retries deterministically with an injected/controlled clock or explicit expiry delivery; test concurrency with explicit synchronization (barriers, channels, locks); prove performance by counting observable operations (queries, page reads, steps, calls).
- **One allowed time limit: the shared deadlock guard.** A test may wait under the project's shared deadlock guard (`TEST_PHASE_DEADLOCK_GUARD`, 60 seconds), one long constant whose only job is to turn a hang into a failure. Never define a shorter or per-test wait limit, and never treat the guard as a statement about performance. Never fix a test by extending its timeout.
- **No stress, load, or scale tests in the unit-test suite.** Prove a boundary with the smallest input that crosses it.
- **Timing is report-only.** A test may print a duration; nothing fails on it. Slow operations are found and investigated from normal use of TermAl and Engram.
- **Acceptance criteria and evaluation.** A criterion never requires proof by elapsed time or load, and an acceptance evaluation never asks for one. A finding that does is returned as an evaluation error; it is not closed by adding a timing or stress test.

## Absolute ban on file hashing and executable stamping

- **File/executable hashing (`source_id` only):** Never hash source/build/workspace inputs, executables (such as `std::env::current_exe()`), or ordinary files on disk — never add, propose, or extend file/executable hashing in code, tests, scripts, or manual procedures. Use `source_id` only for source/build/input identity; default answer to any file-hashing proposal is **no** (escalate to Greg for any exception).
- **Executable stamping:** Never stamp executables — forbid compile-time `build.rs` stamping, post-build binary patching, and runtime executable stamping (commit hash, dirty state, branch, or repo metadata, regardless of whether Cargo caching is affected). Default answer is **no**; escalate to Greg for any exception.

## Shared test launcher

Use `node scripts/test-launcher.mjs full --input commit` for the maintained full gate on a clean candidate commit (its stages are listed in `docs/test.md`). A `landing_surface: md_only` change needs no landing gate, and its surface requires no focused check (one that the item or another rule independently requires still runs and is recorded); `node scripts/test-launcher.mjs focused --input commit -- node scripts/check-doc-links.mjs` remains an optional link check an author may run. Use `node scripts/test-launcher.mjs focused -- COMMAND ARG...` for an authorized focused correction check. The launcher stores complete stdout/stderr and atomic terminal results under Git metadata, while context receives only a bounded summary.

Launcher `--detach` always requires `--notify` targeting a different session (such as the project coordinator, never self-sending or spoofing `TERMAL_SESSION_ID`); after `STARTED RUN_DIRECTORY` (and any optional host wait using the bare native `runId` from `request.json` or the `STARTED` directory basename), end the turn once an existing completion route or accepted wait owns the wake — do not poll status or tail logs. To use a host test-run wait (`termal_resume_after_test_runs`) in a root session without `--notify`, launch the non-detached command via the runtime's background/tool execution path, wait for the registration acknowledgement `TRACKED RUN_ID` (never pass the `RUN RUN_DIRECTORY` path, which is printed before registration completes), arm the host wait with that bare native `RUN_ID`, and end the turn only after the wait is accepted or an existing completion route owns the wake. Retain `RUN_DIRECTORY` for `summary RUN_DIRECTORY`, `notify RUN_DIRECTORY`, or `recover RUN_DIRECTORY` (which settles a run whose launcher died without a result; see `docs/test.md`). Disposable Engram checks use `live` with an absolute `--engram-binary`. Use the complete Engram `source_id` to verify the tested source. The launcher never installs, builds production UI, mutates `ui/dist`, restarts a host, or changes live-store policy.

For concurrent runs, follow [Starting work](../../termal-coordination/references/waits.md#starting-work). Subject to active holds, the conflict and resource checks there, and supported remote-runner handoffs, Coders run targeted and focused checks autonomously in their own worktree without Merger queueing, slot or GO requests, or checking other sessions' unrelated work; only `FULL` integration gates follow the [FULL integration gate queue](../../termal-integration/SKILL.md#full-integration-gate-queue).

### Failed gate investigation

A failed gate is an investigation trigger, not permission to retry until green. Preserve the original run and logs, state falsifiable hypotheses, use focused discriminating diagnostics, and classify the cause as product, test/runner, or environment/resource:
- **Test / environment defect:** Fix confirmed in-scope test or runner defects without another user approval round trip and rerun.
- **In-scope product defect:** Fix confirmed in-scope defects without changing agreed product behavior on the held item before closure.
- **Pre-existing out-of-scope defect / late failure on completed work:** Record evidence and file an independent root with provenance; never reopen completed work or attach children to it.

For a returned TermAl integration FULL, the Coder evaluates base and candidate
evidence under the [check-in exception](../../termal-integration/references/landing-authority.md#unrelated-test-failures-during-full).
Escalate uncertain or disputed attribution directly to the responsible
Architect. Start repair as an independent, linked P0 for each confirmed
unrelated test defect. An updated `READY` invoking the exception retains the
original FAIL, accounts for every required stage, and quotes the final summary
and counts for each failed stage. Fail-fast gaps block the exception. Keep
ordinary required checks and acceptance evidence intact.

A later pass is validation of the fix; it is not by itself a diagnosis or closure of the original failure. Never automate retry/repair/reviewer loops, weaken or ignore tests, inflate timeouts, or change product semantics to obtain green. Escalate to Greg when the evidence requires product behavior changes, destructive or external actions, missing authority, or a genuine blocker.
