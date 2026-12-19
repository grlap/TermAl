---
name: fix-bug
description: Fix a bug tracked in Engram by its work reference.
metadata:
  termal:
    title:
      strategy: prefixFirstArgument
      prefix: Fix bug
---

Fix a bug tracked in Engram by its work reference (e.g., `w-1a2b3c4d5e6f`). A migrated item's old Beads id (e.g., `tm-qu8`) is its `external_ref`; find the item with the `engram` `search` tool.

Arguments: $ARGUMENTS (required work reference). If omitted, use the `engram` `next` or `ls` tools and ask the user which bug to fix.

**Use the [Commit and push policy](../../.agents/skills/termal-integration/references/landing-authority.md) for explicit and standing approval, candidate commits, and the only permitted test-ref and data-branch routes. Follow the current session's write policy for Git operations.**

## Step 1: Parse the bug

Load the bug with the `engram` `show` tool, and `claim` it before any change.

- If the id is not found → tell the user and **stop**.
- If the bug is already closed → tell the user and **stop**.
- Extract: **priority** (P0–P4), **files** mentioned, **description**, and **recommended fix** (if any).
- Present a brief summary to the user: id, priority, one-line title.

## Step 2: Assess the bug (push-back gate)

Read every file referenced in the bug. Examine the actual code and surrounding context.

Evaluate whether the bug is **valid** and whether the **priority is accurate**. Consider:
- Has the bug already been fixed in a later change?
- Is the described behavior actually a bug, or expected/harmless?
- Is the priority too high or too low?

**If you agree** the bug is valid → proceed to Step 3.

**If you disagree** (false positive, wrong priority, already fixed, or not worth fixing) → present your reasoning and offer options:
- Agree with the original assessment and proceed
- Change priority (the `engram` `update` tool with `revise` and a priority 0-4) and proceed
- Close as false positive / already fixed
- Proceed with the fix anyway

If the user chooses to close without fixing:
1. The `engram` `update` tool with `cancel` and a reason naming where it stands (a false positive, or already fixed elsewhere), or with `supersede` naming the replacement item
2. Present what was changed and **stop**

## Step 3: Fix the bug

