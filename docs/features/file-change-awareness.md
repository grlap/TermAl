# Feature Reference: File Change Awareness

## Status

Implemented for active local workspace/session roots, source tabs, diff preview
tabs, file-tree refresh, git status refresh, stale-save protection, and
agent-turn changed-file summaries.

## Problem

Git diff and file editing both work, but the user does not get immediate
visibility when an agent modifies files on disk. If a file is open in the
TermAl editor, the visible buffer can become stale without any obvious signal.

The risk is worse when the user is also editing the same file:

- the agent may change the file on disk while the user's editor buffer is dirty
- the user may keep editing stale content without realizing the file changed
- a save from the UI can overwrite the agent's changes unless the write path
  checks that the editor's base version is still current

TermAl needs a file-change awareness layer between the agent, disk, editor, and
git state.

Related: [Editor Buffer Persistence](./editor-buffer-persistence.md) describes
how an in-flight editor buffer (scroll, cursor, undo history) survives reloads
and tab switches. [Code Navigation MCP](./code-navigation-mcp.md) consumes the
same file-change invalidation signal for source indexes. When a persisted buffer
is rehydrated, the rebase / conflict semantics described in this document are
what decide how that buffer meets the current on-disk version.
[Host architecture](./host-architecture.md) proposes that the watcher's
consumers read its coalesced batches through one host event stream.

## Goals

- Surface agent file edits as soon as they happen.
- Protect dirty editor buffers from being overwritten by external disk changes.
- Make stale clean buffers safe to refresh automatically.
- Detect stale writes from the UI and return a clear conflict instead of
  overwriting agent changes.
- Give each agent turn a visible summary of files it changed.

## Non-goals for v1

- No full IDE replacement.
- No collaborative multi-user editing.
- No full visual three-way merge editor in the first version.
- No filesystem watching outside active workspace roots.
- No git-hosted PR or branch workflow dependency.

## Core idea

Introduce a file-change awareness pipeline:

```text
filesystem watcher / git status
  -> backend coalesced change events
  -> SSE file-change notifications
  -> editor buffer freshness checks
  -> user-visible badges, banners, and diff entry points
```

The guiding rule is:

**Never auto-overwrite a dirty user buffer.**

Auto-reload is only safe when the open editor tab has no unsaved local edits.

## Current implementation status

Implemented in the current tree:

- `GET /api/file` returns `contentHash`, `mtimeMs`, and `sizeBytes`.
- `PUT /api/file` accepts `baseHash` and `overwrite`; stale writes return
  `409 Conflict` unless the user explicitly overwrites.
- The backend watches active local workspace/session roots with `notify`,
  coalesces filesystem events, and broadcasts `workspaceFilesChanged` over SSE.
- Open source-editor panes react to watcher events for their current file
  instead of polling the current file hash.
- Clean open buffers auto-refresh when the disk file changes.
- Dirty open buffers are marked as changed on disk and TermAl attempts a
  conservative line-based rebase onto the new disk version.
- If rebase succeeds, the editor keeps the user's edits on top of the new disk
  content and remains dirty.
- If rebase conflicts, the user's buffer is left untouched and the editor shows
  actions for rebase retry, reload from disk, or save anyway.
- Conflicts can be compared in a side-by-side Monaco diff view showing disk
  content versus the current editor buffer.
- Visible file-tree directories refresh from watcher events, including git
  status badges, so agent edits appear without pressing Refresh.
- Open git diff preview tabs keep the original diff request and refresh it when
  the watched file changes on disk.
- Dirty edits made inside a git diff preview are conservatively rebased onto
  non-overlapping disk changes instead of only preserving the old buffer.
- Stale saves from git diff preview edit mode expose recovery actions:
  apply edits to the disk version, reload from disk, or save anyway.
- The active source tab shows `Unsaved`, `Changed`, or `Conflict` badges.
- If an open file is deleted on disk, the source editor preserves the buffer
  and offers to restore the file.
- Active agent turns accumulate watcher changes under their session workdir and
  append an "Agent changed files" card when the turn ends.

## Next-session handoff

Start by validating the implemented watcher path end to end before adding more
UI surface area.

Run these checks first:

- `cargo check`
- `cargo test active_turn_file_changes_are_summarized_on_record`
- `cargo test write_file_rejects_stale_base_hash`
- `cd ui && npx tsc --noEmit`
- `cd ui && npm test -- DiffPanel.test.tsx SourcePanel.test.tsx FileSystemPanel.test.tsx PaneTabs.test.tsx MessageCard.test.tsx api.test.ts`

