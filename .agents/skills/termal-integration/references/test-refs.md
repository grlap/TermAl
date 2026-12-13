# Remote test refs

The [Commit and push policy](landing-authority.md) controls these routes.

## Author test refs

- Author test refs (Greg, 2026-11-09, relayed by Engram::Asistant in TermAl
  mailbox 588693a8 #1187: 'prosze zapisac to jako skille i instrukcje w
  pamieci / ja nie widze innego sensu', answering his question in #1183, 'nie
  rozumiem, czemu po prostu nie wysylamy brancha ?', and the proposal relayed
  to him in #1184 that coders push their own candidate commits to test
  branches on origin, so that remote runners test the exact commit). So that a
  remote runner tests the exact commit at any stage, the session that wrote a
  candidate commit may push exactly that commit to origin as
  `refs/heads/author-test/<item>-<commit8>`, where `<item>` is the item's short
  work ref and `<commit8>` is the first eight hex digits of the commit id, with
  the explicit refspec `<commit>:refs/heads/author-test/<item>-<commit8>`:
  never master or another branch, another remote, a force-push, rebase or
  merge. The push only creates that ref: the pusher first confirms it is absent
  on origin and never updates an existing ref. The candidate's parent must
  already be on origin, so that the push publishes no other commit. No review
  is needed first. Authority-text restriction: an author test ref must not
  publish unverified changes covered by
  [Changes to authority text](landing-authority.md#changes-to-authority-text)
  (never push authority-text changes before required
  [authority-text exact-package verification](review-special-cases.md#authority-text-exact-package-verification)
  is recorded on that exact `source_id`; if an authority-text package also includes
  code or tests needing remote focused checks before review, split the
  non-authority code/test changes into a separate non-authority candidate or
  run focused checks locally without pushing). Deferred-Medium restriction:
  once an in-scope Medium of a candidate is settled by a
  [deferral](landing-authority.md#limited-impact-medium-findings), that commit
  is not pushed as an author test ref; run its remaining checks locally. The repository is public and a pushed ref is visible to
  anyone, so before pushing, the pusher confirms the whole candidate is safe to
  publish and carries no secret. The runner fetches the ref into its own clone,
  checks the commit out in a fresh worktree whose index and tracked files equal
  that commit and which holds no untracked files, and confirms that the commit
  it ran is the one the request names. A run on an author test ref is evidence
  only; it is not a landing gate, and landing is unchanged. The pusher deletes
  only that same ref, with an explicit refspec, once the run's evidence is
  recorded, and at the latest when the item closes, and records the push and
  the deletion (commit id, times) on the item. This grants no other commit,
  push, install or restart.

## Integration test refs

Use the local exact committed-input link gate for new Markdown-only
candidates. Already authorized integration refs keep their publication,
preflight and deterministic exact-package verification requirements. On a
supported host, an acknowledged passing Lint-only record on the current clean
named commit can admit evaluation or satisfy a bound Lint criterion under the
[Lint verification contract](../../../../docs/test.md#which-stages-count-as-tests).
Admission or satisfaction requires the original binding, source, body/digest
and host-observed receipt. Lint gives no Test or Build credit, remote-ref
preflight or publication authority. Follow the published authority for a push and the required compile
and Test checks for preflight.

- Test refs for remote runs. The assigned integration owner may
  push a merge-ready candidate commit
  to origin as `refs/heads/test/<item>-<commit8>` (the item's short work ref
  and the first eight hex digits of the commit id), so that a remote runner
  tests exactly that commit:
  - Merge-ready means every required review is complete with no outstanding
    Medium-or-higher finding and no deferred in-scope Medium, and a focused
    compile and tests covering the
    change have passed on that commit.
  - The commit is detached, on no local branch, with the master commit it
    was prepared on as its parent and an ordinary commit message.
  - Before pushing, the integration owner records the commit's complete
    `source_id` on the item. It is the only identity of the input. It must
    equal the reviewed candidate's recorded `source_id`, or, for a candidate
    committed afresh on a newer master that adopts that review under
    [section 6a](review-special-cases.md#6a-adopt-a-completed-coder-review-after-a-clean-carry),
    that candidate's `source_id` recorded with the adoption.
  - Push only that commit, only with the refspec
    `<commit>:refs/heads/test/<item>-<commit8>`; never master, another branch
    or remote, a force-push, rebase or merge.
  - The runner checks the commit out in a fresh, clean worktree, runs the
    standard launcher and pushes nothing back.
  - Ordinary focused runs are evidence only. For an already authorized
    Markdown-only integration ref, the applicable landing gate is the exact
    committed-input link check
    `node scripts/test-launcher.mjs focused --input commit -- node scripts/check-doc-links.mjs`.
    Other candidates use the full gate. A passing applicable gate on an
    integration test ref counts for that commit on any host, with equal weight, when
    `request.sourceId`, `results.sourceIdBefore` and `results.sourceIdAfter`
    all equal the recorded complete `source_id`. Record the run id, host
    and all three values on the item. A missing or incomparable value does
    not count. A change to Windows-only code or tests also needs a Windows
    gate.
  - A failed gate returns the input to its owner. Landing follows the
    standing approval, including installing per `landing_surface` under
    [landing authority](landing-authority.md#approval-boundaries-and-installation).
  - Delete the ref once its evidence is recorded, and at the latest when the
    item closes. Record the push and the deletion (commit id, `source_id`,
    times) on the item. This grants no other commit, push, install or
    restart.