Implement the fix (for valid no-code/no-landing outcomes that satisfy their acceptance criteria without repository edits, skip code edits and proceed to Step 4's no-code path):

1. Read the referenced files and any surrounding code needed for context
2. Follow existing project patterns — check nearby code for conventions:
   - Rust backend (`src/main.rs`): error handling via `ApiError`, state mutation via `commit_locked()`, serde with `camelCase`
   - React frontend (`ui/src/`): hooks, TypeScript types in `types.ts`, API calls in `api.ts`
   - Keep changes consistent with `docs/architecture.md`
3. Keep the fix **minimal and focused** — do not refactor unrelated code
4. If the approach is ambiguous or there are multiple valid solutions → ask the user before writing code

**Related bugs:** If 2–3 other open bugs share the same root cause or touch the same file (check the `engram` `ls` and `next` tools), mention them to the user and offer to fix them together in one pass. Do not batch more than 3 bugs.

## Step 4: Verify the fix

For fixes that change repository files, run these checks sequentially (a fix whose `landing_surface` is `md_only`, classified as in [landing authority](../../.agents/skills/termal-integration/references/landing-authority.md#standing-approval-applies-to-engram-and-termal) condition 3, requires none of them and proceeds to Step 5; for no-code/no-landing outcomes that satisfy their acceptance criteria without repository edits, run only the observations or registered checks required by the item's acceptance criteria/policy and proceed directly to Step 6 item 2):

1. `cargo check` — if errors appear, fix them and re-run
2. `cd ui && npx tsc --noEmit` — if TypeScript errors appear, fix them and re-run
3. `cd ui && npx vitest run` — if tests fail due to the fix, update or add tests as needed
   - If tests fail for unrelated reasons, note it but continue

All checks must pass before proceeding.

## Step 5: Review via /review-changes

- **For fixes that land a change:** Invoke `/review-changes` directly in the active parent session to run validation and get independent `/review-code` sign-off from two reviewers of different vendors (Codex and Claude; Kimi stands in for an unavailable Codex or Claude, never for both) on the changes. During `/review-changes` (before its Step 7 `READY` handoff):
  - **Critical, High or Medium in-scope findings** → apply the [review dispositions](../../.agents/skills/termal-integration/references/landing-authority.md#limited-impact-medium-findings). Fix every finding that remains outstanding in a new candidate, re-run Step 4, and re-review before `READY`. A documented deferral settles a finding only on the unchanged candidate: when every outstanding finding of the round is settled that way, the candidate stays as it is and needs no new review. When another fix produces a new candidate, the deferral does not carry over, and the new candidate requires fresh independent reviews and either a fix or a fresh designated TermAl Architect deferral decision (or Greg's own recorded `defer` decision) on that new input
  - **Low or Note findings** → decide before `/review-changes` Step 7 `READY` either to leave them unfixed (filing each unfixed Low as its own independent root in `/review-changes` Step 6; an unfixed Low or Note does not block landing) or to fix them, re-run Step 4, and re-review; never replace an unlanded candidate after `READY` is sent unless you observe either a verified Merger `returned` disposition for that exact prior candidate (once the run and any push state have settled) or, for an active handoff, the Merger's recorded `withdrawn` disposition for that exact prior candidate after withdrawing it (never merely a mailbox transport ACK); if that prior candidate already landed, reconcile its actual landing disposition and recovery outcome under Step 6 and route any remaining source defect through a fresh follow-up candidate from current `master`
  - **Clean round (and all chosen Low dispositions complete)** → let `/review-changes` Step 7 record and send `READY`, then proceed to Step 6
- **For no-code / no-landing outcomes:** Skip `/review-changes` and `READY` (since there is no candidate diff to review or merge) and proceed directly to Step 6 item 2 once the required evidence or registered checks settle (retaining a named root and registered host-credited checks whenever a criterion or active policy requires them).

## Step 6: Land and complete the bug in Engram

Follow [Close against the evidence](../../.agents/skills/evidence-based-delivery/SKILL.md#close-against-the-evidence) (never synthesize an automatic PASS verdict):

1. **For fixes that land a change:** Continue from the compact `READY` handoff recorded and sent by `/review-changes` in Step 5 (do not record or send a duplicate `READY`). After the Merger lands the change and records verbatim landing metadata on the item (waiting for the Merger's installation completion or superseded-install wake when criteria depend on post-push install or UI rebuild, keeping installation-dependent criteria open on supersession), align the clean named root to `landed_source_id`, ensure any bound criteria have settled host-minted verification records on that landed commit (obtaining the narrowest qualifying registered check where required), run the post-landing acceptance evaluation required by the project's active Engram policy (independent evaluation via `termal_evaluate_acceptance` on Central in a later turn after verification settles; under an `Off` policy `allowed_modes=[]`, proceed directly to `done` against settled evidence for every criterion), and complete with the `engram` `done` tool, copying only the structured landing fields (`commit`, `remote`, `branch`, `pushed_at`; omit `landing.installed_build` for TermAl binary/UI installs and whenever no actual existing 64-lowercase-hex Engram `build_fingerprint` for an installed Engram binary in scope is already available — never `build.source_revision` and never adding new file hashing — following [Close against the evidence](../../.agents/skills/evidence-based-delivery/SKILL.md#close-against-the-evidence) if lost-push recovery recorded `pushed_at: unknown`).
2. **For no-landing items:** Keep the item's current named source (when bound criteria require one) without switching commits or roots, ensure required evidence for every criterion and any bound host-minted verification records are settled, and complete acceptance per the project's active Engram policy before closing with `done` (independent evaluation on Central; direct `done` against settled evidence for every criterion under an `Off` policy — ordinary notes and `done --link` are provenance only, while bound criteria require settled host-minted verification and missing proof or a failed evaluation keeps the item open).
3. Present a final summary:
   - Work reference and title
   - What was changed (files modified)
   - How it was verified (checks, tests, review, and landing metadata)
   - Any related bugs the user may want to address next
