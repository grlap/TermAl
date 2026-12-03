# Commit and push

- `git add`, `git diff`, `git status`, `git log`, `git show`, and
  `git stash` in the owned-path form below — all fine to run freely,
  within the session's write policy.
  The stash list is shared by all worktrees of this repository, including
  dedicated worktrees. In every worktree, stash only owned paths with
  `git stash push -u -m <unique-tag> -- <owned-paths>`. Resolve the saved
  object id by its unique tag in `git stash list --format='%H %gs'`, never
  assume `stash@{0}` is yours. Restore with `git stash apply <object-id>`
  after checking those paths. After verifying the restore, drop the entry
  only with coordinated exclusive access to the shared stash list granted
  by the task coordinator (as of 2026-09-27: Termal::Fable2) by mailbox for
  a named entry: match its tag and object id to its current stash reference
  before dropping it.
  Otherwise retain it for coordinated cleanup. Never use bare `git stash`
  or `git stash pop`, or capture, restore or drop another session's work.

Greg's standing rule for both Engram and TermAl (2026-09-27, 19:15Z,
in Engram::Advisor's session, recorded verbatim):

> regula jest taka sama dla Engram i Termal
>
> jezeli review nie ma uwag i testy sa green,
>
> taski maja evidence ze mozna je zamknac
>
> to robimy commit

- Fast-forward master to the gated clean candidate commit without a
  further permission round trip only when all three conditions hold for
  that commit:
  1. The review pair (`/review-changes`: two independent read-only
     `/review-code` children of different vendors, one Codex and one
     Claude, `writePolicy: readOnly`; while Codex or Claude is unavailable —
     a usage limit or outage met in this round, recorded on the item with
     the refusal text — Kimi stands in for the unavailable reviewer, and
     Kimi never stands in for both reviewers of the same round, under
     Greg's word to Termal::Opus2 of
     2026-09-28, 21:20Z, 'let's go with 3. we could try how the new model
     is working' (option 3 being Kimi as the
     second reviewer while Codex is out), and to Engram::Opus of
     2026-09-29, 'if clean you have a go', 'you should just check-in, that
     should be the rule', and, for an unavailable Claude, his word in the
     acting Engram::Advisor session of 2026-10-14/15 (Pacific), relayed
     verbatim by Engram::Advisor in TermAl mailbox b9d13887 #805, line
     breaks shown as ' / ': 'claude will soon run of tokens / we need to
     use Kimi as replacement / and focus on simple cleanup / we have
     enormous backlog') has no outstanding in-scope finding of Medium or
     higher on the reviewed clean candidate commit (for a candidate
     committed afresh with an identical contribution, the input whose review
     pair it adopts under the candidate-commits bullet below), and every
     in-scope finding of
     Medium or
     higher from earlier rounds was fixed and reviewed again; a Low or a
     Note need not be fixed before the landing, and a Low left unfixed is
     filed as its own item (Greg, 2026-09-30, in Engram::Opus's session:
     'ignore Notes and trivial lows, that can be handled later. if they choose to fix low, fine, but
     that is not must have', 'anything including Medium must be fixed').
     Pre-existing defects outside
     the change's scope, filed as their own items with provenance, do not
     block. Engram's amendment of the same rule is its commit fc3c3aa; the
     two coordinators decided on 2026-09-29 to narrow both projects' rule
     to an unavailable Codex, and Greg's word of 2026-10-15 above widened
     it to an unavailable Codex or Claude.
  2. The full gate passes on the exact clean candidate commit being landed,
     with `node scripts/test-launcher.mjs full --input commit`. The launcher's
     `request.sourceId`, `results.sourceIdBefore` and `results.sourceIdAfter`
     must all equal the recorded complete `source_id`. Keep the input
     unchanged after the gate. A changeset touching only `.md` files
     instead passes the link check on that clean candidate commit, run as
     `node scripts/test-launcher.mjs focused --input commit -- node scripts/check-doc-links.mjs`,
     with the same input checks. Both reviewers still review it, and the
     landing still installs as described below. Any other changed path
     needs the full gate. Wherever this section requires the full gate on
     a candidate or a replacement candidate, a Markdown-only changeset
     runs this link check instead, on that clean candidate commit. No full
     run replaces the Markdown link check.
  3. The tasks carry their acceptance criteria (non-zero criteria, none known
     to be disputed, `needs_human`, or impossible to meet), required focused
     check results, clean review dispositions (condition 1), and any
     authority-text exact-package verification required before pushing. Under
     Greg's 2026-12-03 (UTC) directives (TermAl mailbox `79513298` `#41`–`#42`,
     recorded verbatim; line breaks shown as ` / `):
     `'Paczka ma sie po prostu zgadzac ze nie zostala zmieniona. / Zadnych ewaluacji przez llmy.'`
     and `'Usunąć z Termal i Engram. / Natychmiast.'`, there are **no LLM
     acceptance evaluations** (neither before nor after landing, nor for
     no-code items; the two independent `/review-code` reviews, required
     committed-input landing gate, and Merger landing remain). After the
     integration owner lands the exact gated commit on `origin/master`—and,
     for an item whose acceptance criteria depend on post-landing binary
     installation or UI asset rebuild, after the integration owner records and
     sends a completion wake with the exact installation evidence (or reports
     that a newer `master` tip superseded the exact-tree install, leaving
     installation-dependent criteria open for recovery or follow-up)—the
     item's owner aligns its clean named source root with the landed commit
     (including when carried by the integration owner), uses the applicable
     settled verification or recovery route (rerunning bound checks with
     `--input commit` on the landed commit in its named root when a carried
     landing has no eligible host verification record for that landed
     `source_id`; see
     [Engram work tracker](../../termal-work/references/tracker-and-checks.md)
     and [docs/test.md](../../../../docs/test.md)), and completes the item
     directly with `engram work done` against the settled evidence when the
     project's Engram acceptance-evaluation policy is Off (`allowed_modes=[]`,
     with `obligation_rules` preserved). Do
     not request an LLM evaluator or synthesize an automatic PASS verdict; if
     a store's active policy still requires an evaluator mode, changing
     Markdown docs does not disable it—escalate to Greg (host operator) to
     switch that store to Off. Ordinary notes, gate notes, and `done --link`
     are provenance rather than host-minted verification; bound criteria
     (`--bind`) remain mechanically checked by `done` on host-minted
     verification records and the current named source, while unbound
     free-text criteria seal as `self_asserted`. Historical evaluation records
     and acceptance criteria stay preserved read-only. If required evidence is
     missing or a defect appears after landing, the item stays open and is
     resolved by attaching missing evidence or landing a follow-up candidate
     commit—never by reverting or force-pushing `master`.
