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

Implement the fix:

1. Read the referenced files and any surrounding code needed for context
2. Follow existing project patterns — check nearby code for conventions:
   - Rust backend (`src/main.rs`): error handling via `ApiError`, state mutation via `commit_locked()`, serde with `camelCase`
   - React frontend (`ui/src/`): hooks, TypeScript types in `types.ts`, API calls in `api.ts`
   - Keep changes consistent with `docs/architecture.md`
3. Keep the fix **minimal and focused** — do not refactor unrelated code
4. If the approach is ambiguous or there are multiple valid solutions → ask the user before writing code

**Related bugs:** If 2–3 other open bugs share the same root cause or touch the same file (check the `engram` `ls` and `next` tools), mention them to the user and offer to fix them together in one pass. Do not batch more than 3 bugs.

## Step 4: Verify the fix

Run these checks sequentially:

1. `cargo check` — if errors appear, fix them and re-run
2. `cd ui && npx tsc --noEmit` — if TypeScript errors appear, fix them and re-run
3. `cd ui && npx vitest run` — if tests fail due to the fix, update or add tests as needed
   - If tests fail for unrelated reasons, note it but continue

All checks must pass before proceeding.

## Step 5: Review via /review-changes

Invoke `/review-changes` directly in the active parent session to run validation and get independent `/review-code` sign-off from two reviewers of different vendors (Codex and Claude; Kimi stands in for an unavailable Codex or Claude, never for both) on the changes.

After the review completes:
- **Critical, High or Medium findings** → fix them, re-run Step 4, and re-review
- **Low or Note findings** → leave them unfixed and file each Low as its own item, or fix them, re-run Step 4, and re-review; an unfixed Low or Note does not block the landing (the commit rule's review condition)
- **No findings** → proceed

## Step 6: Complete the bug in Engram

Once the fix is verified, reviewed, and landed on `master` (or once required non-code evidence is settled for a no-landing item):

1. Do not request an LLM acceptance evaluation (never call `termal_evaluate_acceptance` or synthesize a PASS verdict). For a landed change, align the clean named source root with the landed commit; for a no-landing item, keep the item's current named source (when bound criteria require one) without switching commits or roots. Ensure any bound checks have settled host-minted verification records on that source, and complete directly with the `engram` `done` tool when the project's Engram acceptance policy is Off (`allowed_modes=[]`; ordinary notes and `done --link` are provenance only, while bound criteria remain mechanically checked by `done` and missing proof keeps the item open)
2. Present a final summary:
   - Work reference and title
   - What was changed (files modified)
   - How it was verified (checks, tests, review)
   - Any related bugs the user may want to address next
