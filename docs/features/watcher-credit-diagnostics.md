# Watcher credit diagnostics (removed)

Status: removed. Workspace watcher notifications no longer veto or fence
carried checks, registered closing baselines, or Engram test verification
credit, and the `watcher provenance` / `scratch_overflow` credit-veto
diagnostics were removed together with the watcher veto.

Source agreement for test credit uses solely the complete Engram-owned
`source_id` captured before and after execution (see
[Source identity v1](source-identity.md) and
[Carried background gates](engram-host-adapter.md#carried-background-gates)).
The [workspace watcher](../workspace-watch.md) serves UI file-change awareness
and active-turn changed-file summaries only, ignoring root-level `.tmp/`
scratch churn directly at ingress while keeping nested watched worktrees under
`.tmp/` observable.
