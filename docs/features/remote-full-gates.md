# Remote full gates

A remote full gate is the maintained six-stage gate
(`node scripts/test-launcher.mjs full --input commit`), run on a satellite host of the
[central control plane](central-control-plane.md) instead of the coordinator's
own machine. Its results are reported back to the central coordinator. It lets
a change be gated on a platform the coordinator does not run, such as macOS,
or on a second Windows machine.

Related:
- [Project status](project-status.md#remote-full-gates): the current results.
- [Satellite onboarding](satellite-onboarding.md): how a satellite joins the
  domain, which a remote gate needs first.
- [Native mailbox relay](native-mailbox-relay.md): the cross-host mail that
  requests the run and carries its completion.
- The [test guide](../test.md): the launcher itself, including
  [remote runners](../test.md#git-prerequisite-and-remote-runners) and
  [detached gates](../test.md#credit-for-a-background-or-detached-gate).
- [Test Runs](test-runs.md): reading runs in the UI.
- [Federated Test Requests](federated-test-requests.md): a proposed start of
  a requested run on the receiving host, without a runner's turn.

## How a remote gate runs

1. **The coordinator asks for the run.** The central coordinator sends a root
   session on the satellite a task by mailbox. The mail wakes that session if
   it is idle.
2. **The runner prepares an exact input.** In its own clone, the satellite
   session creates a fresh detached worktree at the requested commit. It holds
   no untracked files. The runner checks that HEAD equals the named candidate.
   - For a change not yet landed, the integration owner publishes the
     merge-ready candidate under the repository's Test refs rule and records
     its complete `source_id`. The runner fetches that ref.
   - A commit already on master can be gated the same way, as evidence after
     the landing.
3. **The runner launches the applicable gate** and sends its completion to
   the coordinator. On DL560 and Windows B, the runner assignment identifies the task and exact input. Check actual resources and input conflicts before starting an independent gate.

   For a full gate, use the detached form:

   ```bash
   node scripts/test-launcher.mjs full --input commit --detach --notify host:<central host UUID>::<coordinator session id>
   ```

   - On a satellite, a bare `session-*` id selects a local root, so the central
     coordinator is addressed in the explicit remote form shown. See
     [native mailbox relay](native-mailbox-relay.md).
   - The runner must be a root session that inherits its own
     `TERMAL_SESSION_ID`, as for any detached gate.
   - The launcher records the complete Engram `source_id` before and after the run,
     and keeps complete logs and an atomic terminal result under Git metadata,
     as on any host.

   For an authorized Markdown-only candidate, run the exact committed-input
   link gate and report its terminal result:

   ```bash
   node scripts/test-launcher.mjs focused --input commit -- node scripts/check-doc-links.mjs
   ```

4. **The runner returns the evidence** through the existing channels, never by
   pushing to Git: by mailbox to the coordinator and a note on the item. The
   evidence includes the candidate commit, run id, result, per-stage counts,
   `request.sourceId`, `results.sourceIdBefore` and `results.sourceIdAfter`.

## What a remote result counts for

The repository's [Integration test refs](../../.agents/skills/termal-integration/references/test-refs.md#integration-test-refs) govern this route. In short:

- Ordinary focused runs on a test ref are evidence only. For a Markdown-only
  candidate on an integration test ref, the exact link check above is the
  applicable landing gate. Other candidates use the full gate.
- A passing applicable gate on the exact integration test ref counts when
  `request.sourceId`, `results.sourceIdBefore` and `results.sourceIdAfter`
  all equal the complete Engram `source_id` recorded by the integration owner.
  The integration owner records the run id, host and all three values on
  the item.
- It gates only a landing of that exact input. Until then it is evidence only.
  A gate of a commit already on master is evidence after the landing.
- A change that touches Windows-only code or tests still needs the relevant
  gate on Windows.
- A failed remote gate sends the input back to its owner, like any failed
  gate.

## Limits today

- A program cannot yet send a prompt straight to a chosen remote session; the
  run is requested by mailbox. See
  [project status](project-status.md#active-limitations-and-open-top-priority-problems).
- The satellite needs Git, Rust and Cargo, and Node and npm with access to the
  npm registry or a cache, plus Git Bash on Windows. The full launcher prepares
  the UI dependencies itself with `npm ci`, so a fresh worktree needs no manual
  setup. See [remote runners](../test.md#git-prerequisite-and-remote-runners)
  and the [review gate](../test.md#review-gate).
