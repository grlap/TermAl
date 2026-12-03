# Engram work tracker

TermAl's work is tracked in Engram, project `github.com/grlap/TermAl`, which
`.engram-project` at the repository root binds. Its history includes 679
items migrated from Beads on 2026-09-28, verified with zero differences;
Beads itself was removed from the repository on 2026-10-03.

- Use the `engram` tools: `next` to see what is ready, `ls` and `show` to
  read, `claim` before any execution, `note` for findings and evidence,
  `done` to complete, `remember` / `memories` for persistent knowledge
  (never a `MEMORY.md` file or a TODO list).
- Search existing work before filing a new item. Read the returned work
  reference before citing it. Read back tracker and memory writes before
  reporting them as recorded.
- Migrated items carry their Beads id as `external_ref` and their Beads
  status in a provenance note. An item that entered with no acceptance
  criteria (label `acceptance-needed`) needs them before it can complete:
  the agent that will complete it may propose them, but someone other than
  that agent — the item's owner, the project's coordinator, or a reviewer
  — concurs on the exact wording before `done` (and before requesting
  acceptance evaluation when the active policy requires one), in their own
  note or, for a read-only reviewer, in its own review result quoting that
  wording, which the holder cites by delegation id; the holder records the
  criteria with `update … revise`, and an item is neither evaluated nor
  completed against criteria only the completing agent has worded.
- In a root session, name the git worktree you work in once per claim with
  `termal_name_source_root`, before your first edit for the item: naming
  takes effect at your next turn, and edits made in the naming turn are
  reported by neither turn. TermAl then measures that worktree, and only
  a registered run there can earn test credit. A delegated session names
  nothing; it is measured in its own workdir.
- A run uses the focus and source binding in effect when its turn opened.
  Check the focus after `add`, `note` on another item, or a handoff. Restore
  the intended item's focus and start the check or evaluation in a later
  turn with that binding confirmed. If a recovered claim has a new fence,
  name its root again and wait for the new binding.
- Send Engram handoff offers to the recipient's exact session ID. Record
  your evidence before offering. An offer expires no later than its claim.
  If an outstanding offer blocks renewal, cancel it, renew the claim, and
  send the replacement offer to the same intended recipient.
- Run each test where TermAl can place it. A runtime that reports its
  working directory (Codex) runs the test as a command of its own with its
  working directory set to the directory in the worktree where it runs.
  Claude runs it through its Bash tool as one call,
  `pushd "DIR" && <test>`, with DIR the absolute directory in the worktree
  (on Windows written as a Windows path, `C:\…` or `C:/…`, not `/c/…`) and
  nothing piped, redirected or chained after the test. The form reads a
  plain DIR only (ASCII letters, digits, spaces and `_ . - /`, plus the
  drive and `\` on Windows, with no `.` or `..` step, no doubled or
  trailing backslash and no network path); for any other path the host's
  line names what to do instead. A test Claude runs through its
  PowerShell tool is not recorded. An ordinary host-observed check is
  uncredited. Test credit comes from registered verification. For launcher
  verification, start the run with `--input commit` in the claim's named
  source root, on the claim's store. Once the run ends with an eligible
  committed-input record, the host sends a `verification_record` to Engram
  (docs/test.md, "Ordinary committed-input runs"). A default staged or freeze `full` or
  `focused` run sends no verification record. A full gate outlasts a
  Claude tool call's 10-minute cap: in a root session measured in a
  named source root, launch it in the same form, `pushd "DIR" && node
  scripts/test-launcher.mjs full --input commit`, in the Bash tool's
  background mode (or with `--detach` from a runtime that can notify a
  coordinator), then end the turn. Until the run ends, change nothing in
  that worktree: an edit to a tracked file, a new untracked file or a
  moved HEAD leaves the run's record ineligible. Until settlement, a
  holder's command that may reach the worktree fences the carried run.
  The host exempts qualifying Claude Bash reads, such as `git status`,
  `git diff` or `node scripts/test-launcher.mjs summary RUN_DIRECTORY`
  from the repository root. Commands from other runtimes can fence it
  even when they only read. See
  [carried background gates](../../../../docs/features/engram-host-adapter.md#carried-background-gates).
  Wait for the verification record to settle before requesting acceptance or
  completing with `done` (an evaluation requested before the record lands
  goes stale when it lands; docs/test.md).
- Wait for an active registered check to finish and settle before revising
  the item's criteria or changing its claim fence or named root.
- A repository may declare test commands in `termal-tests.toml` at its root.
  On a host that implements declared commands, run the exact command from
  its declared `cwd` in the supported one-call form. The host reads its
  result artifact. The ordinary observed route also considers the execution
  outcome. An observed PASS alone earns no credit, and UNKNOWN reports what
  the host observed.
- A host that supports
  [registered native verification](../../../../docs/features/declared-test-commands.md#native-verification)
  can register Test verification from a committed declaration and its
  frozen artifact. Prepare the command, working directory and authority in
  the prior turn. Make the exact declared command the first tool action of a
  fresh turn. Run it directly, then read mailbox and tracker state. The
  complete source identity before the prompt and after the run must match.
  Acceptance admission also requires a settled PASS and an exact match to
  the owner's current clean committed source. Use the native verification
  reference for the supported host, binding and artifact requirements.
- Do not commit or push without explicit authority from the user or the
  current [Commit and push policy](../../termal-integration/references/landing-authority.md).
- Acceptance is evaluated per the project's active Engram policy (independent
  evaluation on Central): when the active policy requires evaluation, request
  `termal_evaluate_acceptance` in the turn after the check, never in the same
  turn; `done` consumes that evaluation (under an `Off` policy, complete
  directly with `done`). A criterion bound to a test passes only on a
  registered verification record with a passed result at the judged revision.
- Never put Engram or Beads ids in source comments, identifiers or
  user-facing text; ids belong in the tracker and in commit messages.
- Problems with Engram itself go to the Engram project's agents by mailbox;
  problems with TermAl's recording go to the TermAl coordinator.