Manual test matrix:

- Regular source tab, clean buffer: open a file in TermAl, edit it in Notepad,
  and confirm the TermAl editor reloads from disk without polling.
- Regular source tab, dirty buffer, non-overlapping disk edit: type an unsaved
  change in TermAl, edit a different line in Notepad, and confirm TermAl rebases
  the unsaved edit onto the disk version.
- Regular source tab, dirty buffer, overlapping disk edit: edit the same line in
  TermAl and Notepad, and confirm TermAl keeps the user's buffer and reports a
  conflict instead of merging.
- Regular source tab, deleted file: delete the open file externally and confirm
  TermAl preserves the buffer and offers to restore it.
- Git status/diff: open a git diff preview, edit the file in Notepad, and
  confirm the open diff preview refreshes without closing/reopening it.
- Git diff edit, dirty buffer, non-overlapping disk edit: edit in the diff
  preview, edit a different line in Notepad, and confirm TermAl applies the diff
  edit on top of the new disk version.
- Git diff edit, dirty buffer, overlapping disk edit: edit the same line in the
  diff preview and Notepad, and confirm TermAl reports a merge conflict instead
  of silently choosing one side.
- Agent turn visibility: run an agent turn that modifies files under the
  session workdir and confirm the conversation receives an "Agent changed files"
  card when the turn finishes.

Important implementation constraints for future changes:

- Do not reintroduce frontend polling for source editors or file trees unless it
  is an explicit fallback for watcher failure.
- Keep dirty-buffer handling conservative. A false conflict is acceptable;
  silent edit loss is not.
- Keep `baseHash` checks on every UI save path, including saves from git diff
  preview edit mode.
- Watcher events are hints, not authoritative state. For open editors and diff
  previews, fetch the current file or git diff before mutating visible content.
- Remote projects are not covered by the local filesystem watcher unless the
  remote bridge emits equivalent `workspaceFilesChanged` events.

## User experience

### Agent changes a file that is not open

- The file explorer marks the file as externally changed.
- The current agent turn shows the file in an "Agent changed files" card.
- Clicking the file opens the latest disk version or a diff view.

### Agent changes a clean open file

- The editor reloads the file from disk automatically.
- The tab briefly shows a "Reloaded from disk" status.
- The agent turn's changed-files card still lists the file.

### Agent changes a dirty open file

- TermAl first tries to preserve the user's unsaved edits by rebasing them onto
  the new disk version.
- If the rebase applies cleanly:
  - reload the file from disk
  - reapply the user's unsaved edits on top
  - keep the buffer dirty
  - show "Reloaded external changes and preserved your edits."
- If the rebase conflicts:
  - keep the user's current buffer intact
  - mark the tab as conflicted
  - show "File changed on disk while you were editing."
  - Actions: `Compare`, `Reload disk version`, `Keep mine`, `Save anyway`.

### User saves a stale buffer

- The frontend includes the editor's `baseHash` in the save request.
- The backend compares `baseHash` with the current disk content hash.
- If the disk changed, the backend returns `409 Conflict`.
- The UI opens the same conflict banner and does not overwrite the file unless
  the user explicitly chooses `Save anyway`.

### User edits survive an external reload

The ideal dirty-buffer flow is:

```text
base version user opened
  -> user edits in TermAl
  -> user buffer

base version user opened
  -> agent edits on disk
  -> new disk version

diff(base, user buffer)
  -> apply onto new disk version
  -> rebased user buffer
```

If this applies cleanly, the user sees the agent's disk changes and keeps their
own unsaved edits. The editor stays dirty because the rebased buffer still has
local changes relative to the new disk version.

## Backend plan

### File watching

Backend watcher for active workspace roots:

- use the Rust `notify` crate
- watch only active workspace/session roots
- ignore noisy directories such as `.git`, `node_modules`, `target`,
  `.next`, `.vite`, and common build caches
- coalesce events for roughly 250ms before broadcasting

