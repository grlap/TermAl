# Test Plan

This document describes the current TermAl test strategy and the commands used
before reviews or releases.

The [durability-pending contract](features/durability-pending.md) describes
post-enqueue registration deadlines: pending is not stage-launch permission,
and an explicit retry keeps the original request and run identity.

## Current State

TermAl has both backend and frontend automated tests.

Backend:

- Rust unit and route tests live in `src/tests.rs`.
- Tests cover state persistence, remote routing, SSE parsing, terminal command
  execution, project deletion, workspace layouts, file/git APIs, agent-runtime
  normalization, and regression edges.
- Run with `scripts/test-rust.sh`.

Frontend:

- Vitest + React Testing Library are configured in the Vite app.
- Test files live next to the TypeScript modules they exercise, using
  `*.test.ts` and `*.test.tsx`.
- Coverage includes workspace state, tab drag/drop, live updates, session
  reconciliation, model options, slash-command behavior, message cards,
  source/diff/file/git panels, terminal panel behavior, remotes, themes, and
  the main `App` integration harness.
- Run with `cd ui && npx vitest run`.
- Activity indicators have a real-browser guard:
  `node scripts/check-activity-indicators.mjs --chrome-executable ABSOLUTE_PATH`
  from the repository root after `npm ci` in `ui/`. It checks working/stopping
  labels, reserved geometry, 30-frame-per-second indicator/dot motion and
  synchronized starts for one and six sessions. Offscreen/background motion
  pauses, hidden/reduced-motion cases have no timelines, and visible motion
  resumes after backgrounding.
- Treat nondeterminism as a defect in the test, its assumptions, the runner
  resource contract, or the product. Do not use retries, quarantine, or larger
  timeouts as a substitute for finding and fixing the cause.

Type/build checks:

- Backend compile check: `cargo check`.
- Frontend type check: `cd ui && npx tsc --noEmit`.
- Frontend production build: `cd ui && npm run build`.

Host verification distinguishes tests from builds. A simple `cargo build`
(optionally one plain `+toolchain`) records Build, not Test, from an owned
native exit; it needs no passing-test count. Help, planning, `cargo check`,
`cargo test --no-run` and arbitrary npm builds are outside this recognition.
A bare runtime success without a native exit is Unknown. In the one-call
`pushd "DIR" && cargo build` form, zero proves both commands ran; a nonzero
exit without owned inner execution is Unknown, even with test-summary text.

The foreground `node scripts/test-launcher.mjs focused -- cargo build ...`
form needs its local request, input and results artifacts to match the
observed owner, root, argv, interval and terminal native stage. Stale,
foreign, interrupted, unrun or inconsistent artifacts cannot supply a pass
or a native-exit reference. Detached focused builds are not supported.
Source, overlap and outstanding-work fences apply to Build as to Test;
this distinction does not change the maintained full gate's Test stages.

## Review Gate

The maintained full gate is one launcher invocation:

```bash
node scripts/test-launcher.mjs full
```

It runs six stages in order. The stages run `cargo fmt --check`,
`cargo check`, TypeScript `--noEmit`, the Node launcher and helper fixtures
(`node-helper-tests`), the Rust wrapper (Git Bash on Windows), and the full
Vitest suite. A failure in any of the first three stages stops the run.
If the Node helpers or Rust tests finish with a nonzero exit and confirmed
cleanup, the launcher runs the remaining tests in the same FULL. For Node,
the event log must end with the runner's overall summary. For Rust,
the wrapper records Cargo's nonzero exit in `rust-tests.exit` in the run
directory. A missing or mismatched exit record stops the run. Launch errors,
interruption, cancellation and unresolved cleanup also stop execution.
The first failed stage supplies the exit code. Later passes cannot turn a
failed run into a pass or make it eligible for credit.

Before any stage starts, the launcher provisions isolated, short
repository-local temporary storage (`<repo>/.tmp/t/termal/tests/run-*` when
`.tmp/` is Git-ignored, otherwise `<git-common-dir>/t/termal/tests/run-*`) and
redirects `TERMAL_TEST_USER_TEMP`, `TERMAL_TEST_RUN_ROOT`, `TEMP`, `TMP`,
`TMPDIR`, and `NODE_COMPILE_CACHE` there — no manual environment-variable or
`mkdir` setup is required for `full` or `focused` runs, and explicit
`TERMAL_TEST_USER_TEMP` / `TERMAL_TEST_RUN_ROOT` overrides remain supported.
The launcher records the measured `source_id` when available in
`request.sourceId`, `results.sourceIdBefore` and `results.sourceIdAfter`.
Cargo, the Node helper fixtures and the Rust wrapper run from the repository
root. TypeScript and Vitest run from `ui/` so relative source and fixture
paths retain the same semantics as `cd ui`. On every platform, the effective
Cargo is `TERMAL_TEST_CARGO` when explicitly set,
otherwise `cargo` resolved from `PATH`; that same executable is used by the
format check, compile check and passed to `scripts/test-rust.sh`. The format
stage checks Rust using the repository's toolchain and configuration; it never
rewrites source files. Missing rustfmt or unformatted Rust fails that stage
before `cargo check`. Coverage follows Cargo/rustfmt's target and module
discovery; files pulled in only with `include!` are not traversed. On Windows,
TypeScript and Vitest use their JavaScript entrypoints rather than `.cmd` shims. All commands,
working directories and required files are preflighted, and a missing
prerequisite leaves every stage explicitly unrun.

The registered verification sender classifies TermAl's `fmt` stage
(`cargo fmt --check`) as Lint. It also recognizes Engram's FULL `clippy`
(`cargo clippy --all-targets --all-features -- -D warnings`) and `docs`
(`node scripts/check-doc-links.mjs`) stages as Lint for those exact commands.
Engram's completed `clippy` and `docs` stages require observed command
arguments. A request label cannot give either stage Test credit. A stage
that genuinely did not run can be classified from its plan and remains
`not_run`, with no verification record for that stage.
A completed Lint check records its actual pass or failure and grants no Test
or Build credit. Clippy is not required for Test or Build credit. The launcher
determines execution and the overall gate verdict. Unsupported stages receive
a named classification refusal.

Before those six stages, the full launcher prepares private UI dependencies
with `npm ci --include=dev --no-audit --no-fund` in the candidate's `ui/`
directory, using its tracked `package.json` and `package-lock.json`. A fresh
worktree needs no manual dependency setup. An existing installation is reused
only when npm's installed lock metadata and package manifests match the source
lock and required entrypoints exist. A stale or partial installation fails setup
without modification; the launcher never reinstalls over an existing directory,
which may be used through inbound links from other worktrees. An outbound
`node_modules` symlink or junction is refused.
The launcher invokes npm's JavaScript entrypoint with its own Node executable,
without installing global tools or building the production UI.

Setup is recorded as the `ui-dependencies` preflight entry and, once npm
starts, `preflight-ui-dependencies.log`. Setup failure produces a terminal
failure with `setupFailure.kind: "ui-dependencies"`, the failing phase, and
every gate stage unrun. A detached full launch announces `STARTED` only after
setup and preflight succeed, so that command waits for a cold install to finish.
Cancellation is recorded as interruption. Recovery refuses while an owned setup
process may still be cleaning up and imports its nonce-matched cleanup ledger
after it exits. Focused commands retain their existing dependency requirements.

### Check-in after an unrelated test failure

