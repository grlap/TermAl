# TermAl agent instructions

Keep `AGENTS.md` and `CLAUDE.md` identical. Read the applicable skill before acting. Follow the current session's write policy, task restrictions, and host-injected coordination protocol.

At session startup and after context compaction, follow the [full Engram recovery procedure](.agents/skills/termal-work/SKILL.md) before substantive work, including when startup or recovery happens on a mailbox wake.

- Track work in Engram, project `github.com/grlap/TermAl` via `.engram-project` (never Markdown TODO lists; never place work refs in source comments, identifiers, docs prose, or user-facing text). Claim before execution. A root session names its worktree before editing and waits for the binding. Put current status, decisions, and one-off evidence on the item, reusable procedures and roles in skills, and durable recovery facts in project memories. Use TermAl's live `session.role` in local and federated `termal_list_sessions` as the single source of truth for live team discovery (with `TERMAL_SESSION_ROLE` as the session's own injected role), and maintain one per-project `team-roster` Engram memory entry (authority-designated role provenance guard + active operational team) owned and modified solely by the project's single Coordinator (with human-owner bootstrap/vacancy/succession carve-out per [Team roles](.agents/skills/team-roles/SKILL.md)), always verifying live session IDs via `termal_list_sessions` before routing or honoring authority (never hardcode live session names for routing or rosters in repository files; historical provenance citations are allowed).
- Keep file changes inside this repository and its worktrees. Use Git-ignored `.tmp/`, `.logs/`, and `.evidence/` for scratch, retained logs, and raw evidence. Never use agent SSH, SCP, or another remote-shell or file-copy side channel. Use TermAl's native remote sessions and authorized Git refs.
- Commit, push, and install only within the [Commit and push policy](.agents/skills/termal-integration/references/landing-authority.md) and [remote test refs](.agents/skills/termal-integration/references/test-refs.md). They preserve Greg's standing approval and take precedence over conflicting repository procedures. Task-specific restrictions, read-only work, and repository-only workspace limits still apply. Rebase, force-push, history rewrite, deployment, TermAl restart, and global configuration changes require Greg's explicit word.
- For changes to commit, push, tracker, or approval authority, obtain both projects' coordinators' concurrence (Engram and TermAl) on the exact wording, send Greg the exact wording and consequence, and record deterministic exact-package verification (existing complete `source_id` and Git, with no new file hashing, extra review, or subjective re-evaluation) confirming the concurred and reviewed package is unchanged in the gated and published input before landing. Greg's objection stops the landing; any widening needs his recorded verbatim word and source.
- Use [workspace safety and cleanup](.agents/skills/termal-workspace/references/cleanup.md#cleanup-deletions) before removing files or worktrees. Use observable behavior in tests. Hard engineering bans: (1) never add tests that read, pin, or compare `AGENTS.md`, `CLAUDE.md`, or other Markdown prose wording; (2) never add wall-clock timer/deadline tests (use injected/controlled clocks, explicit synchronization, or operation counts); (3) never add, propose, or extend file or executable hashing on disk (never hash source/build/workspace inputs, executables such as `std::env::current_exe()`, or ordinary files — `source_id` only; default answer is no, escalate to Greg for any exception); and (4) never stamp executables (compile-time `build.rs` stamping, post-build binary patching, or runtime stamping — default answer is no, escalate to Greg for any exception).

## Repository skills

Canonical skill bodies live under `.agents/skills/` (plus the portable team-builder skill under `docs/skills/`). Claude discovers the corresponding entries under `.claude/skills/`.

| When working on | Read |
| --- | --- |
| Claims, named roots, verification credit, acceptance, or memory cleanup | [TermAl work and evidence](.agents/skills/termal-work/SKILL.md) |
| Focused checks, failures, completion notifications, and waits | [Coder test execution](.agents/skills/coder-test-execution/SKILL.md) |
| Compact READY manifests, evidence reuse, atomic criteria, and closure | [Evidence-based delivery](.agents/skills/evidence-based-delivery/SKILL.md) |
| Candidates, reviews, exact gates, FULL queue, test refs, landing, UI assets, or task-data sync | [TermAl integration](.agents/skills/termal-integration/SKILL.md) |
| Owned paths, retained artifacts, or cleanup | [TermAl workspace safety](.agents/skills/termal-workspace/SKILL.md) |
| Mailbox, no-chatter handoffs, remote runners, waits, or restart | [TermAl coordination](.agents/skills/termal-coordination/SKILL.md) |
| UI, Rust, or documentation changes | [TermAl development](.agents/skills/termal-development/SKILL.md) |
| Canonical project-agnostic team roles, single-writer `team-roster`, and stale-READY pre-check | [Team roles](.agents/skills/team-roles/SKILL.md) |
| Session creation, model/role selection, and owner recovery | [Hiring](.agents/skills/hiring/SKILL.md) |
| Bootstrapping a portable multi-host TermAl + Engram team in another project | [Remote team builder](docs/skills/remote-team-builder/SKILL.md) |