On Windows the watcher subscribes to each selected root without recursion
and watches ordinary immediate child directories recursively. It skips
links, build and VCS directories such as `target`, `node_modules` and `.git`,
and the root's own `.tmp` and `.evidence` directories. Exclusion at the OS
boundary is one level deep. Inside a recursive branch, the normal event
filters still apply. A shallow watch can report a change to an excluded
directory's own metadata. The event filter drops it unless it covers a
selected root. The root-level `.evidence` exclusion in that filter applies
only on Windows. A selected workspace below an exclusion gets its own
watch. Where selected roots overlap along an ordinary branch, shallow
watches connect them so the outer subscription cannot bypass inner exclusions.

The watch loop checks the affected names on creation, removal and rename.
It retries a failed new child watch once promptly. Persistent failures are
checked again when that name changes or the periodic scan runs. A subtree
refresh after a registration gap reaches open views even when the directory
is gone. These refreshes do not count as edits by an agent.

Windows can lose notifications during a burst of changes. The watcher
backend can also stop reporting changes without telling TermAl, even if
the directory never moved. Probes cannot detect a silent cancellation
when the path and directory identity stay the same. Open views can then
stay stale until a change to the directory name, a detected loss or a
rebuild of the affected watches restores coverage.

Each Windows subscription uses a 16 KiB read buffer plus OS handles. A
Central snapshot had 72 distinct accessible roots and 962 eligible immediate
directories before overlap handling. Allowing for eight connecting directories
and their siblings gave an estimated 80 shallow and 1,220 recursive watches
(about 20 MiB of buffers). The actual budget depends on the selected roots
and directory layout.

SSE event data for the `workspaceFilesChanged` event:

```json
{
  "revision": 42,
  "changes": [
    {
      "path": "C:\\github\\Personal\\TermAl\\src\\runtime.rs",
      "kind": "modified",
      "mtimeMs": 1775860000000,
      "sizeBytes": 123456
    }
  ]
}
```

The event intentionally does not include content hashes for every changed file.
The frontend treats watcher events as hints and fetches full file metadata only
for open source tabs that match a changed path.

### Save preconditions

Extend file write endpoints to accept a base content identity:

```json
{
  "content": "...",
  "baseHash": "sha256:...",
  "overwrite": false
}
```

Rules:

- If `overwrite` is false and the current disk hash differs from `baseHash`,
  return `409 Conflict`.
- If `overwrite` is true, write the submitted content and return the new hash.
- If the file does not exist and the client expected it to exist, return a
  conflict instead of silently recreating unless the user confirms.

Response shape for conflict:

```json
{
  "error": "file changed on disk",
  "kind": "file-conflict",
  "path": "src/runtime.rs",
  "currentHash": "sha256:...",
  "baseHash": "sha256:..."
}
```

### Agent turn changed-file summary

At agent turn start:

- snapshot git status and optionally a lightweight file hash set for watched
  roots

At agent turn completion:

- compute changed files since the turn began
- attach a turn-scoped summary to the session event stream

Initial implementation can use `git diff --name-status` for git worktrees and
fallback to watcher-collected changes for non-git roots.

## Frontend plan

### Editor buffer metadata

Every open file tab should track:

```ts
type FileBufferState = {
  path: string;
  loadedContent: string | null;
  loadedContentHash: string | null;
  loadedMtimeMs: number | null;
  currentBufferHash: string;
  dirty: boolean;
  staleOnDisk: boolean;
  conflict: boolean;
};
```

When a `workspaceFilesChanged` event arrives:

- if the file is not open, update explorer badges only
- if the file is open and `dirty === false`, reload the file from disk
- if the file is open and `dirty === true`, attempt to rebase unsaved edits onto
  the new disk content
- if the rebase applies cleanly, replace the editor content with the rebased
  buffer and keep `dirty: true`
- if the rebase conflicts, mark it as conflicted and keep the user's buffer
  untouched

### Rebase and merge options

There are several implementation choices for preserving user edits after an
external reload.

#### Option 1: Safety-only conflict banner

Behavior:

- dirty buffers are never changed automatically
- external disk changes show a conflict banner
- user manually chooses compare, reload, keep mine, or save anyway

Pros:

- lowest implementation risk
- protects data immediately
- does not require a merge algorithm

Cons:

- poor experience when edits do not overlap
- user has to do manual work even for simple non-conflicting changes

#### Option 2: Text patch reapply

Behavior:

- store the exact `loadedContent` in the editor buffer state
- compute a patch from `loadedContent` to the current user buffer
- apply that patch onto the new disk content after an external change
- if the patch applies cleanly, update the editor to the rebased buffer
- if it fails, fall back to the conflict banner