Use the [TermAl check-in exception](../.agents/skills/termal-integration/references/landing-authority.md#unrelated-test-failures-during-full)
only with one complete, exact committed-input FULL. Keep the original nonzero
exit code, stage results and verification status. A failed test stage needs
its runner's final summary, complete accounting for the required selection,
and evidence for every failed test. A gap in required execution blocks the
exception. Separate focused or category runs cannot fill a gap in that FULL.
The launcher still reports the run as ineligible for landing-gate credit.
The check-in decision uses the original `FAIL` and that recorded ineligibility.

For example, after a Rust test failure, Vitest can still report its result
in the same FULL. Check the Rust summary separately. If Cargo skipped a test
binary after the failure, required execution is still incomplete.

- **Eligible.** Vitest, the final stage, reports one failed fixture test in its
  final summary. Its original accounting covers every required project and
  file, and every preceding stage passed on the same clean commit. The Coder
  reproduces the same fixture failure on the base and shows that the
  candidate neither changes nor relies on the affected behavior. The defect
  leaves the acceptance criteria unaffected. The Coder links an active,
  owned P0 and returns updated `READY` with the original run. The Merger can
  check in that exact candidate with the recorded `FAIL` when the remaining
  standing conditions hold.
- **Blocked.** The Windows B run `test-ade38b89-bea3-445d-85d8-be01d9c87e42`
  on `018d08b3` failed in `rust-tests`. The Coder traced a pre-existing
  cache condition on both inputs that explains how the fixture could miss a
  pending run. The directory modification time during the incident was
  unavailable. The launcher at the time stopped after the Rust failure and
  left Vitest unrun, which alone blocks the exception.
  Preserve the original FAIL and the unrun stage. When the repair and returned
  package are ready and compatible, take them through one ordinary FULL on
  the new combined input.

### Git prerequisite and remote runners

To run the full gate on a satellite host and report it to the central
coordinator, see [remote full gates](features/remote-full-gates.md).
A proposed start of a requested run on the receiving host, without a runner's
turn, is described in
[federated test requests](features/federated-test-requests.md); it is not
implemented and changes nothing in this guide.

The launcher's minimum Git capability for locating run artifacts is
`git rev-parse --absolute-git-dir`, already documented in
[Git 2.13.7](https://git-scm.com/docs/git-rev-parse/2.13.7).
It does not require Git 2.31's `--path-format` option or impose a numeric
version gate. This capability requirement does not establish compatibility
with every older Git version for every launcher stage.

Git must return exactly one nonempty absolute path to an existing directory.
The launcher canonicalizes that directory and appends `review-runs` in Node.
For a linked worktree this is its own administrative Git directory, rather
than the common Git directory. Empty, relative, multiline, option-echo or
control-character output is refused with `cannot locate Git run directory`
before any run directory is created or registered.

On a remote runner, check Git from the TermAl session's own shell environment
and repository working directory. The session's `PATH` determines which Git
executable the launcher uses. These Node commands use the same Git lookup as
the launcher. Check both exits and the absolute directory reply.

```bash
node -e "const r=require('node:child_process').spawnSync('git',['--version'],{stdio:'inherit'}); if(r.error) console.error(r.error.message); process.exit(r.status ?? 1)"
node -e "const r=require('node:child_process').spawnSync('git',['rev-parse','--absolute-git-dir'],{stdio:'inherit'}); if(r.error) console.error(r.error.message); process.exit(r.status ?? 1)"
```

### Source metadata, host bindings and raw results

Every run's `results.json` carries a `source` block
(`scripts/test-launcher-source.mjs`) derived from the same admitted owner
observation as `request.sourceId`. It is display metadata, not a second input
identity. `launcherVersion` is read from the measured commit. Until measurement
succeeds the block records `not_yet_measured`.

- `sourceSchema` (1), `commit` and `tree` (`HEAD` and its tree), and `clean`:
  true only when `git status` lists nothing, untracked files included.
- `platform`: `{ os, arch }`, with `os` one of `windows`, `macos` or `linux`.
- `launcherVersion`: the blob of `scripts/test-launcher.mjs` at `HEAD`.
- `measuredAt`, and `toolchain`: `null` until a run that needs Cargo reaches
  its preflight.
- When Git cannot describe the checkout, the identity fields are `null`,
  `clean` is `null` (never true) and `unknownReason` names why, for example
  `git_unavailable`.

The launcher uses the same source observation environment at registration,
before execution, and after execution. It clears inherited `GIT_*` overrides
as the host does, so the producer uses the ordinary system, user and repository
Git configuration at each boundary. Test stages keep their isolated Git and
temporary storage settings.

A run that needs Cargo records the toolchain from its own probes in the run
root: `cargoVersion` and `rustcVersion` (each `--version` output),
`cargoExecutable`, `source` (`PATH` or `TERMAL_TEST_CARGO`), and rustup's
resolution of the active toolchain (`resolvedToolchain`, `rustupReason`:
`default`, `env`, `directory override` or `toolchain file`; `rustupOverride`:
`present` for a directory or file override, else `absent`). Until Cargo's own
preflight succeeds the record says `unknownReason: "preflight_failed"` and
claims no version.

The compiler probed is the one Cargo uses: `RUSTC` or `CARGO_BUILD_RUSTC` when
set (when both are set to different compilers, which one Cargo runs is not
settled here and the version is unknown, `rustc_resolution_ambiguous`);
otherwise the default `rustc`, probed only when it is unambiguous: the
`rustc` beside the chosen Cargo and the one on `PATH` are the same file, or
only one of them exists. When they differ (`rustc_resolution_ambiguous`), the
version is left unknown. It is also left unknown (`rustc_selection_unsupported`),
even when `RUSTC` names the compiler, when the environment sets a compiler
wrapper (`RUSTC_WRAPPER`, `RUSTC_WORKSPACE_WRAPPER` or their `CARGO_BUILD_`
forms), or when any Cargo configuration Cargo reads (the root's and each
ancestor's `.cargo/config.toml` and `.cargo/config`, and Cargo's home) holds
anything beyond a short toolchain-neutral allowlist: the tables `alias`,
`cargo-new`, `http`, `net`, `profile`, `registries`, `registry`, `source`,
`term` and `target`, and the `[build]` keys `jobs`, `target`, `target-dir`,
`incremental`, `rustflags` and `rustdocflags`. An allowlist, not a list of
known routes, so `build.rustc`, a configured wrapper, `[env]`, `include` and
any setting not yet known all count. The launcher's own tests set
`TERMAL_TEST_CARGO_CONFIG_CEILING` to an absolute fixture directory, where the
ancestor walk stops, so a host's own configuration above the fixture never
decides a test; real runs leave it unset. `RUSTC`, `CARGO_BUILD_RUSTC` and
`RUSTUP_TOOLCHAIN` in the environment are not refused: the probe runs exactly
that compiler, under that same environment. Version lines are read by shape
(`cargo 1.x …`, `rustc 1.x …`, `NAME (REASON)`), so rustup's own messages in
the same log are never taken for them. rustup is asked only when it sits beside the chosen Cargo
(a rustup proxy); a Cargo named directly records `rustup_not_beside_cargo`.
The rustc and rustup probes are recorded under `toolchainProbes`. A missing
probe or a failed probe with confirmed cleanup leaves its part of provenance
unknown (`rustc_unavailable`, `rustup_failed`, ...). Interruption or
unconfirmed owner cleanup stops the gate before it reports readiness. A worker
that fails at startup keeps the measured `source`; when it cannot be read
back, the record says `source_unrecoverable`.

`hostBindings` records what ties the stage commands to this host: the absolute
executable each stage's command resolved to (`executables`, by stage name) and
the duration reporter URL. With the request's stages they rebuild every
recorded stage command exactly (`expectedStageEntries`).
`node scripts/test-launcher.mjs plan INPUT_JSON` prints the full gate's stages
and expected entries for the host an input describes (`platform`, `node`,
`gitBash` on Windows, `root`, `runDir`, `reporterUrl`, `executables`), using
that host's path rules, so another platform's run compares exactly. `node` and
`gitBash` are the commands the run's own `request.json` stages name (its
`typescript` and, on Windows, `rust-tests` stages); a reader compares the
plan's `stages` with those request stages and its `entries` with the recorded
stage entries, so an input inconsistent with the run fails one comparison or
the other. It reads and runs nothing; its values are comparison data.

The launcher's own stages are declared once, in `scripts/test-stage-plan.mjs`:
the full gate's six, the live stage and each UI category. A declaration states
what the stage is for, the program it runs, that program's arguments, its
working directory, the variables the run adds, and whether it runs Rust tests
through `scripts/test-rust.sh`. The stages a run records are those declarations
rendered for its host. Before anything starts, the launcher compares each
requested stage with them. A stage is a declared one only when it equals, field
for field, the record a declaration gives on this host; its name alone decides
nothing. The checks and the launch of a declared stage are read from its plan:
the Windows fixture directory budget below takes the stage's checkout and
wrapper from it, the run's Cargo and shell probe follow the program it names,
and the Rust exit record's variable comes from it. Its command is never read
back to find them, so on Windows a declared Rust stage's manifest is looked for
upward from its checkout whatever the shell `TERMAL_TEST_GIT_BASH` selects is
called. A UI category is the exception inside a run. Whether a stage is one
depends on the projects `ui/test-categories.ts` declares, and a run reads that
file only when it accounts a UI stage, after the stages before it have run. A
category therefore gets no plan in a run, and a plan would supply it nothing:
it runs under the run's Node, adds no variable and runs no Rust tests. Any
other stage is its caller's command: what follows `--`
in a focused run, or a stage whose record differs from the declaration in any
field. It keeps the command recognition described below, unchanged. A caller
of the launcher's functions that passes its own command under a gate stage's
name keeps what that name selected before: the run's Cargo, the shell probe,
the exit record and the wrapper's budget mode.

`GET /api/test-runs/{run_id}/results` returns an indexed run's `results.json`
bytes unchanged, with their SHA-256 in `x-termal-results-sha256` and their size
as the content length. A run the index does not know, or one with no
`results.json`, is refused `404` with code `test_run_results_unknown`; a link,
FIFO or other entry that is not a regular file is refused `422`
(`test_run_results_not_a_file`) without being opened; a file above 1 MiB is
refused `413` (`test_run_results_too_large`); a file that changes while it is
read is refused `409` (`test_run_results_changed`); any other I/O failure,
such as a permission error, is `500` (`test_run_results_unreadable`) and is not
worth retrying. A run directory, or its `review-runs` parent, that is no
longer a plain directory (a link or junction put in place after indexing) is
refused `422` (`test_run_results_redirected`), checked before and after the
read; directories above `review-runs` are Git's own administrative ones and are
not inspected. On Windows an ordinary file is opened without following a
reparse point. The response is sent `Content-Encoding: identity`, never
compressed, so the digest and length describe the bytes on the wire. The
route never rescans the index or writes a file (see also
[test runs](features/test-runs.md)).

These link and race refusals are best effort, not containment: the checks are
path inspections around one read, so a writer that swaps the run directory or
an existing Windows reparse file and restores it between them is not stopped.
That is within the route's contract because the route is a diagnostic read,
never evidence by itself: a process that can make such swaps can equally write
`results.json`, these fields are what a run reports about itself, and no record
here grants credit or imports a remote result. A remote import never relies on
these bytes; it uses the producing host's own retained copy.

### Ordinary committed-input runs (`--input commit`)

The launcher measures input through `engram source --root ROOT --json`.
It stores the complete admitted value in `request.sourceId` and `input.json`,
then records actual execution-boundary observations in
`results.sourceIdBefore` and `results.sourceIdAfter`. The current object
contains the root commit and tree plus Engram's `git_delta` value. The shared
validator checks shape, bounds and producer ordering. Compare every field of
two values in the same format. A stored per-file value and a Git delta value
are incomparable, so neither can establish equality or a source change across
the switch. No automatic input fingerprint or `.git/info` image is
computed. Review source verification also uses Engram's complete value.

In a native TermAl context, the launcher first gets the existing session
`source-owner` metadata to select the command, then measures its own root.
The launcher compares the complete source IDs. An in-place program update
that returns the same source ID preserves the stage result. The launcher invokes
the validated canonical path. A redirect to a different target makes the
source measurement unavailable. Older registration rows retain the original
producer metadata when rewritten. A partial `TERMAL_*` context
also cannot become standalone. When the host explains a refused GET with a
valid UTF-8 JSON `error`, the refusal repeats that reason, escaped and cut at
512 characters, with the host's `code` if it is a lowercase snake_case
identifier; any other reply shows its status alone. Only the typed
`engram_source_owner_unconfigured` refusal, for a project with no Engram
`binaryPath`, names its own remedy in every input mode: configure that
`binaryPath`, or start a separate foreground hostless run for evidence only,
since registering for credit requires a configured source producer. Every other refusal keeps the
launcher's existing correction.

For an explicitly hostless run, select an absolute `ENGRAM_SOURCE_BINARY`, or
use the executable under an absolute `CARGO_HOME/bin` (the default is
`~/.cargo/bin`). The launcher never searches PATH or builds Engram. The owner
must implement the complete source_id envelope. Unavailable, malformed or
oversized output is not a partial identity or equality.

By default a clean owner observation selects `input: "commit"` before immutable
registration. A dirty observation selects a plain run and records its reason
in `results.inputSelection`. Equal dirty source values qualify for the input
comparison, including unchanged child changes; plain runs still earn no
committed-input verification. `--input plain` explicitly chooses this lane.
Both lanes require the admitted, before and after complete objects to agree.

`full`, `focused`, `live` and `category` also accept strict `--input commit`:

```bash
node scripts/test-launcher.mjs full --input commit
```

This selection requires clean input and keeps the existing claim, store,
named-root and registration guards. The owner's Git normalization, ignored-path
policy and filter refusals apply. Initialized pinned recursive submodules are
supported. An assume-unchanged or skip-worktree edit that Git status hides is a
documented limitation; boundary equality also cannot detect a transient edit
that is reverted between observations. No raw-byte or case-faithful checkout
claim is made.

A clean committed run records
`input: { kind: "commit", commit, cleanBefore: true }`. After execution,
`input.after` retains `{ commit, clean, paths }` when available, and the outcome
is `clean` or `input_changed`. A newly untracked path is a change, with no new-run
debris/disposition exception. Historical debris records remain readable.
`input.eligible` requires clean committed input, a passing run and equality of
all three complete source values.

A changed or unavailable post-run source cannot produce a passing run or
eligible input. Actual stage states and exit codes stay recorded; an existing
command failure keeps its original failure and exit code. A stage that passed
but changed source leaves a failed, ineligible run. Capture failures before
execution leave stages unrun. Post-run unavailability records a null endpoint
and a bounded reason, never an invented commit or digest.

Summaries show the actual source comparison (`matched`, `mismatch`, or
`unknown`) separately from the stage verdict and gate eligibility. This is
boundary comparison only, not host check credit. A terminal committed run
without eligible input adds `gate: not eligible; not a landing gate: <reason>`.
Exit 0 alone is insufficient for a landing gate.

The launcher's automatic-selection default remains enabled. The host's
independent ordinary-source switch remains false, retaining content-v1 for
ordinary host measurements. The registered committed producer wire remains
`Commit { commit }`; full-source native declared credit and remote completion
are distinct existing contracts. No evaluation, registration or landing policy
is changed by the input comparison.

Once a claim has a registered committed-input run that started on a clean
checkout, whether selected automatically or by `--input commit`, and whatever
its result, evaluations of that claim follow the committed flow for that
claim, fence and naming. A later plain run or `--input plain` does not undo
this. A dirty root is refused until the work is committed and a run passes
on that commit. A claim with no such run stays in the legacy flow.

### Disk space and worktree build-output retention

After registration, before Cargo bootstrap or any stage, the launcher checks
space available to the current user on the filesystems containing the worktree,
run artifacts and Cargo output directories selected by `CARGO_TARGET_DIR` or
`CARGO_BUILD_TARGET_DIR` (otherwise `target/`). A missing output directory is
checked through its nearest existing ancestor; this creates no directories.
Cargo configuration files can select other output locations: their operator
must check those filesystems separately before granting a build window.
Cargo's download/cache directory (`CARGO_HOME`, or its default), the product
test temporary directory (`TERMAL_TEST_USER_TEMP`, or the launcher's
repository-local default under `<repo>/.tmp/t` when `.tmp/` is Git-ignored and
otherwise `<git-common-dir>/t`), and other subprocess-specific output locations
are also outside this check. The coordinator checks their capacity separately
before granting a build window, especially when they are on another volume.

On Windows, Rust fixture roots need a short directory to stay within Git's path
limits. A fixture root is refused with one message when the directory that
holds it is longer than the 67-byte budget defined in
`scripts/windows-fixture-directory-budget.json` (shared by both the Rust test
harness and the Node launcher) in its canonical spelling. That directory is
`termal\tests` under `TERMAL_TEST_USER_TEMP` (defaulting under the launcher to
the common repository checkout's `.tmp\t`, or `<git-common-dir>\t` when `.tmp/`
is not Git-ignored, so linked worktrees keep a short path without manual
`TERMAL_TEST_USER_TEMP` or `mkdir` setup), plus the launcher's `run-*` folder
below it, or the checkout's own `.tmp/`. That caps `TERMAL_TEST_USER_TEMP` at
about 43 bytes under the launcher (a common checkout root up to about 36 bytes
for `<repo>\.tmp\t`), about 54 for a direct Cargo run, and the tested checkout
or worktree root itself at 62 bytes (so `<checkout>\.tmp` stays within 67 bytes
for repository-local fixtures). On Windows (and under WSL Windows Cargo
interop), launcher runs that execute Rust tests fail once before Cargo starts
(and before any stage starts, leaving stages `unrun`, for statically known
targets) if either the checkout's canonical `<checkout>\.tmp` or the
effective temporary directory exceeds the 67-byte budget: shorten the checkout
or worktree path when `<checkout>\.tmp` exceeds the budget (`TERMAL_TEST_USER_TEMP`
does not move repository-local `.tmp` fixtures), or set `TERMAL_TEST_USER_TEMP`
to a shorter local directory when the temporary directory exceeds it. Launcher preflight enforces this before any stage starts (`unrun`) for
the declared Rust stages (`rust-tests`, `engram-live`, from their plan), direct `cargo` /
`cargo.exe test` (including single-command `sh`/`bash -c` invocations whose
literal command directly runs `cargo` / `cargo.exe test`), and direct or simple
`scripts/test-rust.sh` invocations with
a known checkout or absolute Windows manifest (while keeping the pre-stage
wrapper temporary-directory check on native Windows — and under WSL when
Windows Cargo is pinned via `TERMAL_TEST_CARGO` or a resolved launcher Cargo —
for other non-`-c` script-file argument forms naming `test-rust.sh`). When an
opaque, compound, shell-expanded, bare-name `PATH` lookup command (such as
`test-rust.sh` or `bash test-rust.sh` when the checkout is unknown), or an
unpinned unrecognized fallback command under WSL reaches `scripts/test-rust.sh`
on Windows or under WSL Windows Cargo interop, the shell stage can start and
run up to the wrapper, and `scripts/test-temp-root.mjs` (launched via `node.exe`
under WSL Windows Cargo interop) applies both shared
67-byte budget checks (repository-local `.tmp` and wrapper temporary directory)
to the actual expanded working directory and Cargo arguments before spawning
Cargo, recording any refusal in the stage log rather than leaving the stage
`unrun` (and leaving no Cargo exit receipt on refusal). Compile-only Cargo `--no-run` (passed as a Cargo option before `--`) skips the
repository-local `.tmp` check in launcher preflight (while statically
recognized `scripts/test-rust.sh --no-run` invocations retain the launcher's
pre-existing wrapper temporary-directory check), and skips both runtime checks
inside `scripts/test-temp-root.mjs`. Cargo help options (`-h`, `--help`, or
grouped `-qh` before `--`, either global or after `test`/`t`, never as an
option value) skip the repository-local `.tmp` check. For full `test` (not the
`t` alias), unconditional global information options (`--version`, `-V`/`-qV`,
`--list`, and `--explain <code>`, never as an option value) likewise skip the
repository-local `.tmp` check regardless of later `-Z` flags. Separately,
`-Z help` skips the repository-local `.tmp` check according to Cargo's `-Z`
precedence: the first `-Z` after `test`/`t` before `--` decides; only when no
post-subcommand `-Z` precedes `--` on full `test` (not `t`) does the first
global `-Z` apply. All of these early-exit invocations retain the
temporary-directory check for their invocation route (the wrapper
temporary-directory check for wrapper runs, or the direct temporary-directory /
explicit run-root check for direct Cargo runs). Linux `cargo`
runs and non-test commands are unaffected by the repository-local `.tmp` checkout
check (the pre-existing wrapper temporary-directory fallback still applies on
native Windows, and under WSL when Windows Cargo is pinned, to argv data
operands naming `test-rust.sh` outside recognized shell non-script forms);
`--no-run`, `-h`, `--help`, or `-Z`
passed after `--` as a libtest argument is still checked (and does not count as
a Cargo option or override a pre-`test` `-Z help`). Under WSL Windows Cargo interop, preflight also refuses an explicit
Windows checkout target (including ordered `-C` steps before an absolute
`--manifest-path`) before Cargo starts when it cannot be resolved or
canonicalized under WSL (such as an unmounted drive, inaccessible directory,
dangling link, or a drive-relative path on a drive whose working directory is
unknown); only the final checkout's canonical `.tmp` is measured against the
67-byte budget. Use a checkout on a drive mounted and accessible under WSL
(passing an absolute Windows path on a mounted drive such as `C:\...` for
explicit `cargo.exe -C` or `--manifest-path` targets, or an accessible WSL
POSIX path such as `/mnt/c/...` for `env -C`), or run on native Windows. On native Windows, a
recognized `env -C` directory operand must name an existing directory as a
Windows path (such as `C:\...` or a relative path) or an MSYS drive path
(`/c/...`); empty, missing, non-directory, or other untranslatable MSYS POSIX
paths (such as `/tmp/...`) are refused before Cargo starts. Likewise, for
recognized MSYS-mediated Cargo stages on native Windows (`env` or `sh`/`bash -c`
direct Cargo `-C`/`--manifest-path`/`-m` operands, and `scripts/test-rust.sh`
`--manifest-path`/`-m` operands), non-drive MSYS POSIX mount paths such as
`/tmp/...` that are not excluded by the effective stage `MSYS2_ARG_CONV_EXCL`
(matched against the full raw argument token after accounting for inline
assignments, `env -i`/`-u`, Bash `exec -c`, and inherited environment) are
refused before Cargo starts; pass an absolute Windows path such as `C:\...` or
an MSYS drive path such as `/c/...` instead (when excluded by effective
`MSYS2_ARG_CONV_EXCL`, ordinary Windows path resolution and budget checks apply).
Under WSL Windows
Cargo interop, recognized direct `cargo.exe test` stages (including
`env`-prefixed stages and recognized single-command `sh`/`bash -c` stages
directly executing `cargo.exe test`, rather than the separate
`scripts/test-rust.sh` wrapper path) receive forwarded Windows temporary paths
and `WSLENV` while keeping POSIX `ownerEnv` for the owner helper, and are
refused before Cargo starts if outer or inner `env`, inline shell assignments,
or Bash `exec -c` clear (`-i`/`-c`), unset (`-u`), or assign `WSLENV` or any
launcher-managed temporary variable (`TERMAL_TEST_USER_TEMP`,
`TERMAL_TEST_RUN_ROOT`, `TEMP`, `TMP`, `TMPDIR`, `NODE_COMPILE_CACHE`); set
`TERMAL_TEST_USER_TEMP` or `WSLENV` in the launcher environment instead.
Recognition of Bash extensions in shell stages is keyed strictly by the invoked
shell name without host, profile, or symlink inspection: `bash`/`bash.exe`
everywhere and Git for Windows `sh`/`sh.exe` on native Windows recognize Bash
`exec` options (`-c`, `-l`, `-a`, `--`) in single-command `-c` stages and the
closed leading startup-option prefix (`--noprofile`, `--norc`, `--login`,
`--posix`, only before short options and `--`), alongside standard short POSIX
options, `-o`/`+o`, `--noexec`, and `-c` with an optional single `--` separator
before the command string. Linux/WSL `sh` recognizes only portable `exec
cargo.exe ...` and standard POSIX options without Bash long startup flags or
Bash `exec` extensions (use `bash -c` for `exec --` or Bash startup options
under WSL; preflight provides no guarantee for Bash-extension forms invoked
through `sh` on Linux/WSL even when `/bin/sh` symlinks to Bash, nor for other
shell long options such as `--rcfile` or `--init-file`). When
provisioning an explicit `TERMAL_TEST_USER_TEMP` whose directories do not exist
yet, the nearest existing ancestor keeps lexical alias behavior (for example
macOS `/var`), while every newly created directory and the `termal`, `tests`,
and `run-*` components reject links, relative paths, and `..` traversal.

The launcher warns below **100 GiB**. A **full gate refuses to start below
50 GiB**, or when available space cannot be established, at any checked
location. Exactly 50 GiB is allowed with a warning; exactly 100 GiB needs no
warning. A refusal saves a failed run with every stage unrun and names the
capacity problem in its summary. Focused runs warn but are not blocked by this
floor. The `live` and `category` modes also warn without this full-gate floor;
`live` can compile Cargo output, so the coordinator must check its build
headroom before granting that run. Foreground and detached workers use the same check. The observation is
not a reservation: other processes can consume space after the check. There
is no supported override flag, automatic cleanup or automatic retry. An
unknown observation includes a safe reason token (never the filesystem error
message); resolve that query failure before running a full gate. A low-space
refusal is a resource condition: preserve it, arrange eligible cleanup in a
build window, then request a fresh run rather than retrying unchanged.

The Merger, or the project coordinator, removes a landed or released
worktree's `target/` in the next agreed build window, after its checks and
evidence have settled. The coordinator also sweeps these eligible worktrees
at each build-window handoff; idle build output must not be retained merely
because the worktree remains. Keep output needed for an open investigation
only with a concrete retention reason and end condition recorded on that work.

Before each removal, verify that no active claim, running check, build or
process uses that output. Resolve the repository root, worktree and target to
absolute paths; require the worktree to be inside this repository's `.tmp/`
and the target to be exactly its `target/` child. Check path-component
boundaries, not just a textual prefix. Refuse symlinks, junctions or other
reparse points in the path or anywhere beneath the deletion target. Inspect
the final resolved path before recursive deletion, and remove only that
explicit target with non-interactive filesystem operations. Never remove
the main checkout's `target/`, a running executable, active worktree output
or run evidence. Bulk deletion waits while either project's gate runs.
Leave any ineligible output untouched and report the exception to the
coordinator for a separate plan within the repository-folder safety rules.
Record the removed paths and recovered space in the tracker. The launcher
only reports capacity; it never deletes build output.

For an authorized focused check, pass an argument array after `--`:

```bash
node scripts/test-launcher.mjs focused -- node --test scripts/test-launcher.test.mjs scripts/test-launcher-registration.test.mjs scripts/test-launcher-lifecycle.test.mjs
```

For named UI test files on Windows, run Vitest's JavaScript entrypoint from
the repository root, including `--root ui` and the files' Vitest project:

```powershell
node scripts/test-launcher.mjs focused --input commit -- node ui/node_modules/vitest/vitest.mjs run --root ui --project component src/transcript-activity-slot.test.tsx src/panels/SessionActivityStrip.test.tsx
```

This form needs installed UI dependencies and a running host with direct-Node
Vitest classification. It records the registered stage as Test from its actual
argv, through the existing committed-input verification and Engram receipt
checks. A stage label cannot supply that classification. It does not add Vitest
counts to the launcher's ordinary focused Node/TAP count reader. `--root ui`
selects Vite's root; tests that themselves depend on the process working
directory can use the category route for execution in `ui/`; category runs
remain partial checks and do not earn registered Test credit.

The supported direct CLI path ends in `node_modules/vitest/vitest.mjs` and is
followed by `run`, file filters and optional `--root`, `--config`/`-c`,
`--project`, `--testNamePattern`/`-t`, `--reporter`, `--outputFile`,
`--maxWorkers` or `--testTimeout` values (separate or `=value`). Other modes,
watch/help flags and unknown options remain unclassified in a focused run.
Windows `.cmd` package-manager shims are not needed.
As with `npx vitest`, this classifies the trusted installed runner's invocation;
it does not attest the package bytes or confine the runner's configuration.
File-writing reporters should target ignored scratch (such as `.tmp/`), since
creating an untracked report makes committed input ineligible.

**Flutter and Dart.** A focused `flutter test` or `dart test` runs as an
ordinary command: the launcher adds no reporter argument and the run earns
no Test credit. The one SDK-specific behavior is how the launcher finds the
executable on Windows. `flutter` resolves to the SDK batch shim
`flutter.bat`. `dart` resolves, in each `PATH` directory in turn, to the
native `dart.exe`, and to the batch shim `dart.bat` when that directory has
no `dart.exe`; a command that names `dart.exe` directly also starts it
natively. When the executable it selects is a batch shim, the launcher starts
it through `cmd.exe` and rejects shell metacharacters in the arguments and in
the shim's path. A native `dart.exe` receives its arguments like any other
command. To register a Dart or Flutter test run, declare the command and its
JSON artifact as described in
[declared test commands](features/declared-test-commands.md).

A direct `focused -- cargo test` skips `scripts/test-rust.sh`, so unless something
sets a count libtest runs one test thread per available core, where `full` uses
`scripts/test-rust.sh`'s bounded default (`clamp(cpus / 2, 4, 12)`, or `4` on
macOS when the post-raise descriptor soft limit stays below 1024 or unknown). On
a many-core host a direct run is far harsher than a
gate: on a 144-core host one selection failed two tests at the default and passed
all of them at 4. The focused stage of `results.json` records the setting as
`testThreads`, and the summary prints it as `test threads:`. It reports only what
the launcher can see. A direct `cargo test`, or `scripts/test-rust.sh` run directly,
reports its count or that libtest chooses. Another command that runs libtest, or a
setting whose effect isn't certain, such as Cargo configuration naming
`RUST_TEST_THREADS`, reports `unknown`, so read the count from the test process. A
command that shows no sign of running libtest reports nothing. State it with any
timing or failure you report from a run. Don't set it to
get a failing test to pass: a test that only passes at a lower thread count is a
finding. The default stays as it is because failures like those only come to light
there.

