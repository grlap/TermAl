# TermAl agent instructions

These instructions apply to both Claude and Codex. Read the applicable skill before acting. Follow the current session's write policy, task restrictions, and host-injected coordination protocol.

At session startup and after context compaction, follow the [full Engram recovery procedure](.agents/skills/termal-work/SKILL.md) before substantive work, including when startup or recovery happens on a mailbox wake.

- Track work in Engram, project `github.com/grlap/TermAl` via `.engram-project`. Claim before execution. A root session names its worktree before editing and waits for the binding. Put current status, decisions and one-off evidence on the item, reusable procedures in skills, and durable recovery facts in project memories.
- Keep file changes inside the repository and its worktrees. Use ignored `.tmp/`, `.logs/` and `.evidence/` for scratch, retained logs and raw evidence. Never use agent SSH, SCP or another remote-shell or file-copy side channel. Use TermAl's native remote sessions and authorized Git refs.
- Commit, push and install only within the [Commit and push policy](.agents/skills/termal-integration/references/landing-authority.md). It preserves Greg's standing approval and takes precedence over conflicting repository procedures. Task-specific restrictions, read-only work, and repository-only workspace limits still apply. Only Greg authorizes deployment, restart and global configuration changes.
- For changes to commit, push, tracker or approval authority, obtain both coordinators' concurrence on the exact wording, send Greg the exact wording and consequence, and record deterministic exact-package verification (existing complete `source_id` and Git, with no new file hashing, extra review, or subjective re-evaluation) confirming the concurred and reviewed package is unchanged in the gated and published input before landing. Greg's objection stops the landing. Any widening needs his recorded words and source.
- Use [workspace safety and cleanup](.agents/skills/termal-workspace/references/cleanup.md#cleanup-deletions) before removing files or worktrees. Use observable behavior in tests. Do not add tests that pin or check repository Markdown wording or instruction-file contents.

## Repository skills

These are the canonical skill bodies. Claude discovers the corresponding names under `.claude/skills/`.

| When working on | Read |
| --- | --- |
| Claims, named roots, verification credit, acceptance, or memory cleanup | [TermAl work and evidence](.agents/skills/termal-work/SKILL.md) |
| Focused checks, failures, and evidence handoff | [Coder test execution](.agents/skills/coder-test-execution/SKILL.md) |
| Candidates, reviews, exact gates, test refs, landing, or task-data sync | [TermAl integration](.agents/skills/termal-integration/SKILL.md) |
| Owned paths, retained artifacts, or cleanup | [TermAl workspace safety](.agents/skills/termal-workspace/SKILL.md) |
| Mailbox, remote runner, wait, or restart | [TermAl coordination](.agents/skills/termal-coordination/SKILL.md) |
| UI, Rust, or documentation changes | [TermAl development](.agents/skills/termal-development/SKILL.md) |
