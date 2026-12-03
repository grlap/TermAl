# Architecture Review

Focus: State management, layer boundaries, agent-agnostic patterns, design consistency, maintainability boundaries.

For a new mechanism or a significant behavior change, the item states the goal, the observed problem, the proposed behavior and its cost before code. The existing design reviewer checks necessity, simpler existing alternatives, real host behavior and possible damage to functionality. Do not require protection for hypothetical scenarios; a severity label is not evidence. Do not dismiss a concrete correctness defect merely because no incident has occurred. Small fixes use ordinary review only.

## Development-Phase Compatibility Policy
- Legacy compatibility means supporting older persisted schema or older local/internal API shapes from previous development builds, such as obsolete orchestrator fields.
- Do NOT flag missing schema upgrades, migrations, or backward compatibility for ~/.termal/*.json, browser localStorage state, or local/internal API contracts from previous local-only development builds.
- Path normalization and canonicalization for current inputs are not legacy compatibility work.
- Intentional breaking changes are acceptable during development; only flag compatibility issues when they break current-tree behavior, current tests, or the current documented contract.
- Windows, macOS, and Linux are P0 platforms. Flag regressions on those platforms; do not require support beyond them unless the current change claims it.

## What to check

1. **State mutation pattern**: All client-visible state changes must go through `commit_locked()`:
   - Flag direct field mutations on `StateInner` that skip `commit_locked()`
   - Flag missing revision bumps for changes the frontend needs to see
   - Exception: internal bookkeeping (e.g., recording runtime config) may use `persist_state()` directly
   - Delta events (`DeltaEvent`) must be used for streaming paths — flag full state publishes in hot loops

2. **Agent-agnostic message model**: Both Claude and Codex (and future agents) produce the same `Message` variants:
   - Flag agent-specific logic in frontend rendering code (the frontend should not know which agent produced a message)
   - Flag new message types that only work for one agent
   - New agents should produce standard `Message` variants (Text, Command, Diff, Approval, Markdown, Thinking)

3. **Session lifecycle correctness**: Status transitions must follow the documented lifecycle:
   ```
   Idle → Active (on send_message)
   Active → Approval (on tool approval request)
   Approval → Active (on approval decision)
   Active → Idle (on turn complete)
   Active/Approval → Idle (on stop)
   ```
   - Flag status transitions that skip states or leave orphaned runtime handles
   - Flag missing `dispatch_next_queued_turn()` calls after status → Idle transitions

4. **Concurrency safety**: `AppState` uses `Arc<Mutex<StateInner>>`:
   - Flag holding the mutex lock across `.await` points (this will deadlock tokio)
   - Flag `.unwrap()` on mutex lock without context (use `.expect("reason")`)
   - Flag missing lock acquisitions when reading/writing shared state

5. **SSE protocol consistency**: Events must carry correct revision numbers:
   - Flag delta events that don't bump revision
   - Flag full state events sent where a delta would suffice (performance)
   - Flag missing revision fields on new event types
   - Flag reconnect paths that treat a successful `/api/state` fallback fetch as proof that live SSE streaming has recovered
   - A fallback snapshot may restore visible state, but recovery is not complete until `EventSource.onopen` or a confirmed post-reopen live event proves the stream is back
   - Flag changes that can leave the latest assistant message hidden until another prompt or unrelated local action forces a refresh

6. **Separation of concerns**:
   - Backend (`main.rs`) handles state, persistence, agent protocols
   - Frontend (`App.tsx`) handles rendering, workspace layout, user interaction
   - Flag business logic leaking into the wrong layer (e.g., agent protocol parsing in frontend)
   - Flag UI concerns leaking into backend (e.g., formatting, display logic)

7. **Persistence alignment**: `PersistedState` must include all fields needed for session restore:
   - Flag new session fields that aren't persisted but should survive a restart
   - Flag persisted fields that include runtime-only data (handles, channels)

8. **Source-level documentation for architectural contracts**:
   - Flag new shared/public API surfaces that lack a short contract comment when their behavior is not obvious from the type name alone
   - Flag complex invariants without nearby comments, especially around state persistence, SSE revision ordering, workspace tree structure, rendered Markdown editing, terminal process lifetime, remote routing, and agent protocol translation
   - Flag large new subsystems without a module/file header explaining ownership, inputs/outputs, and the key invariants future maintainers must preserve
   - Do not ask for comments that merely restate simple code; prefer comments that explain "why", ordering constraints, failure modes, and cross-module contracts

9. **File size and module boundaries**:
   - Flag new files that start out oversized or existing large files that grow substantially without a clear reason to keep the new behavior in the same module
   - Treat these as architecture findings when the size increase mixes unrelated concerns, makes tests/fixtures harder to locate, or hides a reusable domain boundary
   - Use pragmatic thresholds: React/TSX component files above ~2,000 lines, TypeScript utility modules above ~1,500 lines, Rust modules above ~3,000 lines, and test files above ~5,000 lines deserve scrutiny when a change makes them larger
   - Suggested fixes should name the likely extraction boundary, not just say "split the file"
   - Do not require a refactor just because a file is already large; flag only meaningful new growth, new coupling, or missed low-risk extraction points introduced by the reviewed change

10. **Absolute ban on file hashing and executable stamping**:
    - **File/executable hashing (`source_id` only):** Report as High/Medium, for removal or rewrite, any code or design that hashes source/build/workspace inputs, executables (such as reading `std::env::current_exe()`), or ordinary files on disk to compute SHA-256 or similar digests. Only `source_id` is allowed for source/build/input identity; default answer is no — escalate to Greg for any exception (Greg, 2026-11-30).
    - **Executable stamping:** Report as High/Medium, for removal or rewrite, any compile-time `build.rs` stamping, post-build binary patching, or runtime executable stamping (commit hash, dirty state, branch, or repo metadata, regardless of whether Cargo caching is affected). Default answer is no — escalate to Greg for any exception (Greg, 2026-11-30).

## What NOT to flag

- The fact that `main.rs` is a long list of module declarations and glob imports, which lets backend code name shared types without a path (this is a known intentional tradeoff)
- The fact that `App.tsx` is a single large file (a known intentional tradeoff, for iteration speed)
- Exception to the large-file carveout: flag reviewed changes that materially worsen size, coupling, or documentation gaps in historical large files, or that miss an obvious low-risk extraction boundary
- Performance micro-optimizations unless architecturally significant
- Code style preferences (formatting, naming) — leave to linters

