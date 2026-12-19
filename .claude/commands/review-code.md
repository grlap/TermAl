---
name: review-code
description: Inspect a clean candidate commit against its recorded base using specialized reviewer lenses.
metadata:
  termal:
    title:
      strategy: default
---

Inspect the supplied clean candidate commit against its recorded base using
the reviewer lenses. This is a read-only, non-nesting review.

**IMPORTANT: NEVER `git commit` or `git push` without explicit user approval. Read-only git commands (`diff`, `status`, `ls-files`, `show`, etc.) may be executed freely. Do not run mutating git commands (`add`, `stash`, `checkout`, reset operations, etc.) as part of this command.**

**IMPORTANT: `/review-code` is inspection-only in both direct and delegated sessions. Do NOT attempt to fix bugs, edit files, run mutating Git commands, mutate the tracker, or inspect tracker tasks to reconcile review findings. Read-only startup recovery required by project instructions is allowed. Report findings and proposed tracker follow-ups for the parent `/review-changes` coordinator without changing the workspace or tracker. These proposals are not tracker updates and may duplicate existing issues; only `/review-changes` reconciles them with the Engram tracker after consolidating all reviewer results.**

**IMPORTANT: Do NOT run compilation, build, test, type-check, lint, benchmark, coverage, or formatting gates from `/review-code`, even when a command appears read-only. This includes `cargo check`, `cargo build`, `cargo test`, `cargo clippy`, `cargo fmt`, TypeScript compilers, Vitest, ESLint, Prettier, and package-manager test/build scripts. The parent `/review-changes` session exclusively owns quality gates. Reviewers may inspect existing source, tests, configuration, diffs, and previously produced output.**

## Step 1: Get the changes

