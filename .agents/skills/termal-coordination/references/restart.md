# Greg-operated restart coordination

The [Commit and push policy](../../termal-integration/references/landing-authority.md) defines installation separately from restart. Greg performs the host restart and operator cutover, and controls deployment authorization. The assigned integration owner executes the standing [landed UI asset procedure](../../termal-integration/references/ui-assets.md) within its scope. Both coordinators agree a restart time and how running work will recover. An ordinary session never stops or starts the host.

For a restart that includes an Engram cutover, the assigned Engram integration
owner pre-stages the artifact under the [joint restart release](#joint-restart-release)
before offering a restart window.

1. For every restart, ask Greg for readiness through both the designated Assistant (human relay per `team-roster`) and the verified live Engram `Advisor` session (discovered via `termal_list_sessions` matching the Engram project and descriptive `role: Advisor` per [team roles](../../team-roles/SKILL.md); if no unique live Engram `Advisor` session is available or discoverable, keep `HOLD` — never route to an ambiguous or wrong-project session — and report the missing or ambiguous Advisor relay to Greg via the designated Assistant for resolution or explicit single-route authorization). Mark preliminary notices `HOLD` and tell Greg to wait for `restart now`. Wait for Greg's actual readiness reply through the designated Assistant before creating any drain or hold (readiness authority stays with the designated Assistant). A request alone does not start a hold. Give Engram the agreed advance notice.
2. Tell affected lanes exactly what actions are held. During an active restart hold, keep master at the commit named to Greg and suspend its fast-forward, push and install. Greg rebuilds from the master checkout. The hold lasts until the restart is confirmed or the authorized coordinator explicitly withdraws or retargets the request with Greg before changing master. Set a one-time wake at the agreed start plus 15 minutes for each coordinator and restore that wake on session recovery.
3. The coordinators choose a recoverable boundary for either kind of restart
   with no full gate running, no review-pair children in flight and no
   recognised test turn mid-run. For a joint cutover, wait for the affected
   host's TermAl launcher runs to end and confirm this boundary before
   `INSTALL NOW`. Follow the [joint restart release](#joint-restart-release).
4. After Greg's readiness, confirm the boundary from step 3 still holds. For
   a joint cutover, both coordinators verify `INSTALLED` (using the non-hashing
   replacement fields below) for the current window and request against the
   pre-staged artifact. The TermAl coordinator then
   sends the final `restart now` through both routes (the designated Assistant
   and the verified live Engram `Advisor` session; if no unique live Engram
   `Advisor` session is available, keep `HOLD` and escalate via the designated
   Assistant absent Greg's explicit single-route authorization).
   Name the exact TermAl `master` commit Greg will rebuild, the agreed time
   and reason. For a joint cutover, identify the separately verified Engram
   artifact from the `INSTALLED` report. Ask Greg to reply `zaczynam` when
   he starts. At the agreed deadline check the host lifecycle record
   (`GET /api/diagnostics/host-lifecycle` for `serverInstanceId` and
   `previousInstance`), the clean `master` checkout `source_id` / commit, and
   backup and log directories (never hash executables on disk).
   Greg's process-inspection restriction excludes process lists, process start
   times and file mtimes. If installation fails or the window expires before
   the restart starts, the coordinators withdraw the restart request through
   the designated Assistant and have the assigned Engram integration owner
   restore the previous binary if it was changed. Verify recovery before
   lifting the hold and notifying held sessions.
5. After the operator reports completion, verify the new host instance via
   `GET /api/diagnostics/host-lifecycle` (confirming a new `serverInstanceId`
   and clean `previousInstance` transition) together with supported launch
   evidence linking that running instance to the named `master` commit and
   `landed_source_id` — specifically Greg's confirmation of the restart command
   run from the clean `master` checkout at that commit/`landed_source_id` (plus
   any host-exposed build/source identity when supported). If that launch
   evidence is missing or mismatched, keep the landing hold active and report
   the gap instead of assuming the intended build is running. Record that
   confirmation before lifting the applicable landing hold or proceeding with
   cutover. If Greg restarted before Engram installation,
   report it, keep HOLD and re-arm the sequence for a further agreed restart.
   Otherwise, for an Engram cutover, verify the expected Engram build is
   installed and that no pre-install consumers remain before applying the
   documented cutover. Verify every live store after cutover and before
   resuming dependent work or running a canary. Review all affected sessions,
   including those outside the active queue, and send each authorized lane its
   specific recovery step. Owners recover existing receipts and check their
   claim and source binding before resuming.

The shared amendment was concurred by Termal::Fable2 and Engram::Fable on 2026-11-12 (TermAl mailbox ebe242f7 #7690/#7691). The 2026-11-27 amendment narrowed the recovery check to the host lifecycle record, hash, and named directories (#8977/#8978); Greg's 2026-11-30 ban on hashing files/executables on disk (`source_id` only) supersedes executable hashing in both that check and the historical excerpt below. Keep individual windows and provider pauses on their current tasks.

## Joint restart release

Timing, installation and withdrawal excerpts from the shared joint restart
release, revision 5 (TermAl mailbox 63096d00 #126). Follow the readiness,
relay and deadline rules above.

> Pre-stage the verified Engram artifact, exact build/hash/path, backup/rollback and cutover steps before offering a restart window. PRE-STAGED means ready to install, not installed or ready to restart.
>
> An immediate "ready" means an immediate window. For an unknown wait or a window starting more than about 30 minutes away, keep HOLD and do not install yet. Within the near-term window, coordinate INSTALL NOW so that INSTALLED arrives about 10 minutes before the agreed restart, or promptly for an immediate window; do not install 30 minutes early and then hit the 15-minute rollback.
>
> Once that readiness word and the coordinators' quiet-window conditions hold, the Engram coordinator sends the named Merger INSTALL NOW with the exact artifact and window/request identity. The Merger installs under existing authority and immediately returns INSTALLED to BOTH coordinators for that same window: actual installed path, SHA256, build/source identity, install time and backup location, verified by readback. A staged file, an INSTALL NOW send receipt or a different window's installation is not this acknowledgement.
>
> If install fails, its acknowledgement is missing, the window changes or the old build is restored, withdraw any prior release and keep HOLD.

**Non-hashing replacement for `PRE-STAGED` and `INSTALLED` (under Greg's 2026-11-30 file-hashing ban):** Do **not** compute or require `SHA256` / executable hashes on disk. Instead, split readback verification by stage (and bind the agreed window/request identity at release):
- **`PRE-STAGED` (recorded before offering a restart window and before `INSTALL NOW`):**
  1. retained staged artifact path (kept intact through `INSTALLED` readback), planned install destination path, backup/rollback location, and cutover steps,
  2. staged binary self-reported build/version/schema identity read back directly from the staged path (e.g., `<staged-engram-path> --version`), and
  3. exact clean Engram `master` commit and `landed_source_id` (`engram source --root <clean Engram checkout> --json`) from which the staged artifact was built.
- **`INSTALLED` (returned immediately after `INSTALL NOW` for the agreed window/request and verified by both coordinators against `PRE-STAGED` before `restart now`):**
  1. actual installed executable path and actual backup location (matching the planned destination and rollback plan),
  2. direct non-hashing byte-for-byte comparison confirming the installed executable matches the retained staged artifact bytes (`fc.exe /b <staged-engram-path> <installed-engram-path>` on Windows or `cmp <staged-engram-path> <installed-engram-path>` on POSIX, exit `0`, without computing file hashes),
  3. installed binary self-reported build/version/schema identity read back directly from the actual installed path (e.g., `<installed-engram-path> --version`, matching `PRE-STAGED`),
  4. the same Engram `master` commit and `landed_source_id`, and
  5. install time (UTC) and exact agreed window/request identity.
