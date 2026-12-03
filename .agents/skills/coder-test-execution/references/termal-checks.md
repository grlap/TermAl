# No tautological tests

Greg's words (2026-11-07, relayed by Engram::Asistant as #652, #654 and #656
and by Termal::Fable2 in TermAl mailbox 03723eab #5217, #5219 and #5220):
'USUNAC TESTY sprawdzajace claud.md czy agents.md Natychmiast!! Nigdy ich
niedodawac'; 'Zero tautologi. Tak marnujemy cykle. Te testy nic nie wnosza.
Teraz kazda zmiana wymusza zmiane testow. Czyli edycja 2 razy. O ile zlapiemy
to odrazu. Absurd! Nigdy wiecej.'; and 'Nie ma testów czytających pliki md i
sprawdzania czy mają okreslone frazy. Usunąć natychmiast.'

- No test reads this repository's Markdown files and checks them for phrases.
- No test reads, pins or compares the content of this repository's AGENTS.md,
  CLAUDE.md or other agent instruction files, such as `.claude/commands/` and
  `.claude/reviewers/`. A test of the product's own handling of such files uses
  fixtures it creates itself.
- No tautological tests: a test that only pins text or mirrors the
  implementation, so that every change needs a second edit to the test without
  any behaviour being verified, is not written. Where a test is needed, it
  checks observable behaviour.

## Shared test launcher

Use `node scripts/test-launcher.mjs full --input commit` for the maintained
full gate on a clean candidate commit (its stages are listed in docs/test.md).
Use `node scripts/test-launcher.mjs focused -- COMMAND ARG...` for an authorized
focused correction check. The launcher stores complete stdout/stderr and atomic terminal
results under Git metadata, while context receives only a bounded summary.
Detached runs require a different coordinator via `--notify`; after `STARTED`,
end the turn and wait for the mailbox wake—do not poll status or tail logs.
Use `summary RUN_DIRECTORY` or `notify RUN_DIRECTORY` to recover an existing
run without rerunning tests; a foreground run prints `RUN RUN_DIRECTORY` first,
and `recover RUN_DIRECTORY` settles a run whose launcher died without a result
(see `docs/test.md`). Pinned disposable Engram checks use `live` with an
absolute `--engram-binary` and `--engram-sha256`; never substitute an unpinned
binary. The launcher never installs, builds production UI, mutates `ui/dist`,
restarts a host, or changes live-store policy.

For concurrent runs, follow [Starting work](../../termal-coordination/references/waits.md#starting-work). Subject to active holds, the conflict and resource checks there, and supported remote-runner handoffs, Coders run targeted and focused checks autonomously in their own worktree without Merger queueing, slot or GO requests, or checking other sessions' unrelated work; only `FULL` integration gates follow the [FULL integration gate queue](../../termal-integration/SKILL.md#full-integration-gate-queue).

### Failed gate investigation

A failed gate is an investigation trigger, not permission to retry until green.
Preserve the original run and logs, state falsifiable hypotheses, use focused
discriminating diagnostics, and classify the cause as product, test/runner, or
environment/resource. Fix confirmed in-scope test or runner defects without
another user approval round trip. A later pass is validation of the fix; it is
not by itself a diagnosis or closure of the original failure. Never automate
retry/repair/reviewer loops, weaken or ignore tests, inflate timeouts, or change
product semantics to obtain green. Escalate when the evidence requires product
behavior changes, destructive or external actions, missing authority, or a
genuine blocker.