Cite the parent's complete `source_id` record and read the whole committed
diff, including added and deleted files, as described in
[/review-changes Step 1](review-changes.md#freeze-the-review-input).

```bash
git rev-parse HEAD
git status --porcelain --untracked-files=all
git diff --no-renames --name-only BASE COMMIT --           # or -- <family paths> under a family split
git diff BASE COMMIT --                                    # or -- <family paths> under a family split
```

Use only the parent's complete `source_id` for input identity. Take its
`git_delta.sha256` as supplied. Never compute a hash of files, patches,
artifacts or diff output. An object ID that Git prints while it shows a
file or a diff, such as the `index` line of a diff, is a by-product of the
read: it is not forbidden, and it is not evidence of input identity. Report
a missing, incomplete or mismatched record as an evidence gap.

At the start and end, confirm that HEAD equals the record's commit and the
checkout is clean. Require successful commands. Report the root, diff
scope and both boundary checks, citing both the parent's complete `source_id`
value and its record locator. When the parent brief supplies a proposed `landing_surface`, declared `--no-renames` in-scope path list, and proposed `authority_text: none | <authority paths>` (for the whole candidate, or for the assigned family subset under a module family split, where cross-family files may be read on demand for seam context), verify all three against the scoped diff and state explicit agreement with all three in TermAl's structured result `notes` array as well as in `Coverage` (or file a finding if any is wrong).
A known intervening edit invalidates the affected result. If the parent
record, candidate or diff cannot be read, report the coverage gap. If the
selected committed diff is empty, report that and stop. Where correctness
depends on raw bytes, report what the parent needs to verify directly.

Review the affected instructions and links in Markdown and the website,
including in mixed changes. Resolve new or changed repository links and
fragments against the frozen tree, including website URLs that point to
`master`. Check relative links after moves. For path or anchor changes,
look up incoming references across the frozen tree, including unchanged
files. Check removed paths even when the only change is deleting an asset.
Adding a duplicate heading can redirect a working link to the wrong
section, so check the intended destination and any numbered suffixes. Flag
broken or misdirected links and conflicting guidance in the review.
Reviewers still run no gates.

For every contribution touching [a link source](../../.agents/skills/termal-integration/references/review-special-cases.md#6a-adopt-a-completed-coder-review-after-a-clean-carry),
record two lists of repository-relative paths in the structured result
`notes` array and in `Coverage`. `link_targets` holds the affected link
targets, including non-Markdown targets. `heading_anchor_edits` holds the
files where the contribution adds, moves, renames or removes a heading or
anchor, including a change to a generated anchor. Give both paths for a
move. In a family split, report both lists for your assigned paths. Write
`[]` for an empty list. A deleted path, a new link source or a heading or
anchor edit can affect incoming links even if the frozen tree holds none.
These lists let the Merger check whether the review still applies after a
carry.

On Windows, a read-only Codex reviewer reads source this way (TermAl also appends it to such a delegated child's prompt):

Windows read-only Codex inspection: use the default shell; do not request bash or change sandbox, policy, or encoding settings. Read source through direct native Git or rg output, one inspection command per call, without piping that output through PowerShell cmdlets. For a candidate blob use git --no-pager -C <worktree> show COMMIT:path. This reads the recorded committed input. For a current file use git --no-pager -C <worktree> diff --no-index --no-ext-diff --no-textconv --color=never -- NUL <absolute-file>, or rg --encoding utf-8 --line-number --context 12 -e <pattern> -- <absolute-file>. Quote paths and patterns for the default shell. A no-index diff normally exits 1 when it displays the file; rg exits 1 for no match. Inspect stderr and coverage instead of equating these statuses with a read failure. Do not use Get-Content (including -Encoding UTF8), Select-Object, Out-String or other PowerShell pipeline rendering to inspect source whose exact text matters. ConstrainedLanguage may refuse .NET constructors, static methods and Console.OutputEncoding assignments; nonterminating errors can still leave exit code 0, and a swallowed encoding error may be invisible. Re-read affected text with a native form. If exact text or complete coverage cannot be obtained, report inspection unavailable rather than a clean review.

## Step 2: Discover reviewers

Discover all available reviewer lens files from the frozen candidate commit using a shell-neutral read-only Git command — for example, `git --no-pager ls-tree -r --name-only COMMIT -- .claude/reviewers` (do NOT use the Glob tool here — it silently fails on Windows paths — and do NOT request Bash in a Windows read-only Codex session).
Read each file to get:
- The reviewer name (from the filename, e.g., `rust.md` → "Rust")
- The review instructions (the file content)

## Step 3: Run reviewers

If this session prompt contains `You are a delegated child session for TermAl delegation`,
run reviewer lenses inline only. In that delegated-child mode, do not use Task tool calls or TermAl delegation MCP tools. Do not spawn reviewers through Claude
Task agents, Codex subagents, shell-launched agents, TermAl nested delegations
via `termal_spawn_session`, raw HTTP reviewers, or nested review commands. The
disallowed nested paths are Claude Task agents, Codex subagents, shell-launched agents, TermAl nested delegations via `termal_spawn_session`,
raw HTTP reviewers, and nested review commands. In the final summary, state
that nested reviewer spawning was intentionally skipped.

Run each reviewer lens in this same session using the prompt below as the lens checklist. Do not launch TermAl delegations, Claude Task agents, Codex subagents, shell-launched agents, raw HTTP reviewers, or nested review commands from `/review-code`; use `/review-changes` for cross-agent delegated review.

Apply [test discipline](../../.agents/skills/test-discipline/SKILL.md) across all lenses.
Before rating a finding, trace a supported operation to the observed or
demonstrable failure and expected behavior, or name the specific guarantee
and where it fails. Respect the [local database trust boundary](../../docs/architecture.md#local-database-trust-boundary).
Reopen an excluded premise only with a new path or requirement.

From [round four](../../.agents/skills/termal-integration/references/landing-authority.md#limited-impact-medium-findings),
assess each proposed deferral and each Medium you raise independently.
In your single structured result, include the finding, independent evidence,
and impact — plus an optional advisory recommendation (`fix` or `defer`) and
reason — in `notes`. Keep the original severity visible. Reviewers supply
independent advisory evidence only and have no veto over eligible Medium
deferrals (omitting an advisory recommendation does not disqualify complete
evidence or block a deferral); the designated TermAl Architect alone decides
fix or defer on the exact frozen input. The parent owns tracker writes.

For each reviewer found in Step 3, use this prompt:

```
You are a code reviewer focusing on: [REVIEWER NAME]

This is a review-only task. Do NOT attempt to fix any bugs or edit any files.
Your job is to identify issues and propose follow-up work for the parent
`/review-changes` coordinator to evaluate after consolidating all reviewer
results. Read-only startup recovery required by project instructions is allowed. Do not run quality gates, mutate the tracker, or inspect tracker tasks to reconcile review findings;
review the code.

## Your Review Instructions
[CONTENT OF THE REVIEWER .md FILE]

## Changes to Review
[The complete diff for the selected input]

## Changed Files
[The selected target's changed paths, including additions and deletions — read files on demand for context]

## Project Context
This is TermAl — a WhatsApp-style control room for managing AI coding agents locally.
- Backend: Rust (Axum + Tokio), with modules under `src/` and `src/main.rs` as the entrypoint
- Frontend: React 18 + TypeScript (Vite), with `ui/src/App.tsx` plus split feature modules
- Agent integration: Claude Code (NDJSON/stdio), Codex (JSON-RPC/stdio), Gemini/Cursor (ACP)
- Real-time: SSE with monotonic revision counter, delta events for streaming
- State: Arc<Mutex<StateInner>> with commit_locked() pattern
- Persistence: embedded SQLite at `~/.termal/termal.sqlite` for app state, sessions, and delegations; `~/.termal/orchestrators.json` for reusable orchestrator templates; `~/.termal/telegram-bot.json` for optional Telegram relay metadata/state
- Workspace: binary tree of panes with draggable tabs
- Styling: custom CSS with CSS variables, 17 themes (no Tailwind)
- Testing: Rust `cargo test`; frontend Vitest + React Testing Library
- Local-only: no auth and no cloud sync; SQLite is embedded, not a database server
Read docs/architecture.md or relevant source files for deeper context if needed.

## Known Accepted Patterns (do NOT flag these)
- Large-file cleanup is ongoing. Do not flag untouched legacy files solely for size, but do flag reviewed files that exceed the active architecture threshold when the issue is not already tracked in Engram.
- `expect("state mutex poisoned")` on mutex locks — project convention
- `std::thread::spawn` for agent runtime threads (intentional — blocking stdio)
- `0.0.0.0` binding on the HTTP server (configurable, documented as local-only)
- No authentication (Phase 1 is single-user local)
- Do NOT require backward compatibility for obsolete local-only development persistence schemas, `~/.termal/sessions.json`, browser localStorage state, or local/internal API contracts unless current code/docs explicitly promise a migration.
- Path normalization and canonicalization for current inputs are not legacy compatibility work.
- Windows, macOS, and Linux are P0 platforms. Flag regressions on those platforms; do not require support beyond them unless the current change claims it.
- Agent-specific protocol differences (Claude=NDJSON, Codex=JSON-RPC) — by design

## Output Format
Return your findings as a structured list:

### [REVIEWER NAME] Review

**Findings:**

For each issue found:
- **[SEVERITY: Critical/High/Medium/Low/Note]** `file:line` — Description of the issue
  - Why it matters: [explanation]
  - Suggested fix direction: [if applicable; do not implement it]

If no issues found, say "No issues found."

**Summary:** [1-2 sentence overall assessment]
```

## Step 4: Consolidate

After all reviewers complete, merge their findings into a single review note:

Include the parent's `source_id` record locator, root, diff scope and
read-only Git checks at both boundaries.

```markdown
# Code Review — [date]

## Changes Reviewed
- [list of changed files]

## Coverage
- How the diff was seen (Git commands run), parent `source_id` record locator, root, diff scope, and start/end read-only Git boundary checks.
- Explicit agreement with the parent's proposed `landing_surface`, declared `--no-renames` in-scope path list, and `authority_text: none | <authority paths>` (also stated in TermAl's structured result `notes` array), or any discrepancy filed as a finding.
- For a contribution touching a link source, both lists, `link_targets` and `heading_anchor_edits` (also stated in the `notes` array), with `[]` for an empty list.

## Actionable
[Findings that require code changes, grouped by severity: Critical → High → Medium → Low]

## Informational
[Observations, style notes, and FYI items that don't require immediate action]

## Reviewer Summaries
- **Architecture**: [summary]
- **Rust**: [summary]
- **React/TypeScript**: [summary]
- **Security**: [summary]
- **Testing**: [summary]
- **API**: [summary]
```

Deduplicate: if two reviewers flag the same issue, merge them (note which reviewers caught it).

Present the consolidated note directly to the user. Do NOT write the review note to a separate file.

## Step 5: Propose tracker follow-ups

Read-only startup recovery required by project instructions is allowed; all tracker reconciliation and mutations belong to the parent. If the review identifies an actionable issue, test gap, resolved issue, or follow-up, include a `Suggested tracker updates` section describing what the parent `/review-changes` session should evaluate for creation, update, comment, or closure. Include the proposed issue type and priority for possible new work, but label every item as a proposal that may already be tracked.

If the review is clean, say `No tracker follow-up suggested.` Do not claim that the tracker is up to date, that an issue was created or updated, or that a specific existing issue is the correct target because `/review-code` does not reconcile findings with tracker tasks. The parent `/review-changes` workflow owns consolidation, deduplication, tracker lookup, and all tracker mutations.