To run one UI test category on its own, name it after its Vitest project (see
[UI test categories](#ui-test-categories)):

```bash
node scripts/test-launcher.mjs category ui-heavy
```

The categories are `ui-unit`, `ui-component`, `ui-heavy` and `ui-app`, read
from `CATEGORY_PROJECTS` in `ui/test-categories.ts`; an unknown or missing name
is refused before any run exists. A category run is a partial check, not the
full gate: its `request.json` and `results.json` carry a `scope` saying so,
`full` stays `false`, and the summary names that scope before its stages. A
category run uses the same Vitest configuration as the full gate, with
`--project` added.
Passing category runs never add up to a full gate. TermAl does not credit a
category run as a test check.

The full gate's Vitest stage, and a category run, record one child row per UI
project under the stage's `accounting`, taken from that same run's JSON report
(`scripts/test-categories-plan.mjs`): the files the project selects and the
ones that ran, its test counts, whether serialized projects ran their files
without overlap, and whether the projects ran in their declared order. The rows
are children of the one stage, not further stages. A project that failed, ran
nothing, left a selected file unrun or a test unfinished, or (when serialized)
ran files whose test windows overlap, a file that ran outside the plan, a file
result that is not whole (no file status, test list, test statuses or valid
times), and a report that is missing or unreadable each fail the stage, even
when Vitest exited 0; rows that cannot be established are `unknown`, never
passed. A file whose tests were all skipped has no test window and is left out
of the order and overlap checks. `ui-unit` and `ui-component` run with bounded thread-pool parallelism
(`maxWorkers` capped at `min(4, available CPUs)` and lowered by CLI
`--maxWorkers` or `--no-file-parallelism`), each in its own `groupOrder` before
`ui-heavy` and `ui-app`. `ui-heavy` is the serialized lane (and `ui-app` is
also serialized): the Vitest configuration pins both to `maxWorkers: 1` in
distinct groups of their own, refuses `VITEST_MAX_WORKERS` in the environment
because Vitest applies it across every project after config resolution, and
disables per-test and per-hook wall-clock timeouts (`testTimeout: 0`,
`hookTimeout: 0`) so results come from actual outcomes rather than artificial
deadlines. The accounting is a backstop to that: it sees only the reported
test windows, not collection or environment setup.

Name a shell explicitly when one is required. On Windows, direct `.cmd` and
`.bat` executables are rejected; use Node with the package's JavaScript CLI or
an explicit known native shell. No launcher preset installs dependencies,
builds the production UI, touches `ui/dist`, restarts a host, or accesses live
store policy.

Each run owns a unique directory below Git's `review-runs` metadata directory.
Foreground and detached launches print `RUN RUN_DIRECTORY` after the initial
request write, before registration or any stage executes, so an
interrupted host wait can still inspect or settle the run without rerunning it.
In a TermAl session, the launcher requires a versioned durable registration ACK
and an exact host query before admitted source capture, preflight, Cargo bootstrap
or stages, then prints `TRACKED RUN_ID`. A detached worker rechecks its receipt,
immutable request and host visibility before preflight. Registration failure
ends the launch with a nonzero result and an explicit error. Ambiguous lost POST
replies permit a bounded retry with the same identity; definitive refusals,
malformed replies and unconfirmed queries never admit execution.
Registration diagnostics distinguish POST/GET headers, body reads and identity
validation, retain known HTTP status through error-body read or cancellation
failure, and include a bounded host reason when available. The same operation
nonce and attempt ordinal correlate launcher and host diagnostics; the run id
and request digest identify the immutable input. Host diagnostics include phase elapsed
time, StateInner acquisition/hold time, and available fence progress/error.
The host's claim/durability allowance is 60 s. The client funds that window,
an admitted held-read overrun and delivery: 123 s ordinary, 247 s with the source pin.
Host phase traces are transient (16 completed phases and 8 lock observations,
with error JSON detail capped at 2048 bytes); launcher errors remain in the run
results. These diagnostics do not prove COMMIT, settlement or a safe restart,
and host stderr alone does not provide retained history after a lost response.
Only an invocation with none of `TERMAL_BASE_URL`, `TERMAL_SESSION_ID` and
`TERMAL_CLI` may run standalone and print `UNTRACKED RUN_ID` with a reason.
A partial context cannot downgrade to standalone. The `RUN` receipt identifies
the initial request, whose registration and admitted source_id are added later;
neither `RUN` nor `TRACKED` is a passing test result.

The host also exposes read-only `GET /api/sessions/{id}/source-owner` for a
visible native local root session. It derives the project itself and accepts
no query or body parameters. It returns `binaryPath` and `sourceVersion`.
The configured command supplies the versioned source observation. The host
validates the response for the requested root. Registration retains the
original request identity, project and session binding. Historical requests
can also contain a binary digest and version. Executable identity is no
longer measured or compared. A source command failure or invalid observation
leaves the source identity unavailable.

The source command's v1 response includes a required `source_id`. A complete
current measurement has `commit`, `tree` and `git_delta`. The latter contains
the producer's `sha256`, `dirty` flag and the selected `gitlinks`, in UTF-8
path order. Each gitlink has `path` and the required nullable fields
`head_pin`, `index_pin` and `checkout_head`. An indexed link needs a
checkout. Off-pin, changed or locally dirty selected links make the
observation dirty. The launcher never computes a source digest.

Stored values containing `commit`, `tree`, `submodules` and `changes` remain
readable in that format and retain their owner's order and distinct change
records. Neither format may be combined with fields of the other.
An unavailable measurement has `source_id: null`, never a partial value.

The ignored Rust test
`source_owner_live_shared_fixtures_preserve_complete_producer_identity` runs the
real pinned owner through the host adapter against the producer's shared
`sourceCases` and `createSourceFixture` library. Set
`TERMAL_TEST_LIVE_ENGRAM_BINARY` to the candidate's absolute path, and `TERMAL_TEST_SOURCE_FIXTURES`
to an absolute module exported from that same owner candidate's
`scripts/source-input-fixtures.mjs`. Keep that module and fixture scratch inside
the TermAl repository. The test honors the owner's platform skips, creates
repository-local disposable roots and compares the root ids, selected
gitlink pins and cleanliness supplied by the current fixture. Existing
per-file fixtures still compare the complete supplied `fixture.sourceId`.
The test prints actual producer identities with their case names.
The first measurement consumes the same validated source observation that
establishes the pin's source schema, rather than issuing a second full read.
It retains that invocation's root and observation time; a separate GET or later
capture cannot relabel it as fresh evidence. Subsequent measurements reuse only
the executable path and perform a fresh source capture. Each observation has its
own production deadline for the source command and response parsing. An expired
caller cannot admit new work; an admitted observation gets at least sixty seconds.
The fixture factory returns its result and exit status directly. Run this test
only in an authorized focused slot; it is not part of the default FULL suite.
Each measurement prints bounded operation timings and its remaining budget.
The separately ignored
`source_owner_live_child_fixture_reports_observation_costs` test uses the same
module and binary path to create exactly one fresh `child-dirty`
fixture through the owner's factory. It measures the first and subsequent
observations once each against that fixture's complete expected identity. This
is a new measurement, not recovery of a missing failed fixture or its timings.
There is no failed-capture retry, producer timeout change or performance
threshold. Both tests retain their actual fixture parent on panic through the
existing test-root retention mechanism and print its path for investigation;
successful fixtures are removed normally.

The host's `engram_source_id_until` takes the configured executable path, an
already-authorized root and the caller's absolute deadline. It returns
the complete typed value, including local changes, after bounded execution and strict parsing. A single admitted plan retains the
absolute phase deadlines through queues and nested helpers; it is not floored
again at each nesting level. An admitted source measurement gets at least 60 s plus process delivery, and existing longer deadlines remain.
The source command omits `--timeout-ms`, letting either owner use its supported default.
Before the Engram sync, the source owner's own default is 30 s; TermAl no longer
imposes a source limit and waits at least 60 s plus overhead.
This does not claim a 60 s end-to-end owner limit before the sync.
Source deadlines derive from `scripts/source-id-budget-ms.json` and the shared
operation/delivery pair in `scripts/engram-call-budget-ms.json`.
Calls still pending after ten seconds log an operation-named warning without
aborting or resending. Launcher source reads are asynchronous so this diagnostic
can run while the owner process is working.
Outer process delivery adds 2 s and metadata HTTP adds 5 s. Pinned registration
funds source measurement and the separate 60 s host claim/durability stage,
with the admitted held-read overrun and client delivery allowance described above. Native opening
likewise funds the 124 s metadata plan and reserves 60 s for authority work.
Reclamation has a 60 s read pass within a 130 s disposition allowance counted
from the pass's start, including the read and its admitted overrun;
its scheduling cadence and retry hints remain independent of these limits.
JSON is limited to one MiB, with one trailing LF allowed outside that limit.
Unavailable, incoherent, oversized or late input is an error with no fallback.
Equality compares every field of this object, excluding the envelope's
root path, status and provenance metadata. This addition does not switch
the launcher or credit consumers, rewrite stored records, add a watcher,
or change the launcher's current clean-commit policy. The host and owner
changes are integrated together before this extended response is used.

For an approved independent clone, create or select a local project for that
clone **on the runner's host**, and start the native runner session in that
project. Registration checks the session's configured project Git common
directory against both the run directory and the launcher's request root.
Changing only the command's working directory to a second clone leaves the
session bound to the original project and is refused before a stage starts.
Sharing a Git remote URL does not authorize another clone. Keep the native
session's inherited `TERMAL_*` context; do not substitute a Central session's
identity or weaken the run-directory guard.

A mismatched project binding surfaces as HTTP 400, `test run directory is
outside this project's run directories`, in `validate_target_directory`.
For example, a session bound to an outer repository cannot register a run in
an independent clone nested under that repository: the clone has a separate
Git common directory. Select the clone's own local project and native session.
Other invalid or redirected paths can produce the same refusal; the message
alone does not identify which binding or path was wrong.

This is origin-host registration, not remote verification credit. The origin
host's index and on-host wait can see the run. A coordinator can also register
a wait using `host:<origin host UUID>::<native run id>`; a bare id remains local
and never searches other hosts. Both hosts must support native completion
observations over their existing authenticated relay, and both projects need
the same logical project key already validated by their Engram connection.
The wait needs neither a local run directory nor a preissued job or mailbox
request. Missing registration, project association or native terminal facts
remain pending; a remote path or raw `results.json` cannot supply a success.
The origin retains the completion only through its existing registration and
positively correlated native execution settlement. These remote observations
are explicitly uncredited; remote verification admission is a separate contract.

Keep the existing completion mailbox notice through `--notify` to a different
coordinator as the fallback for older hosts or unavailable completion delivery
(see [detached gate delivery](#detached-gate-delivery)).
Keep the runner's original inherited `TERMAL_SESSION_ID`; do not create a
registration on another host or relaunch the run to make it appear in that index.

`request.json` records the exact plan and complete admitted `sourceId`, plus
`detached` and the creating process's `creatorPid`, which TermAl's test-run
index reads (see [test runs](features/test-runs.md)); `results.json` records
actual process exits, explicit unrun stages, timestamps,
and full log paths. Terminal JSON replacement is atomic for concurrent readers
on the same filesystem; it is not a claim of power-loss or crash durability.
On Windows a replacement cannot happen while a reader holds the file open, so
it waits for the reader within a 2 s budget, retrying only the rename of the
complete temporary file, and fails with the original error once the budget is
spent.
Diagnostic extraction is bounded and does not decide success. A missing
terminal result is `UNKNOWN`, never a pass. Source drift before execution
stops the command. Post-run drift or unavailability prevents a passing run;
actual command failures keep their outcome and exit code. `execution.lock`
prevents rerunning the same plan.

Old artifacts retain their recorded fingerprints as attributed history.
New review and launcher input verification use the complete Engram
`source_id`. A historical fingerprint supplies no evidence for a new
`source_id` comparison.

<a id="detached-gate-delivery"></a>

An existing root worker may deliver completion to a different coordinator:

```bash
node scripts/test-launcher.mjs full --detach --notify COORDINATOR_SESSION_ID
```

The worker must inherit its genuine `TERMAL_SESSION_ID`, absolute `TERMAL_CLI`,
and host connection environment. Self-send and identity changes are rejected.
After the `STARTED` receipt, end the turn and wait for the genuine mailbox wake;
do not poll status, tail logs, or launch a watcher. Completion is saved before
notification. Recover without rerunning tests with:

```bash
node scripts/test-launcher.mjs summary RUN_DIRECTORY
node scripts/test-launcher.mjs notify RUN_DIRECTORY
```

`notify` reuses the saved message and stable idempotency key. It never executes
the test stages again.

If the worker dies after `STARTED`, no completion arrives. Nothing watches for
that. Settle such a run on request with:

```bash
node scripts/test-launcher.mjs recover RUN_DIRECTORY
```

For a run with a worker PID, `recover` requires proof that the recorded worker
has exited. It rereads the result under `recovery.lock` and preserves any
terminal result. Otherwise it records a failed, interrupted run. A stage that
was running has an unknown outcome. No stage runs again. A failed write for
this case can be retried. A coordinator may settle and read this run. Only
the owning session can send the completion under the run's original key.
Repeating `recover` after settlement never resends a delivered completion.

Without a worker PID, only the original owner can recover a registered,
detached `focused` plain run in its original directory. This covers a launcher
that exited after registration but before worker admission. Recovery requires
proof the creator exited, an intact initial request and result, and confirmation
of the saved registration by the host. It exclusively creates `execution.lock`
to exclude even a late worker, confirms the registration again and records a
failed, interrupted run with every stage `unrun`. Plain earns no verification.

An existing `execution.lock`, even an empty one, prevents this recovery.
If the final write fails after recovery acquires the lock, the outcome stays
`UNKNOWN`. No completion is sent and retry cannot take over the lock. Keep
the evidence intact. Until the host confirms the matching terminal result
and cleanup of any owned commands, another session's new bound check in this
worktree can receive HTTP 409. A failed run with `unresolved` cleanup still
protects the worktree because a child process may be writing there.
Use a disjoint worktree if the evidence is missing or uncertain.
[Host architecture](features/host-architecture.md#84-launcher-recovery-is-a-declaration-about-a-run)
describes how a recovered run is recorded in the proposed execution record.

For any owned command, recovery refuses while its recorded process owner may
be alive and cleaning up. On Windows this includes both the Node guardian and
the PowerShell job owner. Once the recorded owners have exited, recovery
normally imports the nonce-matched cleanup ledger when available. A missing
ledger normally leaves cleanup `unresolved`.

On POSIX, a detached plain focused worker can die after starting a probe or
command and before recording its owner PID. For these runs, `recover` checks
each possible start against the original owner request and the final process
group cleanup record, including probes missing from older results. If proof
is incomplete or conflicting, the run stays `UNKNOWN` with no completion
sent. Retry `recover` on the same directory once cleanup is confirmed. Keep
the evidence intact and use another worktree if cleanup remains uncertain.

Recovery never converts an interrupted test into a pass or
reruns it. Older runs with unowned commands can still have a child that
outlived their launcher; their raw logs need not be final after recovery.
If the Windows guardian exits after admission and the native cleanup ledger
is unavailable, the launcher leaves the run recoverable. Run `recover` once
the recorded native owner has exited.
If an unrelated process has reused the recorded PID, `recover` keeps
refusing and the run stays `UNKNOWN`. Leave the run directory and locks
intact and start a new run. Use a disjoint worktree if the host still
protects the original checkout for a registered detached plain focused worker.

For a run with a recorded worker PID, if a killed `recover` left a stale
`recovery.lock`, first confirm that no recovery of that run is in progress.
Only then remove that stale `recovery.lock` and retry `recover`. Never remove
`execution.lock`. It permanently prevents a second execution.

When a command is launched through TermAl's native Windows terminal or bounded
reader with confirmed job membership, the host owns a kill-on-close job and
ends its members after observing root exit. An `unavailable` launch can run
without that job. This host containment is separate from the launcher's
command owner described below. `recover` itself never kills a
process or creates ownership retroactively.
See [Windows command containment](features/windows-command-containment.md) for
the reported status, packaged-process limits and retained-handle fixture proof.

### Command ownership, stall notices and cancellation

Every workload stage, UI setup command, and toolchain or required-binary probe
has a separate process owner. On Windows, a detached Node
guardian starts built-in Windows PowerShell without detaching that shell.
Windows PowerShell cannot initialize reliably under DETACHED_PROCESS; the
guardian preserves independent lifetime while its ordinary child can run.
PowerShell loads the checked-in C# owner and creates the command atomically in
a non-breakaway, kill-on-close job, with an explicit inherited-handle list.
It resumes the command only after attachment. Failure to establish that job
refuses execution; there is no uncontained fallback. PowerShell compiler
scratch uses a per-owner unique directory under the helper checkout's
`.tmp/ow/`, independently of linked-worktree run-directory depth. Its absolute
path is limited to 200 characters to leave room for generated compiler names;
a longer helper checkout is refused with a diagnostic. Existing `.tmp` and
`ow` components must be real directories canonically inside the helper checkout;
redirecting junctions or symlinks are refused before allocation. The guardian
rechecks those components before cleanup, then removes
the scratch after PowerShell exits and records removal or retention in the
bootstrap breadcrumbs. If the guardian itself is killed, scratch may remain
for worktree cleanup. The command retains the caller's environment.
No package or toolchain is installed. This requires Windows
PowerShell and permission to load its C# helper; restricted environments that
forbid that helper receive a failed run rather than partial containment.
The guardian records its PowerShell child PID as well as its own. If the
launcher dies, the guardian forwards private-pipe EOF and drains closed output
until native cleanup publishes its ledger. If the guardian itself dies,
Node's private job closes its PowerShell child, closing the strict job handle.
Bootstrap breadcrumbs alongside the owner request identify shell entry,
compilation, native entry and ledger publication; a silent shell exit cannot
be mistaken for command execution.

On macOS and Linux the separate Node owner uses a dedicated command process
group. A descendant that deliberately leaves that group is outside this POSIX
boundary; Windows descendants cannot request job breakaway. Neither platform
enumerates processes by executable name. The unrelated processes of another
run are never termination targets.
This owns descendants created in the command's process tree, not work started
through an external service such as WMI, a scheduler or the service manager.
The POSIX boundary also depends on its guardian staying alive: killing that
guardian itself (for example by SIGKILL or the OOM killer) can leave its group
alive. Windows job-close containment also covers guardian death. A POSIX host
without a working orphan reaper may retain zombies; a still-visible group is
conservatively reported unresolved, never assumed reaped.

Ctrl-C/SIGINT or SIGTERM requests shutdown during an owned command. A forced launcher exit
(including a runner deadline that terminates it) closes the owner's private
control channel, so its owner also shuts down the tree. Teardown is idempotent
and observes termination for at most five seconds. Windows confirms
zero active job members; POSIX checks its process group. The final immutable
`focused.log.owner-result.json` records the command PID, trigger, ownership
kind and `reaped` or `unresolved` cleanup. Its PID list is a best-effort job
snapshot on Windows and the command root only on POSIX, not a census of all
descendants. Job inventory failure cannot skip termination. A failure or
missing proof is never a pass. This adds no deadline to a test: the cleanup
budget starts only after interruption or command exit. A normal command exit
also ends any descendants it left behind.
The bounded summary exposes cleanup, owner exit diagnostics and the latest
stall observation. Bootstrap failures retain the owner's native exit code,
signal and bounded stderr even when no final cleanup ledger was written.
Cancellation observed before spawning the owner starts no command; an interrupt
during native bootstrap can race command creation, but still requires owned
cleanup and can never become a passing result.
The CLI installs these signal handlers only during the owned command phase.
Before or after that phase, signals retain their ordinary termination behavior;
recovery can then settle any missing terminal result without rerunning it.
On Windows, buffered bootstrap cancellation is checked directly on the private
pipe before creation and again before resuming a created command; it does not
depend on scheduling a background reader task.

While an owned command runs, stdout and stderr still go directly to its log.
The launcher checks the log's byte count once per second. Fifteen minutes
without new bytes produces a `STALLED` notice naming the run, stage, command
PID, inactivity duration and log path, and saves the observation on that stage
of `results.json`. This is output inactivity, not a diagnosis of the command.
It applies to a quiet build as well as a quiet test. New output records
`resumed` and starts a new inactivity interval; one notice is emitted per
quiet episode. Tests control the clock rather than waiting fifteen minutes.

Use `--notify COORDINATOR_SESSION_ID` on an invocation to send each
stall notice to that coordinator too. Without a notification target, the
durable observation and foreground holder notice remain available. A notice
uses a separate idempotency key and a bounded notification attempt; it never
consumes the eventual completion key. A stall is advisory. It never sets a
failure deadline, reruns a stage, or declares a result.

For a new detached FULL launched by Codex through the local Windows TermAl
host, `STARTED` confirms worker readiness. The host can confirm private
cancellation as soon as it has matched the original invocation's `RUN`
line, including when that line arrives with the completed tool output. The
original session can then request a stop without a key:

```sh
node scripts/test-launcher.mjs cancel --stalled RUN_DIRECTORY
```

The host keeps the signing key in memory for that registered attempt. The
stop command must be observed in the same native session instance. Compaction
or a later turn in that instance preserves custody. A host restart or session
replacement clears access to the key. If the original launch cannot be
confirmed, the stop command reports why private cancellation is unavailable.
A stop request only asks the worker to act.
Use the worker's `CANCELLED` result to confirm that it reaped the stalled
command and its descendants. A cancelled run cannot verify a FULL gate.

In the existing key-based modes the launcher prints `CANCEL_KEY` in the
launching session's output. Set `TERMAL_LAUNCHER_CANCEL_KEY` privately in the
cancelling command's environment and run one of the following on the same host:

```sh
node scripts/test-launcher.mjs cancel RUN_DIRECTORY
node scripts/test-launcher.mjs cancel --stalled RUN_DIRECTORY
```

Treat the key as authority to cancel that run. Keep it out of the run directory,
shared logs, and command arguments. A command's children receive no key, and
the run directory holds only the key digest and the signed cancellation request.

The second form requires a recorded `STALLED` episode that is still current.
Before acting, the owning launcher checks the episode and that its log has
gained no bytes. A resumed command or a different stage invalidates that
request. The first form is an explicit operator stop independent of output
activity.
Both forms ask the existing launcher to close its owned command tree without
PID lookup. Registration and source observation have their own bounded
timeouts. A request posted during the pre-execution source observation is
recorded after that observation returns or reaches its timeout, before any
workload or detached readiness receipt. The stalled form applies to the owned
commands with log progress observations. If its target command already settled
without interruption, the launcher keeps that outcome and continues any
remaining stages.

A successful request only means it was posted. Inspect `summary`
or wait for the registered terminal result. A late stop preserves an already
settled command outcome that decides the run. Confirmed teardown is recorded as
`CANCELLED` with nonzero exit and no test credit. A cancelled FULL can still
contain a completed Node or Rust test failure. Check the stage results and
investigate that failure even if the cancellation summary omits the prompt.
If teardown is unresolved, the artifact records an interrupted failure
with unresolved cleanup. Use
`recover` only after the launcher and command owner have exited. Runs started
before this control was available cannot be cancelled through it.
The 15-second notification budget includes its process-owner bootstrap; a
failed attempt is recorded and reported without an automatic retry. Failure to
save a progress observation is reported to the holder without crashing the
launcher; that quiet episode remains eligible for a later observation.
Resume delivery is retried on later polls even without further output, so a
failed resume save cannot suppress the next quiet episode.

The lifecycle fixtures stay under this checkout's `.tmp/launcher-lifecycle`
to keep agent-created files inside the repository even when an outer runner
uses a system temporary root. Passing fixtures are removed by the repository
helper; failed fixtures are retained for the holder's process audit and causal
investigation, outside the managed run-root sweep. On Windows both launcher
SIGTERM and SIGKILL fixtures use native process termination; they do not prove
delivery of a POSIX signal. Unix additionally registers a real SIGINT case and
asserts that both catchable signals pass through the launcher's abort handler.
Those checks require a Unix run for native evidence. Injected POSIX state-machine checks cover IPC and
cleanup-budget failures and do not establish native Unix process behavior.

If an admitted worker cannot save its terminal result, for example because
`results.json` cannot be replaced, it sends one best-effort `UNKNOWN` notice
under the separate key `termal-tests:RUN_ID:runner-error`. That notice points to
`summary` and `recover`, and leaves the run's own completion key unused for the
settled result. While `results.json` itself cannot be written, `recover` fails
the same way and the run stays `UNKNOWN`. If the terminal result was already
saved and only a later step failed, the worker sends the run's normal
completion instead. Neither `notify` nor `recover` sends a completion for a run
whose request failed validation.

When a run fails, `results.json`, the compact summary, and any mailbox
completion contain an `INVESTIGATION REQUIRED` handoff. That handoff does not
claim the launcher can diagnose arbitrary code; it makes the agent-owned next
step explicit.

A failed gate is an investigation trigger, not permission to retry until green.
Preserve the original run and logs, state falsifiable hypotheses, use focused
discriminating diagnostics, and classify the cause as product, test/runner, or
environment/resource. Fix confirmed in-scope test or runner defects without
another user approval round trip. A later pass is validation of the fix; it is
not by itself a diagnosis or closure of the original failure. Never automate
retry/repair/reviewer loops, weaken or ignore tests, inflate timeouts, or change
product semantics to obtain green. Escalate when the evidence requires product
behavior changes, destructive or external actions, missing authority, or a
genuine blocker.

The operator-run disposable Engram suite takes an absolute Engram executable path:

```bash
node scripts/test-launcher.mjs live --engram-binary C:/absolute/engram.exe
```

The worker passes the selected executable to the disposable live suite. New invocations reject the retired `--engram-sha256` option before registration. Historical requests can still be read.

The whole suite includes the cross-project launcher row in the
[ordinary evaluation matrix](engineering/ordinary-evaluation-matrix.md).
Before running the whole suite or selecting that row, set these process
environment variables from the reviewed Engram source manifest:

- `TERMAL_TEST_ENGRAM_LAUNCHER_ROOT`: an absolute local Engram source repository.
- `TERMAL_TEST_ENGRAM_LAUNCHER_COMMIT`: its exact full 40-hex source commit.

The row clones that source into its disposable fixture and uses Engram's own
maintained launcher. It never edits the source repository. These inputs are
separate from executable selection; the row checks them and records them in its
`MATRIX_ENGRAM_LAUNCHER_SOURCE` output. Missing inputs fail the row. Other named
rows do not require them. They are not additional launcher CLI flags or entries
in `results.json`.

Live stages always pass `--nocapture` to libtest so passing-test provenance and
diagnostics survive in `engram-live.log`, including the matrix's actual check,
evaluation, completion and source-attribution records. The launcher still
returns a bounded summary while retaining the complete stage log.

To run only some of the live tests with the same program, name them after `--`:

```bash
node scripts/test-launcher.mjs live --engram-binary C:/absolute/engram.exe -- tests::engram_host_adapter::root_recovery_live::named_root_completion_live::recovered_claim_check_in_a_newly_named_root_completes_without_an_edit
```

Each name is the test's full libtest path, as `cargo test --bin termal --
--ignored --list` prints it. The live suite's tests sit in nested modules, so
no module prefix is assumed. A name must lie inside the `root_recovery_live`
module. A malformed or repeated name is refused before any run directory
exists. The named tests run with `--ignored --exact --test-threads=1 --nocapture`,
after the same verification as the whole suite. The stage passes only when libtest
reports a result for every named test and its counts cover exactly those tests.
A name that matches nothing fails the run, which names the tests that did not
run, so a filter never passes having run no tests. The request, results and
summary (`live tests: …`) record the names. With no names the stage runs the
whole suite exactly as before. The host recognizes a live run only in the
foreground: a detached `live` run is not credited.

The Rust wrapper raises the inherited Unix file-descriptor soft limit toward
4096 and computes a bounded default for `RUST_TEST_THREADS`: `4` on macOS when
the post-raise descriptor soft limit remains below 1024 (or unknown), and
otherwise `clamp(cpus / 2, 4, 12)` based on detected logical CPUs (falling back
to `4` if CPU probing fails). This prevents FD-heavy SQLite, HTTP, and runtime
fixtures from exhausting macOS's common 256-descriptor default while utilizing
multi-core hosts without unbounded concurrency on 100+ core machines. Set
`TERMAL_TEST_FD_LIMIT` or `TERMAL_TEST_THREADS` to
positive integers to override those defaults; existing `RUST_TEST_THREADS` is
also honored when `TERMAL_TEST_THREADS` is unset. On WSL, a checkout under a
mounted Windows drive uses `cargo.exe` by default so the gate matches the
Windows application's path semantics; the diagnostic names the selected Cargo
and notes that the Unix descriptor limit cannot apply to that Win32 process.
Set `TERMAL_TEST_CARGO` to an executable name or path to force a different
toolchain. Extra arguments are passed through to `cargo test`, for example:

```bash
scripts/test-rust.sh mailboxes::tests
```

The wrapper's `TERMAL_TEST_FD_LIMIT` is a **test-harness** policy, not the
application's `TERMAL_NOFILE_LIMIT` startup policy. The latter defaults to 8192,
caps overrides at 1,048,576, and is inherited by newly spawned agent runtimes.
See [runtime descriptor capacity](architecture.md#process-descriptor-capacity)
and the [shared Codex app-server](features/shared-codex-app-server.md#descriptor-capacity).
The `process_limits::tests::nofile_` Rust filter exercises injected limit reads/writes,
environment selection and diagnostics on every platform, including Windows;
it never changes the test process's real resource limit or environment.
That proves policy, not a native macOS syscall or live app-server capacity.

The wrapper requires Node.js (the version in `.nvmrc`) on `PATH`, including
`node.exe` when WSL launches Windows Cargo. Node owns the temporary run directory,
redirects `TMP`/`TEMP`/`TMPDIR` into the product's `termal/tests/run-*` folder,
and cleans up its owned run directory after a successful command exits.
Cleanup removes remaining files with the directory and reports any removal
error with its path and OS error. The command's exit code determines the test
outcome, and failed runs are retained for diagnosis. Stale marked runs are
swept only after the recorded processes have exited and the age threshold has
passed.

Direct `cargo test` and `cargo check` do not require Node. Direct tests use the
Rust product-temp helper where adopted, but bypass the wrapper's environment
containment and marked-run sweep; use the wrapper for the full
gate while raw temp call sites are still being converted. Both Node and Rust
helpers require absolute paths without `..` components. A manually supplied
`TERMAL_TEST_RUN_ROOT` must be a direct `run-*` child of the product tests folder.
Paths are normalized lexically, not canonicalized through filesystem aliases;
product and run directory components must not be symlinks or junctions.

The full gate's `node-helper-tests` stage runs the maintained suites listed
in `helperTestFiles` in `scripts/test-launcher.mjs` on the gate host.

The launcher's own tests (`scripts/test-launcher.test.mjs`,
`scripts/test-launcher-registration.test.mjs`, and
`scripts/test-launcher-lifecycle.test.mjs`) wait for the
processes they start by events: an exit or close, a readiness message, or a
barrier file. No deadline decides whether one passed, so a slow host makes them
slower, not failed. A fixture stage that appends to a file waits the same way
for a process that holds the file open without write sharing, as a scanner may
on Windows. A hang in any helper test is surfaced by one liveness
guard, the runner's per-test timeout (`--test-timeout`, set by
`HELPER_TEST_HANG_GUARD_MS` in `scripts/test-launcher.mjs`). It is sized as a
hang detector, not a performance bound: 600 s, over
13 times the slowest helper test measured on a loaded gate host (about 45 s,
2026-10-09). A timeout does not stop what the hung test started, so
`--test-force-exit` ends each test process once its tests have finished; the
fixture processes waiting on a barrier see their owner gone and exit too, and
the stage ends with the failure instead of waiting on them. A product process
stuck outside a barrier is not stopped and outlives the stage. Force-exit also
means a passing test that leaks a handle no longer keeps its suite running, so
leak detection needs its own check. The gate runs these suites on the gate host's
Node (`.nvmrc`), whose runner these rules were checked against.

A launcher test the guard stops is reported as `hung: <test>`, and a failed one
as `failed: <test>`. Either keeps its fixture directory, with its worker logs,
and names its path on stderr, so a slow worker and a hung one can be told apart
(`scripts/test-fixture-cleanup.mjs`); a passing test removes it. The other
helper suites still remove their fixtures unconditionally. Under the launcher
(`full` or `focused`), every stage receives a launcher-provisioned
`TERMAL_TEST_USER_TEMP` and a unique `TERMAL_TEST_RUN_ROOT` (`run-*` folder),
so concurrent runs stay isolated, a passing run removes its launcher-owned
`run-*` folder, and a failing run retains it for diagnosis. A direct standalone
`node --test` invocation outside the launcher writes kept fixture directories
into `termal/tests` (or an explicit `TERMAL_TEST_RUN_ROOT`). Retained run
directories survive the current run, but not indefinitely: every launch of the
Rust wrapper and every launcher run that allocates its own `run-*` directory
sweeps the product test folder, removing a direct entry once it is 48 hours old,
and a marked `run-*` folder once it is that old and its recorded processes have
exited, at most 64 entries per launch (an explicit caller-owned
`TERMAL_TEST_RUN_ROOT` is marked live while its launcher run is active so
concurrent sweeps do not remove it). Copy the logs elsewhere, for example to
`.evidence/`, if they must outlive that. A Node older than `.nvmrc` may lack the
test context's `error`, and then reports a hang as `failed`.

The Vitest resource preflight itself uses three fixed CPU samples and the median,
so one scheduler spike does not reject a gate while sustained starvation still
fails before frontend tests start. Windows reports process CPU availability
without presenting its unsupported load-average value as real system load.

### Rust panic journal

libtest keeps a test's panic output in memory and prints it when the test
finishes. When a second panic during unwinding aborts the test process (on
Windows, exit code `0xc0000409`), that output is lost with the process, and so
is the name of the test that started it. So the launcher gives every command in
a run two variables:

- `RUST_BACKTRACE=1`, unless the caller already set `RUST_BACKTRACE` (in any
  case on Windows). With it, the launcher also sets `RUST_LIB_BACKTRACE=0`,
  unless the caller set that one. That is std's "panic backtraces only"
  pairing: without it, every `anyhow` error would also capture a stack, under
  std's process-wide backtrace lock.
- `TERMAL_TEST_PANIC_JOURNAL`, the run directory's `rust-panics.jsonl`, also
  recorded as `panicJournal` in `results.json`.

When that variable is set, the test binary installs a panic hook once, as it
loads (`src/test_support/panic_journal.rs`). For each panic the hook appends two JSON
lines, joined by process id and sequence number:
1. The panic line: time, message, location and a backtrace.
2. The thread line: the thread's name. libtest names a test's thread after the
   test.

Reading the thread's name is the one step that can still fail fatally, so the
panic line is on disk before it. The hook writes straight to the file, outside
libtest's capture, and then hands the panic to the hook before it, so libtest's
own report is unchanged. Without the variable, nothing is installed or written.

A Rust stage ends abnormally when its test process did not exit as a pass or an
ordinary libtest failure.
- Through cargo: cargo itself exits 101 either way, so the launcher reads
  cargo's `process didn't exit successfully: …` line for a test binary (under
  `deps/`) whose status is not 101, or a signal. A build script's failure does
  not count.
- A command that runs the test binary directly: it crashed (a signal, or a
  Windows status code such as `0xc0000409`) and the run's journal exists.

For such a stage, the run summary prints the journal's path and its last three
panics, each with its thread and the first lines of its backtrace. The full
records stay in the file. Panics that tests provoke on purpose are recorded
too, but they are listed only after an abnormal end.

The journal's own regression (`src/tests/test_panic_journal.rs`) crashes a child
copy of the test binary on purpose, in the test's temporary directory, so a core
file never lands in the repository. On Windows and macOS the operating system
may still record a crash report for it outside the repository.

When `scripts/test-rust.sh` runs `cargo.exe` through WSL interop,
the wrapper does not forward the journal or backtrace settings. After an
abort the summary says no panic was recorded.

### Per-test durations

The full gate names every test that took 2 seconds or longer, so slow tests
are found and repaired instead of failing under load. The 2 s figure is a
repair-report budget. It never decides whether a stage passed, and no timeout
is raised to meet it. Two stages write a machine-readable duration artifact
into the run directory beside their human log:

- `vitest` adds Vitest's JSON reporter beside its default one and writes
  `vitest-durations.json`;
- `node-helper-tests` keeps Node's `spec` output in its log and adds
  `scripts/node-test-duration-reporter.mjs`, which writes the runner's test
  events to `node-helper-tests-durations.jsonl`.

After each of those stages, `results.json` records a `durations` report:

- how many tests were measured, and how many had no duration;
- the tests at or above the budget, with file, full name and state (failed
  and timed out are kept distinct from passed);
- the files whose test time reached 10 seconds.

Both lists keep at most 200 entries each, the slowest first, with exact totals
beside them. Names and paths are kept to one line of at most 300 characters,
so `results.json` stays within the size the host reads. The artifact keeps
every test.

The durations are the runners' own figures, and the summary says so. A
test's time includes its own per-test hooks (`beforeEach` and `afterEach`),
but not import or environment time. A file's time is the runner's file figure
and is never divided among tests: for Vitest, it runs from its first test's
start to its last test's end, with the hooks between them included. A skipped
or todo test is not counted. The summary lists at most ten such tests and five
such files per stage, each artifact path on its own line, and the artifact
holds the rest.

`rust-tests` reports its per-test durations as unavailable, because stable
libtest prints none; only the stage time is recorded. A missing or malformed
artifact is reported as `missing` or `unreadable`, never as a pass or a
failure. The report logic is in `scripts/test-durations.mjs`.

### Credit for a background or detached gate

A full gate takes longer than a Claude tool call may run (10 minutes), so a
session that needs the gate as evidence for an Engram item it holds launches
it in the background, in the item's named source root, with committed input:

```bash
pushd "C:\path\to\worktree" && node scripts/test-launcher.mjs full --input commit
```

with the Bash tool's background mode, then ends the turn. A runtime that can
notify a coordinator may launch it with `--detach` instead.

Credit comes only from registered verification. A run registered with committed
input, automatically or with explicit `--input commit` ([committed-input runs](#ordinary-committed-input-runs---input-commit))
in the claim's named source root, on the exact store, that ends with terminal
results and an eligible committed-input record (`input: commit <sha> clean;
eligible`), is sent to Engram with `verification_record` over the session's
work session, and Engram decides credit from that record. A run without that
registration, or whose record is not eligible, earns no credit, whatever its
stages say. Only a root session holding the claim can name its root; a
delegated session is measured in its workdir and has no named root.

Credit rests on the host tracking the run from its start, so a finished run is
never registered afterwards and a passed run is not rerun only for credit: a
run that was registered and bound gets its record without a rerun. While the
record's route is held (the initiating session is gone, the project has no
Engram connection, or its store is not the registration's) or its send fails
transiently or without a definite answer, it stays pending and the same
frozen record is sent once the route is back, under the same key.

A registered run also stays pending if the current Engram connection
definitively refuses it with the structured field `claim_live` or
`root_bound`. Before resending, TermAl checks that the original initiating
session again holds the live claim for the same work and run and that
the original workspace is bound at the registered generation or later.
Engram adjudicates the claim's fence history, planning revision and naming
history against the frozen source and result. No tests need to run again.
The same pending run can resume after a host restart if its session,
registration and artifacts survive. If Engram's reply to a resend is lost,
TermAl can replay the unchanged request to recover an existing receipt.
A resend stopped before dispatch returns to the binding wait after TermAl
confirms that wait was saved. A crash or an unconfirmed rollback leaves
delivery uncertain. TermAl confirms the durable replay state before sending
the unchanged request again.
Other definitive refusals and previously recorded terminal refusals stay final.

A committed-input run that was not registered for credit at its start gets
none, and its `summary` says why with the correction, register at start with
`--input commit` in the claim's named root. It had no TermAl host or session,
or the host bound it to no claim the session holds (`verification: none; not
registered at start for credit:`; the host's registration view, `GET
/api/test-runs/RUN_ID?view=registration`, reports `bound`, whether the
registration it serves, live or retained, bound the run to work, never which
work; a host built before it reports nothing, and the line is then not
printed), or its registration was refused or could not be confirmed, in which
case no tests ran (`verification: none; no tests ran:`); one whose durability
was still pending was not confirmed and the host may still hold it, so credit
needs a new run. When the cause was a project
Engram store that stayed in repair through the registration wait, that line
names the store instead and gives the same correction for once it is ready. A
run whose worker could not confirm its request or registration before
readiness says that no tests ran, with the same correction; its error begins
with that correction, so the summary says it even when the request or results
can no longer be read, and a detached launch's refusal ends with the line.
A launch stopped or killed while it was registering records no outcome; its
`summary` says that no tests ran and that its registration was never recorded
as complete, with the same correction, and does not claim the host refused it.
A committed launch killed between its two first records leaves only its
request; when that request passes its own checks, its `summary` says the same.
A plain request left alone has no summary.
Whether the run took committed input comes from its own creation records,
then from a request that passed validation, never from one that failed it.
The run directory lives under Git metadata and only the launcher writes it, so
a deliberate rewrite of the run's own files during startup is outside the
launcher's trust boundary and deliberately unchanged: it can only change which
explanation is printed, never grant credit. When the worker cannot save its
failure result, its error names the cause, the run directory, the failed save
and, for committed input, the correction. A
committed-input launch (explicit, or automatic until it selects plain input)
refused before it has a run directory and its first records has no `summary`,
so the refusal itself ends with the correction: a selected request with no
host, a malformed or partial host identity, unavailable, refused or malformed
source-owner metadata, an unusable Engram source binary setting, no Git run
directory, a failure to write the run's first records, or a `--notify` launch
with no TermAl host at all. A refusal at
registration ends with it too, and names the run directory; when the run's
failure result could not be saved, the refusal says so, since its `summary`
then cannot. A hostless run on a remote runner shows the first line by
design: it was never meant to earn host credit. A plain-input run says why on
its `input: plain` line instead. Usage errors keep their own diagnostic and
are deliberately unchanged, since no run was attempted and the fix is to the
command line, not to registration: a `--notify` misuse in a valid host context
(self-send, a session other than the inherited one, a missing or relative
`TERMAL_CLI`), an unsupported input, and a selected request outside full or
focused mode. A `category` launch whose catalog, `ui/test-categories.ts`,
cannot be read or parsed keeps its own diagnostic too: it is refused before
any run is attempted, as on earlier launchers, and the fix is to the
repository's catalog, not to registration. A launch that is interrupted
(SIGINT or SIGTERM) or killed before its first record, request.json, is in
place is deliberately unchanged as well: nothing was registered and the stop
came from outside the launcher (the user, a supervisor or the host), so there
is nothing to explain or correct. Stopped before its run directory was made
(during the source-owner lookup or automatic input selection), it leaves
nothing on disk; stopped after, it may leave an empty run directory or a
temporary request file, which has no summary and which no later launch
reads. It leaves no registration that a later launch must clear. A launch
made right after it may be refused with HTTP 429 while the host's
source-owner probes are busy, with the interrupted probe or with another
session's, since the host serves at most two source-owner metadata requests
at once. That refusal comes before any run directory, so it leaves no
per-run artifact or registration; the launching session reports it to its
coordinator.

A terminal verification refusal is stored beside the run in
`engram-verification-record-state.json`. The launcher `summary` shows that
refusal separately from the native test verdict, as `verification: rejected:`
with Engram's refusal code and, for a refusal of the `claim` field, fixed
host text naming its causes and correction; Engram's own message and reason
are never shown. A passing test can therefore still have a
rejected verification record. The same file also mirrors a record that
Engram answered. The `summary` reports it as `verification: settled;
Engram record(s) ID...; run outcome OUTCOME` once the host settled it, or
as `verification: received, not yet settled; …` before that. The host's own
record stays the authority; the file beside the run only mirrors it, and the
host writes a settled copy again while the run directory exists. The
authoritative read-only route to a run's record ids and outcome is
`GET /api/test-runs/{id}?view=verification`, for example
`curl -s "$TERMAL_BASE_URL/api/test-runs/RUN_ID?view=verification"` from a
session. It answers `{ "runId", "verificationRecord" }` from the host's own
record, live or retained, without reading the run's files, so it is right
whatever the run directory holds or accepts. `verificationRecord` has
`state` (`settled`, `received`, `unassociated`, `pending`, `rejected` or
`refusedByHost`), `recordIds`, `runOutcome` and `detail` for a refusal, a
retained binding retry or an unassociated record. It is null while the host
holds no answer for the run. An unknown run is 404. The full detail
(`GET /api/test-runs/{id}`) also carries it as `detail.verificationRecord`
when the run's files can be read.

`unassociated` is final. Engram received the run's records, but no launch
observation of the initiating session can carry them any longer, so the host
settles nothing from them and grants no host check credit. `detail` names the
reason. The host decides this only from the launch observations of that
session in the run's worktree, never on a timer:
- An original launcher that can still report output keeps the receipt held
  through parsing its result, including after monitoring stops. A provider
  start awaiting its command description can still identify the launcher.
- A background launch stays open until its provider reports completion. A
  stopped or replaced runtime can no longer report for that launch.
- Once output processing ends without a matching artifact and no eligible
  launch remains, the receipt becomes final.

A run wait ends on it with an `unassociated; …` line, and the launcher
summary reports `verification: unassociated; …`.

A run wait in `any` mode resumes as soon as one of its runs settles. Its
first prompt names each run's record the host already holds. It follows a
run's open record for a run the index shows as passed or failed, and for a
run whose verdict is unknown (its directory removed, say) only when a record
of it may be in flight: received by Engram, built by this host, or being
sent again; a run reported unknown because its registered files could not
be read is not followed either. A run the index does not yet show as finished
is reported as `NOT SETTLED YET` and is not followed: if its record settles later, the run
owner's next prompt names it, not this wait. A followed record ends the
wait with one more prompt once it settles, is refused, or is left pending
for a reason the host names. A passed or failed run whose results cannot be
read at the resume is followed, never holding the other runs back.

Both the run command and each check command have Engram's 8192 UTF-8 byte
limit; a longer command is reported as
`verification_command_too_long`, with its field and byte count. Commands and
their fingerprints are preserved, and a terminal refusal is not resent.
Engram refuses a record whose claim, fence or run moved after registration
(field `claim`). The usual cause is a claim that lapsed and was taken again,
which gives it a new fence, but Engram refuses the same way for a claim that
lapsed and was not taken again, for a claim whose handoff is pending, and for
a claim or run that moved without a lapse. That refusal's detail names these
causes: the claim was recovered under a new fence before the record was sent,
or it lapsed, a handoff of it was pending, or the claim or its run moved after
registration. It adds the correction: keep the claim live until the record
lands, and offer no handoff of it until then.

Retained Commit-format verification bodies are retired locally before any
route read or send, with `legacy_source_input_retired`. Their original bytes remain readable;
the local disposition does not determine any earlier producer outcome. Existing
receipts remain readable without converting the body to a current identity or
creating new legacy producer observations.

### Check dispositions for acceptance evaluation

An explicit fresh acceptance request can record
[`retiredCheckDispositions`](features/engram-host-adapter.md#acceptance-evaluation)
to disclose acknowledged checks on a retired root. The original checks remain
visible as context.

If Engram terminally refused the verification record of the newest applicable
passing run on the current named root, use
`rejectedCheckDisposition: { "runId": "test-…", "reason": "…" }`
in `termal_evaluate_acceptance`. TermAl must hold the rejection on the original
registration for the claim. It verifies that the run passed eligibly on the
clean current HEAD using the body Engram refused. For an older refusal, the
host compares the original terminal files on disk with the digest it kept
in the launch observation. An original commit-format record stays in that
format. The evaluation uses the independently measured current source.
A missing or unreadable file prevents disclosure.
If a newer matching registered run is unfinished, wait for its terminal result
before requesting this disposition. For a requester
using a retained named root, it checks Engram's root sighting before writing
the disclosure. It records an attributed disclosure and checks the input
again after reading a fresh evidence cut. A pending record, a local refusal,
or a rejection written only beside the run cannot use this route.

The evaluator sees this run as context only. Bound criteria still require a
passing registered verification record. The disposition applies only to
this request and cannot be combined with `reuseDelegationId`. It neither
resends the rejected record nor changes the run.

A committed-input registration in a named root reads that exact claim's
current held association before it publishes the registration. A same-claim
handoff can retain the original name: the current holder's held read must prove
the same work, claim and recovery run against the canonical bound naming proof.
The original namer, naming time and generation remain unchanged, as do earlier
registrations. The original namer's identity is not authority for the launching
session. When a complete held-claims list proves the launching session no
longer holds an earlier retained name it created on that worktree (for example
after handoff, completion or release), launcher registration resolves to the
session's single live held named claim on that worktree rather than refusing as
ambiguous; when two or more held (or omitted/uncertain) claims match,
registration refuses with the known conflicting identities and only an
applicable remedy, without guessing. When the launching session has no own
retained name on that worktree, a complete reply proving it holds no matching
claim leaves its launch unbound and ineligible for claim-bound credit, as
before; retained own names with no live held claim, and uncertain or
inconsistent authority, still refuse registration.
An unavailable Engram service or an unavailable selected claim refuses the
launch before tests start; a
changed claim fence requires naming the root again. This read shares the
registration's sixty-second claim/durability budget. Replay keeps the original
association and does not read the claim again. Automatic selection does not
downgrade or retry a refused committed registration. Its error preserves the
cause and suggests renewing the claim or naming the root again, or explicitly
choosing `--input plain` for a run without verification credit. A runner with no
matching named root stays unbound; it does not read a held claim for that absent
binding and earns no claim-bound verification credit.

A project Engram store in repair is the one held-read refusal the launcher
waits out. Engram reports it with the typed code `work_projection_invalid` or
`projection_repair_required`, which the host's shared classifier
(`src/engram/host_adapter/store_transient.rs`) recognises. The host then refuses with HTTP
503 and the body code `engram_store_transient`, before it records anything.
The launcher prints each wait as a `registration waiting:` line and sends the
unchanged request again. It pauses 10 s, 20 s and 40 s, then 60 s each time,
for at most 15 minutes of pauses in all. No stage starts while it waits. If the
store is ready within that bound, the run registers once and runs as usual.
Otherwise the run ends before any stage with a named refusal: the store stayed
in repair, no tests started, rerun once the store is ready. Every other
held-read failure keeps its named refusal (HTTP 502) and is not resent.

TermAl still carries such a launch past the turn as local custody, and says
before the next prompt when a launch is not carried or a carried one is
dropped: a launch joined to another command, a `--detach` launch that failed,
a launch less than two minutes after an unmatched one in the same worktree, a
launch with no named root or in another worktree, a write TermAl can observe
reaching the worktree while the run is going, a released claim or a renamed
or cleared root, or six hours without an ended run. That custody is not
verification: it adds no credit and settles nothing at a later turn. While the
run is going, a command the holding session runs in that worktree counts as a
write unless the session is a Claude session and the command only reads (such
as `git status`, `git diff`, or `node scripts/test-launcher.mjs summary
RUN_DIRECTORY` from the repository root). A host restart during the run loses
the carry, and TermAl says so after it. An acceptance evaluation requested
before the run's record is sent is judged without it, and Engram marks it
stale when the record lands, so request it after the record is sent. The full
rules are in
[the Engram host adapter's carried background gates](features/engram-host-adapter.md#carried-background-gates).

The watcher omits `Modify(Any)` and metadata-only notifications whose path
currently identifies a plain directory, with readable, non-link ancestors.
Windows can emit these for directory attributes or security metadata without
changing a child file. This is not a `.claude` exclusion: child-file events,
creation, deletion, rename, unknown events and unreadable or linked paths
remain observable for UI file-change awareness and active-turn summaries.
Workspace watcher events do not fence carried checks, withhold registered
closing baselines, or veto test credit: source agreement relies solely on
comparing the complete before and after `source_id` (an edit restored before
the closing capture leaves matching complete `source_id` values and is not
vetoed by the watcher, while differing before/after `source_id` values still
refuse credit).

One gate is no longer recorded for the other items of a commit that lands
several items: TermAl sends no `verification_bind` for them, so each item
needs its own registered run. See [batch full gates](features/batch-full-gates.md).

### Which stages count as tests

Another project can run its own copy of the test launcher, with its own
stages. The rule, agreed with the Engram project's coordinator, applies to a
full gate in the foreground and carried alike:

A full-gate stage counts as a test stage when the run's request record gives
it `kind` `test`. When no stage in the request record has a `kind`, the
stages named `rust-tests` and `vitest` count instead. A run whose request
record gives kinds but marks no stage `test` is not credited. A full gate is
credited as a passed test check only when every requested stage passed with
exit 0 and at least one test stage is among them. A full gate that failed,
and whose request record has a test stage, is recorded as a failed test
check for that run, whichever stage failed, so it stays visible as the
newest check. In the foreground the host reads the request record from the
run directory the launcher names; a carried run is judged from the request
record the host already reads.

TermAl's own launcher writes no kinds, so its `rust-tests` and `vitest`
stages are its test stages. Engram's writes a kind for every stage, and its
`rust`, `freeze`, `mcp`, `control` and `parity` stages are `test`. In the
foreground, the launcher names its run directory in its summary's
`results: PATH` line: the request record is the `request.json` beside that
`results.json`. A summary with no such line gets TermAl's two names. A
failed full gate whose request record has no test stage is still recorded
as failed, as every failed gate was before this rule: a failure can only add
a block, never let an older pass stand. A focused run is outside this rule
and has its own, below; the stage name `focused` is reserved for it, so a
full gate's stage of that name is never a test stage.

A launcher run that never reached a stage tested nothing, so its failure is
no test's, whatever its mode. A launcher that refuses before its run starts,
as when its registration is aborted, prints only `FAIL launcher: …` and exits
1. With neither the run's verdict `PASS|FAIL RUN exit=CODE` nor a stage line
`NAME: passed|failed` in its output, its check ends with outcome Unknown, in
the one-call form and the plain form alike. A run refused before its first
stage after its summary was printed, such as by the disk-capacity floor above,
prints `FAIL RUN exit=1`, but its own `results.json` records it failed with
every stage unrun. In the foreground, when the summary's first verdict names
the run whose `results.json` its `results:` line names, its check ends
Unknown. A carried run like that is dropped, never recorded. A
run that failed at any stage, its first included, is still recorded failed.

Registered verification classifies focused stages from their actual runner
argv. The stage label `focused` alone no longer selects Test: an unsupported
command produces an explicit unclassified-stage refusal. The declared native
route uses the original host-observed declaration and artifact. A generic
focused launcher registration cannot adopt a declaration or a later artifact
as that execution's evidence.

The exact focused argv `node scripts/check-doc-links.mjs`, with no arguments,
is a registered Lint check. It checks the relative links and anchors of every
Markdown file Git tracks in the repository, inside and outside `docs/`;
untracked and ignored files are not sources. Run it from the named root with
`node scripts/test-launcher.mjs focused --input commit -- node scripts/check-doc-links.mjs`.
Both passing and failing outcomes are recorded as Lint; it creates no Test
observation or Test/Build credit. No declaration or test artifact is needed.
The launcher's resolved Node executable path (including `node.exe` on Windows)
is accepted. Script-path variants, shell wrappers, renamed scripts and extra
arguments are not this route. This requires a host build that implements this classification.

The existing committed-input evaluation admission accepts an acknowledged,
passing Lint-only record on the current clean named commit. It still requires
the original binding, source, body/digest and host-observed receipt; a failed
or unacknowledged record cannot admit the evaluation. This does not satisfy
a criterion bound to Test verification, and requesting evaluation does not
create an acknowledgement.

A successful arbitrary command, such as `node scripts/check-doc-links-renamed.mjs`,
has no native classification. Once its registered generic run is terminal
and has no frozen verification body or held receipt,
the sender retains a distinct local-unclassified disposition on its original
registration and mirrors it as `rejected` with reason `unclassified_stages`
beside the run, and
queues a bounded notice for the original requester. `summary RUN_DIRECTORY`
shows the refusal and the recognized-command or declared-native remedy.
If writing that mirror fails, the sender retries with its existing bounded
backoff. Notice publication is tracked separately, so a mirror-only retry
does not queue duplicate notices. An absent run directory or deleted requester
ends that presentation work. After reload the sender repairs surviving run
artifacts and queues the original requester's notice at most once per process;
this presentation work never reopens producer delivery.
TermAl builds and sends no verification record for that run: waiting or
repeating an evaluation request cannot make Engram acknowledge it. Evaluation refuses
with `verification_record_unclassified_stages` and names the unsupported
classification instead of asking the holder to wait for receipt. This
decision uses the host's retained local disposition, or reads the run's
request and terminal results directly before the sender first examines it;
it does not depend on the progress file being present. In either case,
requesting evaluation does not prepare or send a record.

Other documentation checkers have no classification merely because they read
Markdown. Do not label them as tests or builds. Apart from the exact Lint
route above, supported routes are actual recognized test/build commands, or a real
test using [declared native verification](features/declared-test-commands.md#native-verification).
The latter needs a committed `termal-tests.toml` entry, the exact declared
command as the first tool action of a fresh turn, and a supported TRX or
Dart test artifact, along with the native source and authority checks.
Adding a declaration does not convert an old generic launcher run into
that execution or supply its missing record. Supporting an honest additional
check class requires a producer/consumer verification contract; it is not
enabled by changing a stage label.

A focused run, `node scripts/test-launcher.mjs focused -- COMMAND ARG...`,
is a test check only when its wrapped command is itself one (a `cargo test`
or a bounded native `node --test`, not a build or a `--no-run`). Its exit status alone says nothing about how
many tests ran, so the launcher reads the wrapped runner's own result lines,
cargo's `test result:` lines summed across test binaries or one complete,
coherent native Node TAP/spec totals block, records them
on the focused stage of `results.json` as `tests` (`passed`, `failed`,
`ignored`), and prints them in its summary as `tests: passed=N failed=M
ignored=K` beside the source_id boundary comparison. A runner it does not recognise gets
no counts. A focused run earns credit only as registered verification with
committed input, selected automatically or with `--input commit` as above;
otherwise the host reports it as
an uncredited check, and reports it passed only from that run's own
`results.json`, found through the summary's `results:` line under the same
checks as a full gate's request record: the summary's own verdict, its first
`PASS RUN exit=0` line, names that same run; the run and its focused stage
passed with exit 0; and the counts show at least one test passed and none
failed. Counts printed in the summary but missing from the record earn
nothing, and a `results:` line printed later in a stage's diagnostics cannot
lend another run's counts. A failing focused run is recorded as failed, as
before. With `focused --detach`, the launcher exit reports startup. A registered
committed-input run sends the worker’s verification at completion. The host
uses the original command and the reported run directory to associate that
verification. In a POSIX shell (`bash`, `sh`, or `zsh`), unquoted leading
`CARGO_TARGET_DIR`, `TMPDIR`, `TMP`, and `TEMP` overrides before direct
`node scripts/test-launcher.mjs focused ... --detach` invocations stay within
this recognized launch boundary; other environment overrides and outer wrappers
(such as Python or `env`) stay unassociated, never bind printed locator text,
and surface early notices in the session transcript and next-prompt feedback at
command exit and in `termal_resume_after_test_runs` wait creation `notices`
distinguishing registration from host verification credit. If Codex reuses both the item ID and the launcher command in a later
turn, a delayed completion can name the later turn. In that case the host waits
for the same run directory in the later command’s streamed output and completion.
Check the run summary for its settlement status. A passing focused run
is reported like the plain test command it wraps, never as a full gate. The
host side takes effect once a host built with it is running, that is after
the next TermAl restart. Native Node recognition and unsupported-form feedback
also require that updated running host; declarations alone cannot add them.

Native Node focused checks additionally match owner, repository root, exact
inner argv, execution interval, native terminal exit and equal complete
admitted/before/after source_id values through the same local artifact validator
as focused Build.
Missing, partial, duplicate or inconsistent totals are not reported as passed;
skipped/TODO tests are ignored rather than executed passes, and cancellation
counts as failure. Valid matching failing evidence reports a failed test;
missing or mismatched evidence remains unknown, never a summary-text rescue.
The bounded Node grammar supports TAP/spec reporters, name/skip patterns,
positive concurrency/timeout values and test files; watch, help, eval and
arbitrary inner scripts are not native Test forms. An unsupported foreground
focused command receives a command-identifying notice that no Test record will
follow. Ordinary unrelated Node commands receive no launcher-specific notice;
recognized Build commands retain their separate Build lifecycle.

### Quoted test filters

A quoted pipe in a test filter qualifies only on an unwrapped command whose
runtime dialect is known. Currently that is Claude's Bash tool, whose reader
supplies Bash provenance; single, double and mixed quotes use that Bash
argument reading, including the test in the supported one-call form. Codex
and ACP observations do not establish a dialect. A `bash -c`, `pwsh -Command`
or `cmd /c` wrapper containing a pipe remains ineligible, even when its text
looks quoted: an outer shell or wrapper may transform those quotes. Unknown
runtime lines also remain ineligible. A `.cmd` or `.bat` program
(case-insensitive, including a
path-qualified runner) never qualifies: `cmd.exe` can parse the literal pipe
again. Bare or executable `npm`, `pnpm`, `yarn`, and `npx` also stay ineligible
because their downstream script shell or shim is not established by Bash
provenance. The same restriction applies to the wrapped runner after a
test launcher's `focused --`. A native `cargo`/`cargo.exe` or the supported
Node test invocation keeps its quoted-filter behavior. No PATH resolution,
package-manager version, or script-shell configuration is inferred here.
The parsed argv is retained through recognition, placement and verification;
focused Node evidence still needs
its matching owner, argv, interval and input artifacts and cannot fall back to
generic stage/count text. Full gates with a qualified pipe argument are not
carried, and a detached completion must match its started invocation.
This bounded form refuses any `$`, `&`, `;`, `<`, `>`, backtick, CR or LF
anywhere in the command, including inside quotes. It also refuses unquoted
`*`, `?`, `[`, `]`, `{`, `}`, `(`, `)`, `^`, and word-leading `~` or `@`,
escaped unquoted pipes, incomplete escapes and unterminated quotes. Thus
filters such as `'a$|b$'` and `'a;b|c'` do not qualify. Real pipelines and
unsupported ANSI-C/locale quotes remain refused. Use supported
repeated filter flags or separate independent commands where this bounded
form does not apply. This requires a host containing the recognition change.
See the [host adapter's test evidence contract](features/engram-host-adapter.md#test-evidence).

## Backend Testing Guidelines

Prefer focused Rust tests in `src/tests.rs` for:

- pure parsers and normalizers
- path validation and canonicalization
- persistence projections
- API route behavior through `tower::ServiceExt`
- remote proxy edge cases
- terminal stream framing, cancellation, truncation, and 429 behavior

Backend tests should avoid starting real agents. Use test HTTP listeners,
temporary directories, injected remote configs, and helper state builders
instead.

Some tests expect different text depending on the test directory's path,
and each branch asserts its exact text: the Engram one-call tests
(`src/tests/engram_one_call_checks.rs`) offer the form `pushd "DIR" && TEST`
only for a path the form can name, and advise a `cd` only into a path TermAl
follows one into. Each such test runs once per kind of path, set by a suffix
of its fixture's label, which becomes part of the project's path: plain,
` (x)` (the form names nothing there) and ` $x` (TermAl follows no `cd`
there). A default run takes the ` (x)` and ` $x` branches on any host, as
`the_unreadable_path_kinds_reach_their_branches_on_any_host` checks. The plain kind can
only add to the host's temp path, so it takes the branch where the form can
name the path, which credits a one-call line end to end, only where that
temp path, as resolved, is one the form can name: ASCII letters, digits,
spaces and `_ . - /`, as a default temp directory usually is. On a host
whose temp path is not (a non-ASCII user name, for example), a default run
passes without that branch; to run it there, point the product test temp at
a plain directory inside the repository, given as a native absolute path:

```bash
TERMAL_TEST_USER_TEMP="$(node -p "require('path').resolve('.tmp/plain')")" \
  node scripts/test-launcher.mjs focused -- cargo test --bin termal one_call
```

The repository's own path must then be plain too. The suite does not
require a plain path, since a precondition on the host would make it a
lottery.

## Frontend Testing Guidelines

Prefer pure TypeScript tests for reducers and helpers:

- workspace tree/tab operations
- path display and validation
- state revision adoption
- live delta application
- session model option normalization
- remote config normalization

Use React Testing Library when the regression depends on rendered behavior:

- keyboard navigation
- combobox selection
- focus management
- scroll behavior
- panel-specific user flows
- stale file and conflict recovery actions
- terminal streaming UI

Keep integration tests focused. The main `App.test.tsx` harness is valuable but
expensive; prefer extracting pure helpers or testing a panel directly when that
captures the bug.

### UI test categories

`ui/test-categories.ts` places every UI test file in exactly one of four Vitest
projects, which run strictly in this order (`groupOrder` 1 through 4):

- `unit`: a `*.test.ts` file that needs no DOM (explicit list), running in a
  node environment with a lightweight node-only setup file (`src/test-setup-node.ts`)
  and bounded parallel workers (`serialized: false`);
- `component`: every other `*.test.tsx`, plus the `*.test.ts` files listed as
  needing the DOM, running in jsdom with bounded parallel workers
  (`serialized: false`);
- `heavy`: a component file with a test at or above 2 s in measured runs, with
  real-time sensitivity, or that exercises the virtualizer and measurement
  lifecycle (explicit list, each with a reason and its resource tags:
  `cpu-heavy` for measured duration, `wall-clock` for real-time waits), pinned
  to one file at a time (`serialized: true`, `maxWorkers: 1`);
- `app`: a file that renders the whole App (explicit list), pinned to one file
  at a time (`serialized: true`, `maxWorkers: 1`).

The `unit` project runs in a node environment, with no DOM. A unit file whose
run reaches a DOM global node lacks, such as `document` or `window`, itself or
through a module it imports, fails and belongs in the list of files that need
the DOM. Two cases are not caught that way. Browser storage is one, because
`ui/src/test-setup-node.ts` (also imported by `ui/src/test-setup.ts`) supplies
in-memory `localStorage` and `sessionStorage` in every project. Code behind a
`typeof window` or similar check is the other, because it takes its non-DOM
branch. The other three projects run in jsdom. Each project has its own
`sequence.groupOrder`, starting at 1. Vitest 4 runs a one-worker, isolated
project with groupOrder 0 after every ordered group, so 0 would put it last.

Add a new `*.test.ts` file to the unit list, the list of files that need the
DOM, or the `app` list. Use `app` for tests that render the whole App.

The full gate's per-project accounting reports a failure if a UI test file
belongs to no project or to more than one. The runtime test in
`ui/src/test-categories.test.ts` verifies that Vitest runs the unit project
without `document` or `window`.

## Known Coverage Gaps

The active follow-up list lives in Engram. Use the `engram` `next` tool for
currently unblocked work and `ls` for the wider open inventory.
Coverage and type-surface improvements are tracked there alongside their
priority and dependencies.

Current gaps:

- multi-commit session scroll pinning needs a render-level regression test
- one settled-scroll integration test should assert the explicit `minAttempts`
  floor more directly
- the exported `isScrollContainerAtBottom` helper needs either deletion or a
  comment explaining why the dead export is intentional
- `setAppTestHooksForTests` should either be tree-shaken from production or
  documented as non-sensitive test-only surface
- `AppTestHooks` should be exported for cleaner test typing
- `resolveSettledScrollMinimumAttempts(0)` needs a small edge assertion

## What Not To Test

- Do not test full external agent CLIs in normal unit suites.
- Do not depend on a user's real `~/.termal` directory.
- Do not require network access for default tests.
- Do not make frontend tests depend on real Monaco layout measurements unless
  the test is explicitly about Monaco integration.
- Do not add broad snapshots of the whole app; assert the behavioral contract
  being protected.
