# Feature Brief: Shared Codex App-Server

This document describes how TermAl talks to Codex, and the identity model that
everything in this area depends on. It is the hardest subsystem in the codebase to
reason about; most of the bugs here have been subtle races or wrong invariants, so
this brief leads with the mental model and the pitfalls rather than a call graph.

Primary implementation:

- `src/codex/` — spawn/attach, the writer loop, thread-setup + parking, waiters
- `src/codex/thread_recovery.rs` — definitive lost-rollout recovery on resume
- `src/codex/events.rs` — inbound event routing and per-session state mutation
- `src/runtime/mod.rs` — `SharedCodexSessionState`, `CodexRuntimeCommand`, the type defs
- `src/session/runtime.rs` — `SharedCodexRuntime`, `RuntimeToken`, detach
- `src/state/boot.rs` — `import_discovered_codex_threads` (boot-time discovery)
- `src/session/lifecycle.rs` — `kill_session` (removal + rediscovery suppression)

Related briefs: [agent-delegation-sessions.md](./agent-delegation-sessions.md),
[sqlite-session-storage.md](./sqlite-session-storage.md). Architecture overview:
[../architecture.md](../architecture.md).

The supported app-server schema, typed text events, and catalog-only Fast
dispatch contract are pinned in
[Current Agent Integration Contracts](current-agent-contracts.md#codex-typed-events-and-catalog-only-fast-dispatch).

## Discovery and previously persisted ghost sessions

Boot discovery reads only the pinned Codex `state_5.sqlite` schema described in
[the current external contract](current-agent-contracts.md#codex-thread-database-discovery).
Shared-runtime and ordinary user homes are current sources, not alternate
schema versions. Native subagent and validated TermAl delegation-bootstrap
threads are excluded before the import limit.

The removed boot-time ghost-pruner is not a migration service. Discovery
filtering prevents new child-thread imports, but does **not** retroactively
delete ghost sessions already saved in TermAl. Those entries require deliberate
manual removal through the normal session-deletion UI after checking their
identity; the audit never edits a running server's database. This preserves
user-owned saved sessions rather than inferring deletion authority from a
later discovery result.

## The one fact everything follows from

**Codex does not run one process per chat. One long-lived Codex process hosts the
local sessions of each app-server profile** (the "shared app-server";
remote-proxied sessions run on their own remote backend's app-server, and the handle
lives on that backend's `AppState`). TermAl attaches many logical sessions to it and
multiplexes JSON-RPC over a single stdio pipe:
`thread/start` / `thread/resume` open a conversation thread, `turn/start` runs a turn.

Because the process is shared and long-lived, **its identity cannot answer
per-session questions**. That single fact is the source of nearly every bug in this
area.

On Windows, new delegated WorkspaceWrite threads use a dedicated process and
`shared-app-server-workspace-write` home. Its process PATH excludes directories
containing `pwsh`, selecting Windows PowerShell 5.1 without changing the user's
PATH, sandbox or approval policy. Read-only reviewers keep their separate
`shared-app-server-read-only` process, so a worker process exit does not retire
reviewers. Root WorkspaceWrite sessions keep the default profile.
Tools found only through an excluded folder, including a shared `WindowsApps`
shim folder, are also absent from this process's PATH. This affects both filtered
profiles; it does not alter the user's PATH.

An existing thread remains pinned to its recorded home, including after restart;
the new profile does not move old worker threads. Dedicated homes are excluded
from default-home startup discovery, which cannot resume their threads. Persisted
TermAl session records retain each thread's profile for ordinary resumption.
Every writable Windows Codex child receives shell guidance, including Reviewer
and Explorer modes using a writable worktree policy. The brief names PowerShell
5.1's rejection of `&&` and `||`; commands are not translated silently, and native
parser errors remain visible. It also warns against writing source through
PowerShell text cmdlets or redirection: their encoding defaults can corrupt
non-ASCII bytes or change BOMs while exiting successfully. Children read through
native Git or rg, edit with `apply_patch` or native tools that preserve the file's
encoding, and inspect `git diff` for unintended encoding changes. This is guidance,
not an encoding enforcement mechanism. See
[Windows Codex writable children](./agent-delegation-sessions.md#windows-codex-writable-children)
for the delegation boundary.

## Delegation-owned app-servers

A delegation child (a session with a parent delegation) does not attach to the
shared server of its profile. Its first turn launches an app-server of its own
through the same launch path, profile and Codex home, so `thread/resume`,
`thread/archive` and restart recovery are unchanged. Root sessions stay on the
shared servers. Each owned server costs about one fresh app-server (about
135-330 MB resident) plus its code-mode host (35-62 MB) per live delegation,
measured on Windows and Linux hosts in 2026-11.

The server owns its process tree for its whole life:

- On Windows it is launched suspended into a kill-on-close job, as every
  app-server is; descendants cannot leave the job, and the job closes when the
  server ends.
- On Linux it runs under a keeper (`codex/keeper.rs`): TermAl starts its own
  executable as `termal __codex-keeper <control fd> <app-server argv>`, in a
  session of its own, and the keeper starts the app-server. The keeper is a
  child subreaper, so every process the app-server starts re-parents to the
  keeper when its own parent exits, however it detached; Codex's shell tools
  call `setsid`, so neither a session nor a process group can name them.
- On other Unix hosts it leads a session of its own.

When the last handle to the server drops (after the completed child's
archive settles, or when a cancelled, stopped or deleted child's runtime is
removed), a worker off every lock ends the tree. A release that cannot run
(its worker fails to start, or its ticket is dropped before publication) ends
the server explicitly, since its barrier keeps a handle for a later retry; that
retry goes to the shared server of the same Codex home.

The worker that ends trees belongs to the state and is started before the
first owned launch, so ending a server never depends on creating a thread.
Each profile's Codex home is seeded on the first owned launch and reused by
later ones, as the shared server's own launch seeds it.

On Linux the keeper ends the tree in two cases: the app-server exits by
itself (a crash, an OOM kill), or the keeper's control pipe closes. TermAl
holds the pipe's only write end and never writes to it; ending the server
closes it, and so does TermAl's own exit, so a delegation's tree never
outlives TermAl either. On a closed pipe the keeper kills the app-server.
Then, as long as it has any child left, it kills all its children and reaps
one. A process whose parent ends re-parents to the keeper, so every
descendant becomes its child in turn, and the keeper exits once it has none.
It names its children from its own threads' `children` lists in `/proc`
(from each process's parent pid where the kernel lacks those lists) and
signals only its own unreaped children, whose pids cannot be reused. It does
so only when `/proc` numbers processes as the keeper's own system calls do:
`NStgid` in `/proc/self/status` must list exactly one pid, its own. Where
that fails, no delegation server is started, so no tree exists that could
not be ended: TermAl checks before it launches the keeper, and the
delegation fails at once with a result that names the PID-namespace
reason; the keeper checks again before it starts the app-server. Only a
host whose `/proc` belongs to an ancestor PID namespace is refused; a
container with its own `/proc` mount passes, and so do the Linux hosts
TermAl runs on. The app-server has
`PR_SET_PDEATHSIG` set to `SIGKILL`, so even a keeper killed outright takes
its server with it. A `SIGTERM`, `SIGINT` or `SIGHUP` sent to the keeper is
forwarded to the app-server. TermAl sends a Codex app-server no signal of its
own; a Stop or an interrupt travels as JSON-RPC on the wire, which the
app-server inherits from the keeper unchanged. The keeper leaves with the
app-server's exit code, or by the signal that ended it, so TermAl sees the
server's real end. It keeps only stderr open for its own diagnostics, which
reach TermAl's log with the server's. The subreaper flag is set on the
keeper alone, never on TermAl, so no other session's orphans are adopted.

The worker that ends a tree on Linux waits up to 30 seconds for the keeper
after the pipe closes. A keeper still running then is reported and left to
finish, never killed, and the runtime's waiter reaps it whenever it exits.
A child the kernel holds in uninterruptible sleep cannot be ended until it
leaves that state, and it holds the keeper in its drain until then. Only
the keeper, a subreaper, can end that child's descendants when it does, so
killing the keeper would let them outlive the delegation. Ending them
earlier, while their parent is still stuck, is not done yet. Nothing waits
on the worker: completion, cancellation and the session's state never wait
for a keeper to finish. A delegation's server is owned from the moment it
starts, before its runtime threads, and stays known as owned until the
process TermAl holds for it, the keeper on Linux, has exited, as its
runtime's waiter observes. Every TermAl path that would kill the
process it holds for a Codex runtime outright either never reaches a
delegation's own server or ends it through its owner instead: the stdin
watchdog's fallback does so even when the ending has already begun, and a
watchdog that cannot start ends a just-started server the same way. So the
keeper always runs its ending.

Other Unix hosts, macOS included, end only the server itself: no raw pid or
process group is signalled, because the server's waiter may reap it at any
moment, and macOS has no subreaper. A descendant that called `setsid` there
outlives the delegation. On Windows ending the server closes its
kill-on-close job, which ends its descendants, and so does a server that
exits by itself. When a server exits, its waiter tells the server's stdin
writer so that it ends too, with its stdin watchdog and pipe, without writing
to a pipe a surviving descendant may still hold.

The server's stdout activity is registered with it, so the busy-versus-wedged
checks of a request that times out see an owned server's output as they do a
shared server's. Session-scoped thread actions (fork, compact, rollback,
unarchive and archive probes) still go to the profile's shared server, and so
does a model-catalog refresh for a delegation child that has no runtime: it
attaches nothing, so it starts no app-server of the child's own.

Without this, a reviewer's stalled tool (for example a verifier whose child
blocks on stdin) kept running under the shared server long after the
delegation completed, holding CPU, memory and the review checkout.

## Descriptor capacity

The shared app-server and all its tools inherit TermAl's Unix soft file limit
at process creation. TermAl raises it early toward 8192; `TERMAL_NOFILE_LIMIT`
selects another positive target, capped at 1,048,576. The existing soft limit
is never lowered, and the hard and macOS kernel ceilings still apply. An
unmet request is diagnosed and does not prevent startup. Existing child
processes are not modified; a later override requires a full TermAl restart.

See [the runtime policy](../architecture.md#process-descriptor-capacity) for
best-achievable fallback and diagnostics, and [the test-harness policy](../test.md)
for `TERMAL_TEST_FD_LIMIT`. Raising the test wrapper's limit cannot repair an
already-running app-server. Windows runtime limit behavior is unchanged.

## Shared CODEX_HOME and MCP configuration

The shared app-server runs with a writable, TermAl-owned `CODEX_HOME` at
`~/.termal/codex-home/shared-app-server`. When TermAl starts that process it seeds
the directory from the user's ordinary Codex home (normally `~/.codex`), including
`config.toml`. The seed also regenerates `AGENTS.md`: the user's source
instructions remain first, followed by one marked TermAl-managed section that
teaches the environment-only coordination CLI receive/reply/acknowledge loop.
Refreshing an already managed home replaces that section rather than appending
duplicates. Changes to source files therefore propagate when the shared app-server
is next spawned and its home is seeded; they are not a live-config channel into an
already-running process.

TermAl-managed Codex sign-in for these homes, through `/login` and `/logout`, is
described in [Codex Account Sign-In](./codex-account-login.md).

At every `thread/start` and `thread/resume`, TermAl reads `[mcp_servers]` from that
seeded `config.toml` and passes the merged table in the thread-level `config`.
User-defined servers are preserved. TermAl then overlays its owned
`termal-delegation` entry and the optional `engram` entry, so those two names always
use TermAl's descriptors if the user configuration contains a collision. A missing
or malformed seeded file is diagnosed on stderr and falls back to the TermAl-owned
entries; it never prevents thread setup.

The shared app-server process itself has inherited `TERMAL_SESSION_ID`,
`TERMAL_BASE_URL`, `TERMAL_CLI`, `ENGRAM_HOME`, `ENGRAM_ACTOR_ID`,
`ENGRAM_ACTOR_CONTEXT`, and `ENGRAM_SESSION_ID` removed because one process
serves many TermAl sessions. A thread-level
`shell_environment_policy` replaces the
whole configured table, just like `mcp_servers`. TermAl therefore reads the
seeded policy, preserves its inheritance, filtering, unknown, and unrelated
`set` entries, and overlays `TERMAL_SESSION_ID`, the normalized loopback
`TERMAL_BASE_URL`, and the absolute `TERMAL_CLI` on every thread. An
Engram-eligible session additionally overlays its required session-specific
identity values plus optional actor context. The result is passed on both
`thread/start` and `thread/resume`. Because
Codex applies a non-empty `include_only` filter after `set`, TermAl also admits
each present owned name through that existing allowlist. On Windows it removes
case-insensitive aliases of the owned names before inserting their canonical
uppercase spellings. A model or reasoning change that alters this actor context
detaches the logical TermAl session from its bound thread setup; the next turn
resumes the same external thread with freshly composed thread-scoped
configuration while the shared app-server process remains alive.

The app-server keeps a thread in memory after TermAl detaches from it, and a
`thread/resume` of a thread it still holds joins that thread and ignores the
`config` sent with the request. TermAl therefore remembers, for each app-server
process, the thread-level configuration every thread was last started or loaded
with. When a resume carries a different configuration for such a thread, TermAl
first sends `thread/archive`, which unloads the thread, then `thread/unarchive`,
which restores it, and then the unchanged `thread/resume`, which loads the
thread with the configuration it carries. This covers a model or reasoning
change, enabling Engram or changing its connection for the project, and any
other change to the merged tables. The external thread, the TermAl session and
the shared app-server process are kept. A resume with the same configuration,
or of a thread this process never loaded, is sent directly. A thread made by
`thread/fork` is loaded with none of this configuration, so the first turn of
the forked session reloads it. TermAl stops remembering a thread's
configuration when the thread is archived or its rollout is lost, because the
app-server no longer holds it.

The app-server announces the archive and the unarchive of a reload with the
same `thread/archived` and `thread/unarchived` notifications as any other.
TermAl ignores them for a thread it is reloading, so the session does not
appear archived and keeps accepting prompts.

One load of a thread runs at a time on an app-server, where a load is a
`thread/resume`, the reload before one, or the restore described below. What
a resume must send depends on
how the load before it ended: a resume sent beside a reload could find the
thread neither loaded nor archived, and a resume sent while the thread is
still loading would join it with the configuration of the earlier request. A
prompt that arrives for a thread whose load is in flight, which happens after
a stop, therefore keeps its place and sends nothing until that load has ended.
TermAl then decides for it again whether the thread needs a reload. A
`thread/resume` that gets no reply within its limit says nothing of the
thread: the app-server may still load it with that request's configuration.
TermAl records that it does not know what the thread holds, so the next resume
that carries configuration reloads the thread.

A reload request that the app-server refuses says something about the thread
and does not end the reload. The archive is followed by the unarchive whether
it succeeded, was refused or got no reply within its 30-second limit, because
a reload that stopped half way leaves the thread archived and an unanswered
archive may have taken effect. The resume is sent only after the unarchive
succeeds, which shows that the thread was out of the app-server's memory. If
neither request is confirmed, the turn fails with what became of both and no
resume is sent, because the resume could join the thread with the
configuration it already had. The exception is the pair of answers that the
thread store holds the thread neither live nor archived. A lost thread gives
them, and so does a thread that an earlier restore put back between the two
requests, so the pair proves no loss: the resume is sent, a restored thread
loads with its configuration, and a thread that is really lost is refused
there and its prompt starts a fresh thread, as any resume of a lost thread
does. If the thread was archived and
cannot be restored, or the unarchive gets no reply within its limit, only the
owning turn fails. In each of these cases the next prompt repeats the reload.
A stop at any point of the reload still restores an archived thread. The
reload then finishes the load for nobody: the resume is sent with the stopped
prompt's configuration, binds no session and starts no turn. A stop used to
leave the thread in the app-server's memory, and an idle session's compact
needs a loaded thread. That resume waits as long as any other resume does.
If it gets no reply, TermAl records that it does not know what the thread
holds. A compact asked for while a load of its thread is in flight is held
with the prompts waiting for that load and sent when the load has settled,
so it does not reach a thread that is still being loaded. A request whose
caller has stopped waiting is dropped instead of sent, whether it was still
in the writer's queue or held for a load, so a compaction does not start
after its failure was reported. Undoing a late archive leaves the thread out
of memory until the session's next prompt loads it. From then until a load of
the thread begins, a compact for it is answered with that reason and not
sent; once a prompt's load is in flight, a compact waits for it as above.

An archive that got no reply may take effect after its reload gave up on it.
When the app-server announces the archive of a thread such a reload left
marked, TermAl restores the thread with one `thread/unarchive`, and the
session does not appear archived in between. The restore is the thread's one
load while it runs. If the announcement arrives while another load of the
thread is in flight, nothing is sent beside that load: a reload restores the
thread itself, and a thread still announced archived when the load ends is
restored then. One restore is tried for each announcement. If it fails, the
thread stays marked and its next prompt reloads it. An archive or unarchive
that a user or a delegation release asks for takes the thread over from a
reload: its announcement is that request's, shows as the thread's state and
is not undone. That holds after the reload has ended and while a reload or a
restore is still in flight, which then sends no further archive, unarchive
or resume. A reload whose turn is still running stops the same way, and that
turn fails with the reason. A refusal of a stopped resume because the thread
was archived
does not show the session's thread as archived: only the resume that owns
the session does that.

The record of a reload lives with
the app-server process in TermAl: if either exits between the two requests, the
thread stays archived. TermAl then shows the session's thread as archived, at
startup or when the app-server refuses the next resume for that reason, and
the session's unarchive action restores it.

Ineligible sessions receive the TermAl coordination identity but no
thread-level Engram shell-policy overlay. The shared process cannot leak an
inherited per-session identity because its own environment is scrubbed, while
unrelated policy in the user's seeded Codex configuration remains user-owned
and authoritative.

## Unreadable rollout recovery

A definitive `thread/resume` failure from the Codex thread store can leave a
TermAl session pointing at history Codex can no longer load (for example, an
empty rollout after a host restart). The shared app-server integration keeps
the TermAl session and transcript, clears its external thread identity, records
the lost thread id and reason in the transcript, and runs normal `thread/start`
setup for the **same pending prompt**. The new thread uses the current MCP and
shell configuration and, when enabled, the normal Engram bootstrap merged with
effective developer instructions. A recovery preamble tells the new thread that
its former model context is unavailable and to consult retained transcript and
configured project memory before continuing. This is not a reconstruction of
the old model context. Rollout files are never edited or deleted.

Recovery recognizes only specific JSON-RPC diagnostics: no rollout found,
empty rollout, missing or unparsable session metadata, or a metadata read failing
with a missing-file/path OS error. Timeout, transport loss, busy/locked storage,
permission errors, and unknown diagnostics retain the old identity and use the
existing visible failure path. The allowlist is intentionally conservative;
app-server message wording can change. A failure of the fresh `thread/start`
is reported normally, not recursively retried. Stop, replaced setup, changed
runtime, changed external identity, and turn-generation guards apply before
recovery changes any state. This automatic behavior is specific to the shared
app-server integration; no new operator reset action or standalone REPL behavior
is introduced.

## Approval policy ownership

Codex's approval setting and TermAl's host approval policy are separate.
Host `auto-approve` is persisted and displayed as its own setting. With a
read-only or workspace-write sandbox it sends a native granular policy at
`thread/start`, `thread/resume` and `turn/start`. Native sandbox escalation is
disabled; command-rule, extra-permission, skill and MCP approval prompts remain
enabled for the existing host handler. Codex executes within the sandbox without
waiting for permission to escape it.
Full access retains native `on-request`, with TermAl answering ordinary requests.

The host also handles explicit requests from an already-running turn, including
after a mid-turn switch to AutoApprove. These answers respect that turn's active
sandbox, even if a different sandbox has been selected for the next turn.
Explicit network access and additional write grants are refused under a
restricted cap. Even a path spelled inside the workspace may follow a symlink,
junction or automount; the host does not look up provider-supplied permission
paths. This also refuses explicit inside-workspace write grants, whose safe
extent cannot be established without such a lookup. Ordinary writes performed
inside the running native sandbox do not need an additional host grant.
A refusal creates a bounded session message explaining the active sandbox,
requested access and the setting to change for a later turn; it creates no
approval card or wait. The requested write path is displayed with a bounded,
control-filtered preview; it is never resolved. Runtime/turn/cap ownership is
rechecked before the reply. Shell text is never used as proof of access. Tagged
routine MCP permissions keep their separate host policy.
Plain command or file asks without extra-access metadata are answered inside
the native cap when that running turn began with restricted AutoApprove.
An older `on-request` turn switched to host AutoApprove mid-turn still needs
explicit access metadata, since its native policy can request escalation.
The shared event router handles:

- `item/commandExecution/requestApproval`
- `item/fileChange/requestApproval`
- `item/permissions/requestApproval`
- `mcpServer/elicitation/request` **only** for form-mode requests explicitly
  tagged `_meta.codex_approval_kind = "mcp_tool_call"`, with an empty approval
  schema that validates empty content. An empty unmarked form is not a tool
  approval. Unknown markers, URL elicitations and forms with input fields are
  not automatically answered.

The response is the ordinary one-turn acceptance shape (`accept`, or requested
permissions with `scope: "turn"`); a tool permission receives
`{"action":"accept","content":{}}`, without a session/always persistence
selection. The host reads the current session policy at request time, for
ordinary approvals and routine MCP permissions. Switching to AutoApprove
mid-turn enables automatic answers immediately; switching back to `on-request`
or `never` stops them immediately. Native parameters already sent at `turn/start`
are not changed: their next-turn contract remains intact. No pending approval
or transcript card is created for an
automatic response. A native `humanCommand` checkpoint requires its explicit
human decision. Genuine user input, form/URL elicitation and generic
app-server requests continue through their interactive handlers. The REPL uses
the same routine-tool classifier.

A pending next-turn runtime reset does not cancel approval requests in the
still-current turn: routine MCP and ordinary approvals use the current host
policy. Stop, unresolved turn ownership and stale runtimes remain guards;
routine MCP replies additionally require Active/Approval status and available
runtime projection.

Read-only delegation authority is checked under the same state lock as the current
approval policy. It overrides AutoApprove and produces the ordinary decline shape
for ordinary approval kinds and `decline` for non-exempt MCP permissions.
Existing narrow, backend-authorized delegation control-plane exceptions remain
unchanged. This is the write guard on platforms where a
read-only reviewer may intentionally use a permissive native sandbox.

### Recovering an already pending routine tool permission

An operator can explicitly select or reselect
`auto-approve` through `POST /api/sessions/{id}/settings` with
`{"approvalPolicy":"auto-approve"}`. This applies host policy to that session's
currently pending, tagged routine tool approvals from a live `on-request`,
`untrusted` or `on-failure` turn, or repeats the same sweep for AutoApprove.
Genuine forms and user questions remain pending. Replies are once per live
request; the resolved audit cards are persisted and published as message updates.
Stop/reset, unresolved ownership, attachment, thread/turn and generation guards
still apply; a failed response handoff does not mark a request resolved.
Subsequent requests in that same turn use the current host policy too, so no
reselection is needed for each new routine call. Native turn parameters are
not replaced. A turn begun under `never` is
not eligible for this sweep.

This is explicit recovery consent, not a startup sweep: selecting `never`,
editing another setting, or merely loading a saved `auto-approve` setting does
not answer pending requests. Native runtime settings still take effect on the
**next turn**, so changing a setting alone does not reconfigure an already
running Codex turn. No live sessions are switched automatically by this change.
Pending requests and their runtime do not survive a host restart; recovering
requests from an older host process is outside this live-transition path.

### Cleanup commands refused before an approval request

Codex owns command-safety classification. Its built-in fallback marks forced
`rm` forms (for example, `-f`, `-rf`, `--force`) and PowerShell deletion cmdlets with
`-Force` as dangerous. With native approval policy `never`, that fallback
forbids them even with a full-access sandbox. It can report
`rm -f style commands are not permitted. Use a safer approach` or
`blocked by policy`. An explicit command rule or another safety mechanism can
also refuse a command, so the generic message alone does not identify its cause.

The inspected upstream baseline is Codex commit
`58627e6feac9f69cbbb405d85f4f7343eca75a35` (2026-11-17):
`codex-rs/shell-command/src/command_safety/is_dangerous_command.rs:142-214`,
`windows_dangerous_commands.rs:291-354` in the same directory, and
`codex-rs/core/src/exec_policy.rs:868-912,1205-1235`. This identifies the
mechanism in that source version; it does not establish the version or settings
of a historical refusal whose original evidence is unavailable.

For a cleanup handed to it, Codex follows the separate
[cleanup-deletion rule](../../.agents/skills/termal-workspace/references/cleanup.md#cleanup-deletions). A target whose served items are all closed
needs no approval from Greg. Before the initial attempt, resolve the
exact owned targets, check repository containment and links, and establish that
their retention need has ended and no live work or shared resource uses them.
Choose a non-forced initial form appropriate to the target:

- POSIX: plain `rm -r` for an owned directory, without `-f` or `--force`.
- PowerShell: `Remove-Item -LiteralPath` without `-Force`; use `-Recurse` for an
  owned directory and `-Confirm:$false` for non-interactive execution.
- Git worktrees: `git worktree remove` without `--force`.

Not matching the forced-deletion classifier is not a permission or success
guarantee: command rules, other safety checks and filesystem permissions still
apply. These are initial cleanup choices, not alternatives to try after a
denial. If a policy refuses the command, stop and report it to the coordinator;
do not retry the denied removal through another form, tool, interpreter or
session. If a non-forced command fails operationally, follow
[Cleanup deletions](../../.agents/skills/termal-workspace/references/cleanup.md#cleanup-deletions): for a target whose served items are all closed and
whose failure is only hidden, read-only or partly removed content, complete the
removal with the native Windows form named there and record the completion; any
other failure, a lock, a link escape or a command requesting input stops and is
reported to the coordinator, and any other forced case still needs Greg's
recorded word for that case as well as a permitted native execution route.
Codex's built-in fallback classifier may refuse `Remove-Item -Force`; that
refusal stops the removal, and task authority alone does not override it. Keep
the exact targets and remaining cleanup owner recorded until removal is
confirmed.

TermAl answers real `item/commandExecution/requestApproval` requests with their
native request identity, subject to its existing ownership and sandbox guards.
A terminal refusal is not a pending request and receives no invented approval
card or Accept action. Changing a next-turn setting does not approve an
already-refused action. New sessions start from the saved default approval
policy unless the create request or delegation mode sets a policy; the code's
environment fallback is `never`, so changing particular existing
sessions does not establish the policy of later sessions. This cleanup route
changes no default policy, command rule or executor authority.

Official references:
[approval policy and sandbox](https://learn.chatgpt.com/docs/agent-approvals-security#run-without-approval-prompts),
[command rules](https://learn.chatgpt.com/docs/agent-configuration/rules#understand-rule-fields),
and [auto-review denials](https://learn.chatgpt.com/docs/sandboxing/auto-review#denials-and-failure-behavior).

## Two identities: process vs attachment

There are two different "who is this?" questions, and conflating them is the classic
mistake:

- **Process identity** — `runtime_id`, the shared app-server. Held by
  `SharedCodexRuntime`, wrapped as `RuntimeToken::Codex(runtime_id)`. Every session
  shares it, and it **survives a detach + re-attach** — the same process is still
  there. Correct for exactly one thing: runtime *exit* fan-out ("this process died,
  fail every session on it").

- **Attachment identity** — one session's *current* attachment to that process. A
  session that stops and re-attaches gets a **new** attachment but the **same**
  `runtime_id`. Nothing keyed on `runtime_id` alone can tell the new attachment from
  the old one.

### Why it matters

A response or event that belongs to a torn-down attachment can arrive late, after
the session has re-attached. Guarded only by the process id, it still "matches" and
acts on the live session — e.g. a stale thread-setup waiter overwrites the live
attachment's persisted thread id. The record then claims thread A while the runtime
runs thread B; on restart TermAl resumes the wrong thread and rediscovers B as a
duplicate. That is the session leak reappearing through a side door.

### The attachment epoch (parked)

The fix is a generation stamp: `CodexAttachment { runtime_id, generation }`, minted
per attachment in `spawn_codex_runtime_owned_by` and threaded through every per-session guard
so the weak process token is unreachable on those paths. This work is **parked** (git
stash; spec in beads `tm-d22`) because the reproducible leak is already fixed and the
remaining failures need a detach at an exact instant. Do not restart it casually — it
took many rounds and repeatedly re-introduced same-class bugs. See `tm-d22`, `tm-c7l`,
`tm-nqc`.

## Thread setup and parking (the fixed leak)

The reproducible leak — one prompt minting many Codex threads — is **fixed**
(commit `4203b31`). The mechanism and its fix are worth understanding because the
whole parking model exists for it.

- Writes are fire-and-forget on a **single serialized writer thread**; a `thread/start`
  request returns immediately and the session's `thread_id` is populated
  asynchronously — by the setup *response*, or by an earlier `thread/started`
  notification (`codex/events.rs`), whichever lands first. (Both can occur, which is why
  `thread_id`-bound and setup-in-flight are not mutually exclusive — see below.)
- The old fast path keyed on `thread_id`, so every prompt arriving in that window saw
  "no thread yet" and fired **another** `thread/start`. The app-server dutifully
  created a thread for each.
- Fix: `PendingCodexThreadSetup` holds the in-flight setup **and** the prompt.
  `handle_shared_codex_prompt_command` decides in one critical section, and the order
  is load-bearing: it tests **setup-in-flight before thread-bound**, because
  `thread/started` can bind `thread_id` while the setup response is still pending — so
  both states can be true at once, and checking `thread_id` first would start a turn on
  a half-bound thread and leave the parked prompt to run a second one.
  - `{setup in flight}` → **park** this prompt on the setup (its waiter runs whatever
    is parked; newest wins) — checked first
  - `{thread bound, no setup}` → start the turn immediately
  - `{no thread, no setup}` → claim the slot and fire exactly one setup

**Trap:** the "prompt handling and turn start are serialized on the writer thread"
invariant does **not** extend to waiters. The `StartTurnAfterSetup` hand-off is
enqueued by a *waiter* thread, so a setup can be in flight when the hand-off runs.
Reasoning that ignores this produced multiple wrong "this cannot happen" comments and
one `debug_assert!` that actually fired.

## Orphan-thread discovery and suppression

Codex persists its threads to its **own** state DB. At boot,
`import_discovered_codex_threads` scans that DB and imports threads TermAl does not
recognize as top-level "ghost" sessions, so history from Codex runs outside TermAl is
not lost. This feature is also how orphans become visible clutter:

- A `thread/start` that times out, or whose binding is lost, leaves an **orphan
  thread** on disk. Discovery re-imports it as a **phantom top-level, zero-message
  session**. (`tm-91c`, `tm-y22`.)
- Suppression is `ignored_discovered_codex_thread_ids` (the "ignore set").
  `kill_session` adds a killed Codex session's thread to it
  (`session/lifecycle.rs`, `ignore_discovered_codex_thread`), so a removed phantom is
  not re-imported on the next scan. This is not an unconditional forever guarantee:
  boot-time import prunes the ignore set to threads still present in the current scan
  (`retain`), and discovery is capped per home — so a suppressed thread that later
  falls outside a capped scan can drop out of the set and be re-imported afterward
  (`tm-91c`).
- Discovery **un-ignores** a thread that a live record still claims (its
  `external_session_id` matches) before consulting the ignore set — so a thread a
  session genuinely owns can never be stranded as suppressed. This is load-bearing:
  suppression on the waiter side is only safe *because* discovery reclaims a
  still-owned thread first.

Cleanup pattern (used when phantoms accumulate): cross-check each candidate is truly
empty against the SQLite blob, then `POST /api/sessions/{id}/kill` — which both
removes the record and suppresses the thread. Verify the killed thread ids landed in
the persisted ignore set afterward.

## Pitfalls learned the hard way

- **`/api/state` does not expose the ignore set.** Reading
  `ignoredDiscoveredCodexThreadIds` off the HTTP response yields `undefined` (easy to
  misread as `0` and conclude suppression is broken). The real set lives in the
  persisted `app_state` blob in `~/.termal/termal.sqlite` (`app_state` table,
  single row, `key` / `value_json`).
- **`/api/state` returns summary-only sessions** — `messages: []` for *every*
  session regardless of size. The real signal is `messageCount`. Never infer that a
  session is empty from the messages array, and cross-check the SQLite blob before any
  destructive action.
- **Process-scoped guards are the default trap.** Any `_if_runtime_matches` call on a
  per-session path is keyed to the shared process and can act on behalf of a dead
  attachment. Grepping for the *constructor* `RuntimeToken::Codex(` misses the ones
  fed as a variable — audit call sites, not just constructions.
- **A green suite can prove less than it looks.** Env-mutating edits that silently
  fail on CRLF, tests that exercise the safe branch of the bug they claim to cover,
  and `act()` flushing deferred values are all ways a passing test proves nothing.
  Assert the edit landed; negative-check the fix by neutering it and watching the
  test fail for the right reason.

## Status summary

- Reproducible one-prompt-many-threads leak: **fixed** (`4203b31`).
- Attachment-epoch hardening for the rare detach races: **parked** (`tm-d22`).
- Orphan-thread re-import: **known**, mitigated by kill+suppress cleanup (`tm-91c`,
  `tm-y22`).