Pros:

- best MVP balance
- preserves user edits automatically for common non-overlapping changes
- keeps the UI simple
- can run entirely in the frontend where the dirty buffer already lives

Cons:

- patch application can be fragile around large rewrites
- conflict reporting may be coarse at first

#### Option 3: Line-based three-way merge

Behavior:

- store `base`, `mine`, and `theirs`
- run a line-based three-way merge when disk changes
- produce either a clean merged buffer or conflict hunks

Pros:

- more predictable for source code than raw text patching
- better conflict classification
- maps naturally to diff/merge UI later

Cons:

- more complex implementation
- needs careful testing for newline, encoding, and large-file edge cases

#### Option 4: Monaco merge editor

Behavior:

- when a dirty buffer conflicts with disk, open a visual merge view with base,
  user buffer, and disk version
- user resolves conflicts interactively

Pros:

- best final UX for hard conflicts
- familiar IDE workflow

Cons:

- larger integration cost
- not needed for the first safety-focused version

#### Option 5: Backend merge helper

Behavior:

- frontend sends `base`, `mine`, and path/current disk identity to the backend
- backend runs merge logic and returns merged content or conflicts

Pros:

- centralizes merge behavior
- can share logic with non-browser clients later

Cons:

- sends unsaved buffer content through another API roundtrip
- still needs frontend conflict UI
- less natural because the dirty buffer is already in the browser

### Recommended starting point

Start with **Option 2: Text patch reapply**, backed by the safety behavior from
Option 1.

The first implementation should:

- store `loadedContent` for every open editor tab
- on external disk change for a dirty tab, fetch the new disk content
- compute the user's edit patch from `loadedContent` to `currentBuffer`
- try to apply that patch onto the new disk content
- if clean, replace the editor content with the rebased result, update
  `loadedContent` / `loadedContentHash` to the new disk version, and keep the
  tab dirty
- if not clean, keep the user's buffer untouched and show the conflict banner

This gives the "awesome" behavior for the common case without blocking the
first version on a full merge editor. After that works, upgrade the merge
engine toward Option 3 and add Monaco merge UI from Option 4 for conflicts.

### Badges and banners

Add visible state in the file explorer and editor tabs:

- `Modified in git`
- `Changed on disk`
- `Unsaved`
- `Conflict`
- `Changed by this agent turn`

Conflict banner actions:

- `Compare`: open a side-by-side diff between user buffer and disk
- `Reload disk version`: discard local buffer and load disk
- `Keep mine`: keep editing but retain conflict status
- `Save anyway`: send `overwrite: true`

### Agent changed-files card

After an agent turn, add a compact session card:

```text
Agent changed files
M src/runtime.rs
M ui/src/App.tsx
A docs/features/file-change-awareness.md
```

Each row should support:

- open file
- open diff
- copy path

This makes agent edits visible without requiring the user to run `git diff`.

## MVP

Implemented safety path:

- backend file watcher for active workspace roots
- coalesced `workspaceFilesChanged` SSE event
- editor buffer freshness tracking
- auto-reload clean open tabs
- text-patch reapply for dirty open tabs changed on disk
- conflict banner when dirty-buffer rebase cannot apply cleanly
- `baseHash` / `409 Conflict` protection on file saves
- simple "Agent changed files" card after turn completion
- watcher-triggered refresh for open git diff previews
- dirty git-diff edit buffers rebase onto non-overlapping disk changes
- stale git-diff edit saves show recovery actions instead of trapping at
  "Save failed"

## Later enhancements

- Line-based three-way merge using base, user buffer, and disk/agent version.
- Monaco merge editor for conflicted dirty buffers.
- "Review all agent changes" workspace panel.
- Transient non-git "changed by this turn" badges in the file tree.
- Auto-follow files changed by the currently active agent turn.
- Per-agent and per-turn file change filters.
- Persist recent file-change notifications across browser reloads.
- Polling fallback for roots where native filesystem watching is unavailable.

## Open questions

- Should clean open files auto-reload by default, or should this be a user
  setting?
- Should watcher events include content hashes for every file, or should the
  frontend fetch metadata lazily for open tabs only?
- How should non-git workspace roots compute turn-scoped changed files without
  expensive full-tree hashing?
- Should generated/cache directories be globally ignored or configurable per
  workspace?