- Greg's earlier wording of the same rule (2026-09-12, to Termal::Fable):
  "jak review jest czyste mozna commit push sync"; and on 2026-09-25, to
  Termal::Opus: "git commit means also push and dolt push". A commit under
  this rule is a landing: `git push origin master` follows it, subject to
  the integration and migration restrictions below.
- Candidate commits (Greg, 2026-10-31: 'zatwierdzam opcje B', 'idzmy na
  prostsa opcja B / zatwierdzam'). So that focused checks, reviews and the
  full gate run on a clean commit, a writable session may commit its change
  on its own feature branch or detached worktree, never on master. A
  candidate may be pushed only under [Author test refs or Integration test refs](test-refs.md). A candidate commit is not a landing and
  grants no other push, install or restart.
  The final full gate runs on a clean checkout of a single
  candidate commit whose parent is the current master. The integration
  owner lands it only by fast-forwarding master to exactly that gated
  commit, when the standing rule's three conditions above hold. If master has
  moved, the change is committed afresh as a new candidate whose parent is
  the current master, and gated again. If its contribution, its diff
  against its parent, is byte-identical to the contribution of a candidate
  already reviewed with no outstanding Medium-or-higher finding (both
  change the same paths, and every changed path has equal pre-image and
  post-image blob ids, status and mode, compared without rename
  detection), the new candidate is frozen and gated as its own input and
  adopts that review pair, which serves as its review evidence. Record the
  original review, the unchanged contribution proof and the new candidate's
  complete `source_id` with the adoption. Any change to the contribution
  needs a new review. The full gate, and for a change
  that conditions (a), (b) and (c) below cover deterministic exact-package
  verification, still run on the new candidate, and the integration owner still assesses its
  dependencies and conflicts (Greg, 2026-11-06, relayed by Engram::Asistant
  in TermAl mailbox 588693a8 #626: 'Tak. Upraszczamy.', answering the
  wording sent to him in #625: 'Jeśli master się przesunął, a wkład
  kandydata (jego diff względem rodzica) jest identyczny bajt w bajt z
  wkładem kandydata już zrecenzowanego bez otwartych uwag Medium lub
  wyższych, nowy kandydat jest zamrażany i bramkowany jako własne wejście
  i przejmuje tamtą recenzję. Każda zmiana wkładu wymaga nowej recenzji.').
  A candidate that fails is superseded
  by a new candidate commit, never amended, rebased or force-pushed. Each
  new candidate is committed on a new branch or a detached HEAD at the
  current master, and the earlier candidate is left as it is. Staged inputs
  remain available for focused correction checks only.
- Task-sync data branch. An agent session may commit task and memory exports in the project's dedicated data worktree (MAIN/.engram-data/) to the orphan branch engram-data and push that branch to origin as a routine sync step. Only that branch, fast-forward only (fetch, agent merge, commit, push); never force-push, rebase or history rewrite, never master or another branch, never code, docs or tests. The origin repository may be public, so every pushed export is visible to anyone: before each push the pusher confirms the export carries no secret, credential or private personal data. This grants no other commit, push, install or restart. Teams run this sync whenever they judge it useful, without asking each time, and every code push is followed by this sync; this grants no code push.
  On Central, the assigned integration owner is the sole executor in the
  shared `MAIN/.engram-data/` worktree. After a code push by another session,
  that session reports sync due to the integration owner. Use the
  [Central task-data sync procedure](task-data-sync.md) for the import,
  ordinary export and confirm-import steps before pushing.

- A commit in a feature branch or detached worktree is not yet on `master`.
  Hand its hash and exact-input gate, review and task evidence to the
  integration owner; do not run `git push origin master` from that worktree.
- Before fast-forwarding master, check for an active
  [restart hold](../../termal-coordination/references/restart.md).
  It suspends the fast-forward, push and installation until release.
- Apart from author test refs and task-sync data-branch pushes, only the
  integration owner performs pushes under this rule. Every other
  committing session sends the candidate commit and its exact-input gate,
  review and task evidence to that owner by TermAl mailbox.
- Before every push of master under this rule, the integration owner must
  verify that master's tip is the exact gated candidate commit, that
  `origin/master` still matches the candidate's recorded base, and that
  the push is a fast-forward. For a candidate that adopts a review pair,
  verify the adoption on its own gated input under the candidate-commits
  bullet. For a change that conditions (a), (b) and (c) below cover, the
  integration owner also verifies that deterministic exact-package
  verification recorded on the item confirmed the concurred and reviewed
  package is unchanged in that exact gated input (naming its complete Engram
  `source_id`, and for a candidate that adopts a review pair, the
  unchanged-contribution proof and the new candidate's complete `source_id`).
  If any
  check fails, do not push: coordinate integration and validate and review
  the resulting input before publishing. Push from the master checkout,
  then verify that the remote contains that commit. Never rebase or
  force-push to bypass these checks.
- The integration owner is the session assigned to own the
  [FULL integration gate queue](../SKILL.md#full-integration-gate-queue) and
  integrate the change onto master. Send the handoff to that session by TermAl
  mailbox. If no owner has been assigned, request the assignment from the task
  coordinator before integration.
- The tracker is Engram; agents run no bd command. Beads was retired on
  2026-09-28 after a verified import and removed from the repository on
  2026-10-03 on Greg's word ('Nie jest potrzebny. Możemy Usunąc beads
  completnie.'); its history is kept in the imported Engram items.
## Changes to authority text

- Changes to this policy, or to any repository instruction, skill or command
  file that grants or limits commit, push, tracker or approval authority,
  land under the standing rule only after (a) both projects' coordinators
  (as of 2026-09-28: Engram::Fable and Termal::Fable2) have recorded their
  concurrence on the exact wording in the item's notes citing the frozen
  candidate's commit/tree or complete `source_id`, (b) Greg has been sent the
  exact wording and its consequence (citing that same frozen candidate) before
  the landing, and (c) deterministic exact-package verification per
  `/review-changes` Step 7 (existing complete `source_id` and Git confirming
  the exact concurred and reviewed package is unchanged in the gated and
  published input, with no new file hashing, extra review, or subjective
  re-evaluation) is recorded on the item before the landing; an objection from
  Greg, by any route,
  stops it. An edit that widens agent authority — a new act granted, or a
  condition of this rule loosened — also needs Greg's recorded word on that
  widening, verbatim with its source, by any route; recording his words,
  narrowing, or clarifying needs only (a), (b) and (c). No other approval
  is asked.

For a cross-project change, the notice must quote TermAl's own final text.
A notice can cover both projects when it quotes both exact versions.

## Approval boundaries and installation

- Outside the standing rule's three conditions above, the
  candidate-commits bullet, the [remote test-ref rules](test-refs.md) and the task-sync data-branch bullet, a commit or push
  needs the developer's explicit approval. Where the developer's explicit
  approval is required, another agent may relay it verbatim with its
  source. The relay carries only the approval and scope actually stated.
  This rule grants no restart, deploy or global-configuration authority; those
  acts require Greg's authorization. His separate standing
  [landed UI asset procedure](ui-assets.md) applies within its scope.
  The moment of a TermAl
  restart is the agents' decision (Greg, 2026-10-02: 'Wolę aby agenci
  zdecydowali na moment restaru Termal. Wtedy kiedy potrzebuja poprawek. To
  nie jest problem, nie chce przerywać pracy.'): when running sessions need
  a landed fix, the Engram and TermAl coordinators agree on a moment when
  running work can resume. The coordinator follows the
  [restart procedure](../../termal-coordination/references/restart.md) for
  Greg's readiness, notice, and release. Greg
  performs the restart; no agent stops or starts the TermAl host. This
  covers the timing of TermAl restarts only. A landing under this rule
  also installs the
  binary built from the exact gated tree (Greg, 2026-09-23, recorded in
  Engram's instructions and extended to TermAl on 2026-09-27: his word
  "commit" for a presented changeset also authorizes pushing it and
  installing its build; and 2026-09-28, on the install/restart split:
  'Fable ma racje to dobra regula. W sumie mamy system kontroli. Agenci
  moga podejnowac takie decyzje.'): the integration owner, outside any
  gate window, puts it at target/release/termal.exe in the master checkout,
  where the host runs it from, renaming the running binary aside as a
  backup, and records its hash. Installing is not deploying: the running
  host keeps its build until Greg restarts TermAl at the moment the
  coordinators choose (as above); the landing report says whether running
  sessions need the new build, with its build hash and reason. Nothing is
  installed outside the repository. If live `origin/master` has already
  advanced past a landed commit before its exact-tree installation runs,
  never install an obsolete build over the newer tip or attribute a newer
  commit's build to the earlier entry; follow the
  [FULL integration gate queue](../SKILL.md#full-integration-gate-queue)
  exact-evidence recovery and superseded-install record and wake procedure.
- Use explicit paths only: never `git add -A` or `git add -u`.
- Do not amend, rebase or force-push. Commit message bodies (below the
  subject line) must not contain tracker ids (Engram ids, or Beads ids
  kept as `external_ref`); subject lines may contain them. Review-only
  sessions never commit.
- This standing rule is Greg's explicit authorization for commit and push
  when its three conditions hold. Follow the instruction files currently
  published on `origin/master`, including the policy they link to at that
  revision. Apply that revision when the session-start copy differs. Apply
  [Changes to authority text](#changes-to-authority-text) to the candidate's
  proposed wording. The published policy, including its remote test-ref
  rules, takes precedence over
  all conflicting repository instructions, including approval, review
  thresholds, stash ownership and explicit staging paths, and tracker
  writes. This includes other sections of AGENTS.md and CLAUDE.md,
  `.claude/commands/review-changes.md` and
  `.claude/commands/fix-bug.md`. Generic ask-first wording does not require
  another approval when these conditions hold; an Engram item completes
  directly by `done` against settled evidence under the active Off acceptance
  policy (`allowed_modes=[]`, with no LLM acceptance evaluation; bound
  host-minted verification and current named source remain mechanically
  enforced by `done`), as described in the [Engram work tracker](../../termal-work/references/tracker-and-checks.md).
  Task-specific restrictions given in the session still apply. Review-only
  sessions remain read-only. The [repository-only workspace rule](../../termal-workspace/SKILL.md) stays in force.
