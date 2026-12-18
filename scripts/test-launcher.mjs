#!/usr/bin/env node
// One execution, durable logs, one completion. Notification retries never run tests.
import { spawn, spawnSync } from "node:child_process";
import { createHash, randomBytes, randomUUID } from "node:crypto";
import fs, {
  constants,
  accessSync,
  closeSync,
  createReadStream,
  existsSync,
  fsyncSync,
  linkSync,
  mkdirSync,
  openSync,
  readFileSync,
  realpathSync,
  renameSync,
  statSync,
  unlinkSync,
  writeFileSync,
} from "node:fs";
import nodePath, { basename, delimiter, dirname, isAbsolute, join, relative, resolve } from "node:path";
import { availableParallelism } from "node:os";
import { fileURLToPath } from "node:url";
import { isDeepStrictEqual } from "node:util";
import { isolatedGitEnvironment, withoutGitOverrides } from "./git-environment.mjs";
import { captureCommitInputStatus, compareSourceIds, sourceBinaryPath, sourceIdsEqual, sourceIdDifference,
  sourceOwnerPinValid, sourceIdLimitations, encodeRunRecord, encodeTerminalRunResult,
  refuseRunSource } from "./test-launcher-input.mjs";
import {
  applyTestTempEnvironment,
  cleanupLauncherTestTemp,
  prepareLauncherTestTemp,
  processMayBeAlive,
  wslDirectWin32EnvConflictError,
} from "./test-temp-root.mjs";
import { registerTestRun, validateRunRegistration, validateRegistrationContext, boundedStateLockEvidence, sourceOwnerMetadata, hasTermalContext, validateRequestMessageId } from "./test-run-registration.mjs";
import {
  durationReportKinds,
  durationBudgetMs,
  slowFileBudgetMs,
  durationReportPlan,
  durationSummaryLines,
  nodeDurationReporterFile,
  nodeDurationReporterUrl,
  readDurationReport,
} from "./test-durations.mjs";
import {
  accountingSummaryLines,
  accountVitestArtifact,
  categoryName,
  loadCategoryManifest,
  partialCheckLabel,
  resolveCategory,
} from "./test-categories-plan.mjs";
import {
  cargoConfigTexts,
  focusedCountSummaryLines,
  focusedTestCounts,
  focusedTestThreads,
  stageUsesDirectWin32Interop,
  windowsFixtureBudgetPlan,
  wslDirectWin32StageEnvConflict,
} from "./test-counts.mjs";
import { runOwnedCommand, recoveredPosixCleanup, OwnerCleanupPending, OWNER_RESPONSE_CHARACTER_LIMIT, OWNER_STDERR_CHARACTER_LIMIT } from "./test-process-owner.mjs";
import { watchCommandProgress } from "./test-command-progress.mjs";
import { cancelKeyEnvironment, requestPrivateCancellation, requestRunCancellation, scrubCancellationEnvironment,
  usesPrivateCancellation, watchRunCancellation } from "./test-run-cancellation.mjs";
import { bootstrapUiDependencies } from "./test-ui-bootstrap.mjs";
import {
  applyStageEnvironment,
  categoryStageDeclaration,
  fullGateDeclarations,
  liveStageDeclaration,
  liveTestSelection,
  ownedStageLaunchPlan,
  stageRecord,
} from "./test-stage-plan.mjs";
import {
  captureSourceMetadata,
  sourceMetadataFromIdentity,
  cargoConfigSelectsRustc,
  compilerWrapperInEnvironment,
  parseRustupActiveToolchain,
  pendingToolchain,
  preflightVersion,
  unknownSource,
} from "./test-launcher-source.mjs";

export { captureSourceMetadata };

const script = fileURLToPath(import.meta.url);
const repository = resolve(dirname(script), "..");
const diagnosticLimit = 2400;
const readJson = (path) => JSON.parse(readFileSync(path, "utf8"));
// Select launcher input before registration, independently of the host's
// ordinary source-basis default. Explicit commit remains strict; plain opts out.
export const ORDINARY_COMMIT_INPUT_DEFAULT = true;
const helperTestPlan = readJson(new URL("./test-launcher-helper-plan.json", import.meta.url));
export const helperTestFiles = Object.freeze(helperTestPlan.files);
// The helper tests' one liveness guard: the runner's per-test timeout. The
// tests wait for their processes by events (exit, close, readiness, a barrier
// file), never by a deadline, so a slow host only makes them slower. A test
// still running at this bound is hung, and its fixture directory is kept for
// diagnosis (scripts/test-fixture-cleanup.mjs). It is sized as a hang
// detector, not a performance bound: the slowest helper test measured about
// 45 s on a loaded gate host (2026-10-09), and this is over 13 times that.
// A timeout does not stop what the hung test started, so --test-force-exit
// ends each test process once its tests have finished; fixture processes
// waiting on a barrier then see their owner gone and exit too, and the stage
// ends.
export const HELPER_TEST_HANG_GUARD_MS = helperTestPlan.timeoutMs;
// The helper stage's own arguments, as its declaration holds them: the gate
// has no second list.
export const helperTestArgs = fullGateDeclarations()
  .find(({ name }) => name === "node-helper-tests").args;
// Also consumed by real-launcher fixtures that copy the runtime helpers.
export const helperSupportFiles = Object.freeze([
  "scripts/source-id-budget.mjs",
  "scripts/source-id-budget-ms.json",
  "scripts/engram-call-budget-ms.json",
  "scripts/cleanup-report.mjs",
  "scripts/export-review-attempt.mjs",
  nodeDurationReporterFile,
  "scripts/git-environment.mjs",
  "scripts/test-categories-plan.mjs",
  "scripts/test-counts.mjs",
  "scripts/test-durations.mjs",
  "scripts/test-fixture-cleanup.mjs",
  "scripts/test-launcher.mjs",
  "scripts/test-launcher-helper-plan.json",
  "scripts/test-launcher-source.mjs",
  "scripts/test-launcher-input.mjs",
  "scripts/test-launcher-registration-fixtures.mjs",
  "scripts/test-launcher-source-owner-fixture.mjs",
  "scripts/test-launcher-lifecycle-tests.mjs",
  "scripts/test-launcher-test-fixtures.mjs",
  "scripts/test-stage-plan.mjs",
  "scripts/test-stage-plan-tests.mjs",
  "scripts/test-process-owner.mjs",
  "scripts/test-process-owner-windows.mjs",
  "scripts/test-process-owner-posix.mjs",
  "scripts/test-process-owner-windows.ps1",
  "scripts/test-process-owner-windows.cs",
  "scripts/test-command-progress.mjs",
  "scripts/test-run-cancellation.mjs",
  "scripts/test-run-registration.mjs",
  "scripts/test-ui-bootstrap.mjs",
  "scripts/test-ui-bootstrap-fixtures.mjs",
  "scripts/test-temp-root.mjs",
  "scripts/windows-fixture-directory-budget.json",
  "scripts/vitest-resource-preflight.mjs",
  "scripts/check-doc-links.mjs",
]);

// On Windows, renaming a file over another fails while any other handle on
// the target is open, even one that shares delete: a host reading a run's
// results.json at that moment is enough. The replace waits for such a reader
// within a short budget, retrying only the rename of a temporary that is
// already complete, so a reader always sees the previous whole file or the
// new one. It never retries the run or any stage.
export const RENAME_SHARING_BUDGET_MS = 2000;
export const RENAME_SHARING_FIRST_BACKOFF_MS = 10;
export const RENAME_SHARING_MAX_BACKOFF_MS = 200;
const RENAME_SHARING_ERRORS = new Set(["EPERM", "EACCES", "EBUSY"]);

function sleepSync(milliseconds) {
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, milliseconds);
}

// Renames `temporary` over `path`. On Windows a sharing violation is retried
// with doubling backoff while the budget lasts: no attempt starts once it is
// spent, even when a holder lets go later, and then the first error is
// thrown. Any other error, or any error elsewhere, is thrown at once.
export function replaceAtomically(temporary, path, {
  platform = process.platform,
  now = () => performance.now(),
  sleep = sleepSync,
  budgetMs = RENAME_SHARING_BUDGET_MS,
} = {}) {
  const started = now();
  let backoff = RENAME_SHARING_FIRST_BACKOFF_MS;
  let firstError;
  for (;;) {
    try {
      renameSync(temporary, path);
      return;
    } catch (error) {
      if (platform !== "win32" || !RENAME_SHARING_ERRORS.has(error.code)) throw error;
      firstError ??= error;
      const remaining = budgetMs - (now() - started);
      if (remaining <= 0) throw firstError;
      sleep(Math.min(backoff, remaining));
      backoff = Math.min(backoff * 2, RENAME_SHARING_MAX_BACKOFF_MS);
      // A sleep may overrun the budget; the deadline holds regardless.
      if (now() - started >= budgetMs) throw firstError;
    }
  }
}

export function save(path, value, replace = {}) {
  const artifact = basename(path);
  let sourceRefusal;
  if (artifact === "results.json" && value.state === "running" && value.sourceIdBefore) {
    try { reserveResultSource(value, dirname(path), value.sourceIdBefore); }
    catch (error) {
      if (error.code !== "RUN_RECORD_OUTPUT_LIMIT") throw error;
      sourceRefusal = error;
      refuseRunSource(value, artifact);
      value.ended = new Date().toISOString();
      attachFailureInvestigation(value, dirname(path));
    }
  }
  const bytes = artifact === "results.json" && isTerminal(value)
    ? encodeTerminalRunResult(value)
    : ["request.json", "input.json", "results.json"].includes(artifact)
      ? encodeRunRecord(value, artifact) : Buffer.from(`${JSON.stringify(value)}\n`, "utf8");
  const temporary = `${path}.${process.pid}.${randomUUID()}.tmp`;
  try {
    writeFileSync(temporary, bytes, { flag: "wx" });
    replaceAtomically(temporary, path, replace);
  } finally {
    try {
      unlinkSync(temporary);
    } catch (error) {
      if (error.code !== "ENOENT") throw error;
    }
  }
  // Persist the bounded refusal before stopping setup or the stage loop.
  if (sourceRefusal) throw sourceRefusal;
}

// A result is terminal once it records how the run ended; anything else is
// UNKNOWN (running or interrupted), never a pass.
function isTerminal(result) {
  return ["passed", "failed"].includes(result?.state) &&
    Boolean(result.ended) && Number.isInteger(result.exitCode);
}

function failureInvestigation(runDir) {
  return {
    status: "required",
    runDir,
    action: "Preserve this failed run, state falsifiable hypotheses, use focused discriminating diagnostics, classify the root cause, and fix confirmed test or runner defects without another approval round trip.",
    retryPolicy: "A passing retry is not a diagnosis or closure. Do not auto-retry, weaken or ignore tests, inflate timeouts, or change product semantics without authority.",
  };
}

function attachFailureInvestigation(result, runDir) {
  if (result.state === "failed" && !result.cancelled && !result.failureInvestigation) {
    result.failureInvestigation = failureInvestigation(runDir);
  }
}

// Reserve the known two-observation shape and bounded terminal refusal fields.
// Future stage metadata is checked again when it is actually known; this is
// not a new source-size quota or a claim to bound metadata-only overflow.
function reserveResultSource(result, runDir, sourceId) {
  const projected = { ...result, sourceIdBefore: sourceId, sourceIdAfter: sourceId,
    ...(result.input ? { input: { ...result.input } } : {}),
    ended: new Date().toISOString(), state: "failed", exitCode: 1 };
  refuseRunSource(projected, "results.json");
  // refuseRunSource marks an unavailable endpoint. Reserve the matching full
  // endpoint as well, so a normal equal completion can be persisted.
  projected.sourceIdAfter = sourceId;
  projected.error = "\0".repeat(diagnosticLimit);
  if (result.input) projected.input = { ...result.input, eligible: false,
    unavailableReason: "\0".repeat(diagnosticLimit) };
  attachFailureInvestigation(projected, runDir);
  encodeRunRecord(projected, "results.json");
}

function boundedRunError(message, runDir) {
  const text = String(message);
  if (text.length <= diagnosticLimit) return text;
  // A stage's raw output is never a launcher diagnostic destination. Each
  // exclusive private file is owned by this write, and failure is evidence
  // about the diagnostic only; it cannot suppress core terminal publication.
  const name = `launcher.diagnostic-${randomUUID()}.log`;
  let suffix;
  try {
    writeFileSync(join(runDir, name), `${text}\n`, { flag: "wx", mode: 0o600 });
    suffix = ` [full diagnostic in ${name}]`;
  } catch (error) {
    const code = typeof error?.code === "string" && /^[A-Z0-9_]{1,32}$/u.test(error.code)
      ? error.code : "write_failed";
    suffix = ` [full diagnostic unavailable: ${code}]`;
  }
  return text.slice(0, diagnosticLimit - suffix.length) + suffix;
}

function unavailableDuration(report) {
  const { kind, budgetMs, fileBudgetMs, artifact } = report;
  return { kind, budgetMs, fileBudgetMs, ...(artifact ? { artifact } : {}), status: "unavailable",
    reason: "results.json: output_limit; duration summary unavailable; complete raw duration artifact retained" };
}

// Project existing bounded command facts before spawn. No projected value is
// persisted: unknown numbers and diagnostic text use their longest JSON form.
// Optional duration lists are handled from their actual artifact after close;
// verdict-affecting accounting is never removed by this reservation.
function reserveCommandResult(result, entry, field, index, runDir, sourceId, { owned = false, report } = {}) {
  const integer = -Number.MAX_VALUE;
  const diagnostic = "\0".repeat(diagnosticLimit);
  const completed = { ...entry, state: "failed", ended: new Date().toISOString(), code: integer,
    signal: "SIGRTMAX+2147483647", interrupted: true, error: diagnostic,
    diagnostics: { text: diagnostic, truncated: true, fallback: "no recognized diagnostic; bounded failure tail" },
    tests: { runner: "cargo-libtest", passed: integer, failed: integer, ignored: integer },
    testThreads: { source: "scripts/test-rust.sh", threads: integer, availableParallelism: integer } };
  if (report) completed.durations = unavailableDuration({ kind: report.kind, artifact: report.artifact,
    budgetMs: durationBudgetMs, fileBudgetMs: slowFileBudgetMs });
  if (owned) {
    const log = entry.log;
    const ledger = `${log}.owner-result.json`;
    Object.assign(completed, {
      nonce: randomUUID(), pid: integer, ownerPid: integer, bootstrapPid: integer, ownerLedger: ledger,
      processOwner: { pid: integer, ledger, nonce: randomUUID(), bootstrapPid: integer },
      ownerDiagnostics: { code: integer, signal: "SIGRTMAX+2147483647",
        stderr: "\0".repeat(OWNER_STDERR_CHARACTER_LIMIT) },
      stall: { state: "unknown", runId: result.runId, stage: entry.name, pid: integer, log,
        inactiveMs: integer, episode: integer, error: diagnostic, observedAt: new Date().toISOString() },
    });
    if (process.platform === "win32") {
      // The native owner JSON line is admitted under a UTF-16 character cap.
      // Its UTF-8 image costs at most three bytes per code unit. Serialization
      // keeps the same closed fields and escaping; parent-only fields above
      // are reserved separately. This also covers its variable job PID list.
      completed.cleanup = { wireReservation: "x".repeat(3 * OWNER_RESPONSE_CHARACTER_LIMIT) };
    } else {
      completed.cleanup = { state: "unresolved", trigger: "\0".repeat(512 + "interrupt: ".length),
        pids: [integer], pidScope: "command root only", ownership: "posix-process-group" };
    }
  }
  const entries = [...result[field]];
  entries[index] = completed;
  reserveResultSource({ ...result, [field]: entries, interrupted: true }, runDir, sourceId);
}

function fitDurationReport(result, entry, runDir, sourceId) {
  if (!entry.durations) return;
  try { reserveResultSource(result, runDir, sourceId); }
  catch (error) {
    if (error.code !== "RUN_RECORD_OUTPUT_LIMIT") throw error;
    entry.durations = unavailableDuration(entry.durations);
  }
}

function windowsGitBash(env) {
  if (env.TERMAL_TEST_GIT_BASH) return env.TERMAL_TEST_GIT_BASH;
  return join(env.ProgramFiles ?? "C:\\Program Files", "Git", "bin", "bash.exe");
}

// The host values a declared stage's record depends on
// (scripts/test-stage-plan.mjs): path rules, the Node the stages run under and
// the shell the Rust wrapper starts in on Windows.
function stageRecordHost(platform, env, node) {
  return { platform, node, gitBash: windowsGitBash(env) };
}

// The full gate's stages, as a run records them: the declared stages
// (scripts/test-stage-plan.mjs) on the described host. `node` is the Node
// executable the stages run under; it defaults to this process's own, and a
// reader rebuilding another host's plan passes that host's recorded one.
export function requiredStages(platform = process.platform, env = process.env, node = process.execPath) {
  const host = stageRecordHost(platform, env, node);
  return fullGateDeclarations().map((declaration) => stageRecord(declaration, host));
}

// The command and directory a run records for each of `stages`, rebuilt from
// the values that tie them to one host: its path rules (`platform`), its
// repository root, run directory and duration reporter URL, and the absolute
// executable each stage's command resolved to there (`executables`, by stage
// name, as the run records it). It launches nothing. A reader compares a
// run's recorded stage entries with these exactly; any difference is a
// different gate.
export function expectedStageEntries(stages, { platform, root, runDir, reporterUrl, executables }) {
  const path = platform === "win32" ? nodePath.win32 : nodePath.posix;
  return stages.map((stage) => {
    const resolved = Object.hasOwn(executables ?? {}, stage.name) ? executables[stage.name] : undefined;
    if (typeof resolved !== "string") {
      throw new Error(`no recorded executable for stage ${stage.name}: ${stage.command}`);
    }
    const report = durationReportPlan(stage, runDir, { path, reporterUrl });
    const args = report ? [...report.prefix, ...stage.args, ...report.suffix] : stage.args;
    return { name: stage.name, command: [resolved, ...args], cwd: path.resolve(root, stage.cwd ?? ".") };
  });
}

const planPlatforms = ["win32", "darwin", "linux"];

// The full gate's stages and the exact stage entries a run of them on the
// described host records (`expectedStageEntries`). Every host-bound value is
// an input, never this host's: `platform`, `node` (the stages' Node),
// `gitBash` (Windows only), `root`, `runDir`, `reporterUrl` and
// `executables`, as the compared run recorded them. It reads and runs
// nothing.
export function fullGatePlan(input) {
  if (!input || typeof input !== "object" || !planPlatforms.includes(input.platform)) {
    throw new Error(`plan platform must be one of ${planPlatforms.join(", ")}`);
  }
  for (const key of ["node", "root", "runDir", "reporterUrl"]) {
    if (typeof input[key] !== "string" || !input[key]) throw new Error(`plan ${key} must be a nonempty string`);
  }
  if (input.platform === "win32" && (typeof input.gitBash !== "string" || !input.gitBash)) {
    throw new Error("a Windows plan needs the run's gitBash");
  }
  if (!input.executables || typeof input.executables !== "object") {
    throw new Error("plan executables must map stage names to executables");
  }
  const stages = requiredStages(input.platform, { TERMAL_TEST_GIT_BASH: input.gitBash }, input.node);
  return { planSchema: 1, stages, entries: expectedStageEntries(stages, input) };
}

// One UI category run: that Vitest project alone, under the same
// configuration the full gate uses, accounted the same way.
export function categoryStage(project) {
  return stageRecord(categoryStageDeclaration(project),
    stageRecordHost(process.platform, process.env, process.execPath));
}

// The per-project rows of a Vitest stage, from the report this same run wrote.
// Never throws: a manifest or report that cannot be read leaves the
// accounting unknown, which the caller treats as not complete.
async function accountUiProjects(root, stage, report) {
  try {
    if (report?.kind !== "vitest-json") {
      throw new Error("UI project accounting needs the stage's Vitest JSON report");
    }
    const manifest = await loadCategoryManifest(root);
    const accounted = stage.uiProjects === "all"
      ? manifest.projects.map((project) => project.name)
      : stage.uiProjects;
    for (const name of accounted) {
      if (!manifest.projects.some((project) => project.name === name)) {
        throw new Error(`ui/test-categories.ts declares no project ${name}`);
      }
    }
    return accountVitestArtifact({ manifest, uiRoot: stage.cwd, accounted, artifact: report.artifact });
  } catch (error) {
    return { status: "unknown", reason: error.message, problems: [], projects: [] };
  }
}

const validUiProjects = (value) => value === undefined || value === "all" ||
  (Array.isArray(value) && value.length > 0 &&
    value.every((name) => typeof name === "string" && /^[a-z][a-z0-9-]*$/u.test(name)));

export function requiredFiles(root = repository) {
  return [
    join(root, "scripts", "test-rust.sh"),
    join(root, "ui", "package.json"),
    join(root, "ui", "package-lock.json"),
    ...[...helperTestFiles, ...helperSupportFiles].map((path) => join(root, path)),
    join(root, "ui", "node_modules", "typescript", "bin", "tsc"),
    join(root, "ui", "node_modules", "vitest", "vitest.mjs"),
    join(root, "ui", "test-categories.ts"),
  ];
}

export function categoryRequiredFiles(root = repository) {
  return [
    join(root, "scripts", "test-categories-plan.mjs"),
    join(root, "ui", "test-categories.ts"),
    join(root, "ui", "node_modules", "vitest", "vitest.mjs"),
  ];
}

/**
 * The named tests of a pinned live run, validated before any run directory
 * exists: each a full test path inside the root_recovery_live suite, with no
 * repeats. No names selects the whole suite.
 */
export function liveTestNames(names) {
  return liveTestSelection(names);
}

// The live stage as a run records it; a selection `liveTestNames` refuses is
// refused here too.
export function liveStage(platform = process.platform, env = process.env, names = []) {
  return stageRecord(liveStageDeclaration(names), stageRecordHost(platform, env, process.execPath));
}

/**
 * The named tests a filtered live stage's log shows no result for, read
 * from libtest's per-test lines, or every name when the counts do not cover
 * exactly the named tests. An empty list means each named test ran once.
 *
 * Named live tests run one at a time, so libtest prints `test NAME ... `
 * and then the status. Output the test writes outside libtest's capture,
 * such as a child process's diagnostics, can land in between and push the
 * status onto a line of its own. The started name is therefore kept until
 * its status arrives: on the same line, or later as a line that is exactly
 * `ok` or `FAILED`. Another test's start or the terminal count ends the
 * wait, leaving that name without a result.
 */
export function missingLiveTests(names, log) {
  const counts = focusedTestCounts(log);
  const ran = new Set();
  let started = null;
  for (const raw of log.split(/\r?\n/u)) {
    // eslint-disable-next-line no-control-regex
    const plain = raw.replace(/\u001b\[[0-9;?]*[A-Za-z]/gu, "").trim();
    const line = /^test (\S+) \.\.\.(?: (.*))?$/u.exec(plain);
    if (line) {
      const rest = line[2] ?? "";
      started = null;
      if (/^(?:ok|FAILED)\b/u.test(rest)) ran.add(line[1]);
      // Any other libtest status (`ignored`) is final; anything else is
      // output that interrupted the line before its status.
      else if (!/^ignored\b/u.test(rest)) started = line[1];
      continue;
    }
    if (started !== null && /^(?:ok|FAILED)$/u.test(plain)) {
      ran.add(started);
      started = null;
    } else if (/^test result: /u.test(plain)) {
      started = null;
    }
  }
  const missing = names.filter((name) => !ran.has(name));
  if (missing.length) return missing;
  return counts && counts.passed + counts.failed === names.length ? [] : [...names];
}

// The Flutter and Dart SDKs ship their Windows entry points as batch shims.
// A focused `flutter test` or `dart test` is the one command the launcher
// starts through such a shim; it gets no other special handling.
function isSdkBatchTest(command, args) {
  const name = process.platform === "win32" ? basename(command).toLowerCase() : basename(command);
  const shim = process.platform === "win32" && ["flutter.bat", "dart.bat", "dart.exe"].includes(name);
  return args[0] === "test" && (name === "flutter" || name === "dart" || shim);
}

function executable(command, cwd, env, batch = false) {
  const path = Object.entries(env).find(([key]) => key.toLowerCase() === "path")?.[1] ?? "";
  const bases = /[\\/]/u.test(command) || isAbsolute(command)
    ? [resolve(cwd, command)]
    : path.split(delimiter).filter(Boolean).map((part) => join(part, command));
  // Only a focused SDK test command can resolve its native batch shims.
  for (const base of bases) {
    const candidates = process.platform === "win32"
      ? batch && basename(command).toLowerCase() === "flutter"
        ? [`${base}.bat`]
        : [base, `${base}.exe`, ...(batch ? [`${base}.bat`] : [])]
      : [base];
    for (const candidate of candidates) {
      try {
        if (process.platform === "win32" && !/\.exe$/iu.test(candidate)
            && !(batch && /\.bat$/iu.test(candidate))) continue;
        if (!statSync(candidate).isFile()) continue;
        accessSync(candidate, process.platform === "win32" ? constants.F_OK : constants.X_OK);
        return candidate;
      } catch {
        // Try the next PATH entry.
      }
    }
  }
  throw new Error(`executable not found: ${command}; check PATH or supply the shell explicitly`);
}

function requiredFile(path) {
  const metadata = statSync(path);
  if (!metadata.isFile()) throw new Error(`required file is not a file: ${path}`);
}

export function resolveStageDirectoryPath(root, cwd, pathOps = nodePath) {
  if (cwd !== undefined && typeof cwd !== "string") {
    throw new Error("stage cwd must be a repository-relative string");
  }
  const directory = pathOps.resolve(root, cwd ?? ".");
  const fromRoot = pathOps.relative(root, directory);
  if (fromRoot === ".." || fromRoot.startsWith(`..${pathOps.sep}`) || pathOps.isAbsolute(fromRoot)) {
    throw new Error(`stage cwd escapes repository root: ${cwd}`);
  }
  return directory;
}

function assertStageDirectoryExists(directory) {
  if (!statSync(directory).isDirectory()) {
    throw new Error(`stage cwd is not a directory: ${directory}`);
  }
  return directory;
}


// Keep artifacts in this worktree's administrative directory, including for
// linked worktrees. Validate Git's one-line reply before creating any files;
// older Git can echo an unsupported option while still exiting successfully.
function gitRunDirectory(root, env) {
  const git = spawnSync(
    "git",
    ["rev-parse", "--absolute-git-dir"],
    { cwd: root, env, encoding: "utf8", windowsHide: true },
  );
  if (git.error || git.status !== 0) {
    throw new Error(`cannot locate Git run directory: ${git.error?.message ?? git.stderr}`);
  }
  // Remove only the line terminator; spaces can belong to the directory name.
  const directory = typeof git.stdout === "string" ? git.stdout.replace(/\r?\n$/u, "") : "";
  if (!directory || !isAbsolute(directory) || /[\u0000-\u001f\u007f-\u009f\u2028\u2029]/u.test(directory)) {
    throw new Error("cannot locate Git run directory: Git must return one nonempty absolute directory path");
  }
  let canonicalDirectory;
  try {
    canonicalDirectory = realpathSync.native(directory);
    if (!statSync(canonicalDirectory).isDirectory()) throw new Error("not a directory");
  } catch {
    throw new Error("cannot locate Git run directory: Git administrative directory is unavailable or inaccessible");
  }
  return join(canonicalDirectory, "review-runs");
}

export async function createRun({
  root = repository,
  stages,
  notifyTo,
  requiredBinaryEnv = [],
  prerequisiteFiles = [],
  needsCargo = false,
  liveEngram,
  full = false,
  scope,
  detached = false,
  input: runInput,
  requestMessageId,
  automaticInput = false,
  onRunCreated,
  // The committed-input status reader; tests replace it to act between the
  // reads.
  commitInputStatus = captureCommitInputStatus,
  // The registration wait for a store in repair; tests shorten its pauses.
  registrationWait,
}, env = process.env) {
  let plainInputReason = runInput === "plain" ? "explicit --input plain" : undefined;
  // A committed-input launch (explicit, or automatic until it selects plain)
  // refused before it has a run directory has no summary, so the refusal
  // itself names the correction. Usage errors keep their own fix.
  const refusedBeforeRegistration = (error) => (
    runInput === "commit" || (automaticInput && runInput === undefined && plainInputReason === undefined)
      ? new Error(`${error.message}; ${registrationCorrection}`, { cause: error })
      : error);
  if (requestMessageId !== undefined) {
    validateRequestMessageId(requestMessageId);
    if (scope !== undefined || liveEngram !== undefined) {
      throw new Error("selected test requests support only full or focused mode");
    }
    try {
      if (!hasTermalContext(env)) throw new Error("selected test requests require their native TermAl host");
      validateRegistrationContext(env);
    } catch (error) { throw refusedBeforeRegistration(error); }
  }
  if (runInput !== undefined && !["commit", "plain"].includes(runInput)) {
    throw new Error(`unsupported run input: ${runInput}`);
  }
  const normalizedRoot = resolve(root);
  const gitEnv = isolatedGitEnvironment(env);
  let notification;
  try {
    notification = notifyTo === undefined
      ? undefined
      : validateNotification({ notifyTo, owner: env.TERMAL_SESSION_ID, root: normalizedRoot }, env);
  } catch (error) {
    // A partial host identity is a registration refusal even when detached
    // notification validation notices it first, and so is no host at all: a
    // notification needs one, and so does credit. A valid host context keeps
    // the notification's own diagnostic, a usage error (docs/test.md).
    try { validateRegistrationContext(env); } catch (refusal) { throw refusedBeforeRegistration(refusal); }
    if (!hasTermalContext(env)) throw refusedBeforeRegistration(error);
    throw error;
  }
  let sourceOwner;
  let sourceBinary;
  let typedLaunchStamp;
  try {
    const launchAdmission = !detached && runInput !== "plain"
      && requestMessageId === undefined && scope === undefined && liveEngram === undefined;
    const startup = await sourceOwnerMetadata(env, { launchAdmission });
    sourceOwner = launchAdmission ? startup?.pin : startup;
    typedLaunchStamp = launchAdmission ? startup?.typedLaunchStamp : undefined;
    sourceBinary = sourceOwner?.binaryPath ?? sourceBinaryPath(env);
  } catch (error) {
    // Registering for credit needs the same metadata, which an unconfigured
    // project cannot supply, so that typed refusal names its own remedy in
    // every input mode. Every other refusal keeps the existing correction.
    if (error.sourceOwnerUnconfigured) throw new Error(`${error.message}; ${sourceOwnerRemedy}`, { cause: error });
    throw refusedBeforeRegistration(error);
  }
  const sourceEnv = sourceObservationEnvironment(env, sourceBinary);
  const captureInput = () => commitInputStatus(normalizedRoot, sourceEnv, { pin: sourceOwner });
  let commitInput;
  let inputFailure;
  if (automaticInput && runInput === undefined) {
    try {
      const observed = await captureInput();
      commitInput = observed;
      if (commitInputStatusClean(observed)) {
        runInput = "commit";
      } else {
        plainInputReason = boundedInputReason(commitInputNotCleanReason(observed));
      }
    } catch (error) {
      // Plain execution still requires available, equal complete source values.
      inputFailure = error;
      plainInputReason = boundedInputReason(`committed-input admission unavailable: ${error.message}`);
    }
  }
  if (typedLaunchStamp !== undefined && (runInput !== "commit" || detached)) {
    throw refusedBeforeRegistration(new Error("automatic typed launches require a foreground committed input"));
  }
  const runId = `test-${randomUUID()}`;
  let runDir;
  try {
    runDir = join(gitRunDirectory(normalizedRoot, gitEnv), runId);
    mkdirSync(runDir, { recursive: true });
  } catch (error) { throw refusedBeforeRegistration(error); }
  const request = {
    runId,
    root: normalizedRoot,
    sourceBinary,
    ...(sourceOwner ? { sourceOwner } : {}),
    stages,
    notifyTo: notification?.notifyTo,
    requiredBinaryEnv,
    prerequisiteFiles,
    needsCargo,
    liveEngram,
    full,
    // A partial check says so in every artifact; only `full` is the gate.
    ...(scope ? { scope } : {}),
    // The ordinary committed-input flow (docs/test.md); absent is the
    // staged/freeze lane.
    ...(runInput === "commit" ? { input: runInput } : {}),
    ...(requestMessageId === undefined ? {} : { requestMessageId }),
    ...(typedLaunchStamp === undefined ? {} : { typedLaunchStamp }),
    // Read by TermAl's run index (docs/features/test-runs.md): whether the
    // stages run in a detached worker, and the process that stands for the
    // run until a worker records its own pid in results.json.
    detached,
    creatorPid: process.pid,
    owner: notification?.owner ?? env.TERMAL_SESSION_ID ?? null,
    started: new Date().toISOString(),
  };
  // Until both first records are written the run has no usable summary.
  try {
    save(join(runDir, "request.json"), request);
    save(join(runDir, "results.json"), {
      runId,
      state: "running",
      started: request.started,
      // The admitted source value is measured below, before any stage.
      source: unknownSource("not_yet_measured"),
      sourceIdBefore: null,
      sourceIdAfter: null,
      ...(plainInputReason ? { inputSelection: { kind: "plain", reason: plainInputReason } } : {}),
      preflight: [],
      ...(scope ? { scope } : {}),
      stages: (stages ?? []).map(({ name, liveTests }) => ({
        name,
        state: "unrun",
        ...(liveTests?.length ? { liveTests: [...liveTests] } : {}),
      })),
    });
  } catch (error) { throw refusedBeforeRegistration(error); }
  onRunCreated?.(runDir);
  try {
    request.registration = await registerTestRun(request, runDir, env, registrationWait);
    save(join(runDir, "request.json"), request);
  } catch (error) {
    const pending = error.durabilityPending;
    const stateLock = boundedStateLockEvidence(error.stateLock);
    // A store in repair names its own cause and fix; the claim is not at fault.
    // Either way a committed-input refusal ends with the correction for credit,
    // after the run directory in the CLI refusal.
    const committed = request.input === "commit";
    const cause = !committed || error.storeTransient ? error.message
      : `${error.message}; if the named claim lapsed or changed, renew the claim or name the source root again; use --input plain for a run without verification credit`;
    const correction = error.storeTransient ? registrationCorrection : `for credit, ${registrationCorrection}`;
    const message = !committed ? cause
      : error.storeTransient ? `${cause}; ${correction}` : `${cause}, or ${correction}`;
    // The refusal and its correction reach the caller even when the run's
    // failure result cannot be written; the write failure is named beside them.
    let unsaved = "";
    try {
      const result = readJson(join(runDir, "results.json"));
      Object.assign(result, {
        state: "failed", exitCode: 1, ended: new Date().toISOString(),
        error: message,
        registration: { state: pending ? "pending" : "failed", reason: error.message,
          ...(pending ? { pending } : {}), ...(stateLock ? { stateLock } : {}),
          ...(error.storeTransient ? { storeTransient: true } : {}) },
      });
      save(join(runDir, "results.json"), result);
    } catch (artifactError) {
      unsaved = ` (its failure result could not be saved: ${artifactError.message})`;
    }
    const failure = new Error(committed
      ? `${cause}; run directory: ${runDir}${unsaved}; ${correction}`
      : `${message}; run directory: ${runDir}${unsaved}`, { cause: error });
    if (pending) failure.durabilityPending = pending;
    if (stateLock) failure.stateLock = stateLock;
    throw failure;
  }
  try {
    if (inputFailure) throw inputFailure;
    // Refuses the run as not clean before it: no stage runs.
    const refuseNotClean = (status, when) => {
      const result = readJson(join(runDir, "results.json"));
      const skipped = status.skipped ?? [];
      const filters = status.filters ?? [];
      const gitlinks = status.gitlinks ?? [];
      Object.assign(result, {
        state: "failed",
        exitCode: 1,
        ended: new Date().toISOString(),
        input: {
          kind: "commit",
          cleanBefore: false,
          dirtyPaths: status.entries,
          ...(skipped.length ? { skippedPaths: skipped } : {}),
          ...(filters.length ? { filters } : {}),
          ...(gitlinks.length ? { gitlinks } : {}),
        },
        error: `committed-input run refused: the checkout is not clean before the run${when} (${commitInputNotCleanReason(status)}); no stage ran`,
      });
      attachFailureInvestigation(result, runDir);
      save(join(runDir, "results.json"), result);
      return runDir;
    };
    if (request.input === "commit") {
      commitInput ??= await captureInput();
      if (!commitInputStatusClean(commitInput)) return refuseNotClean(commitInput, "");
      const result = readJson(join(runDir, "results.json"));
      result.input = { kind: "commit", commit: commitInput.commit, cleanBefore: true };
      save(join(runDir, "results.json"), result);
    }
    const input = commitInput ?? await captureInput();
    if (!sourceIdsEqual(input.sourceId, input.sourceId)) throw new Error("source_id is unavailable or malformed; no stage ran");
    const initial = readJson(join(runDir, "results.json"));
    initial.source = sourceMetadataFromIdentity(normalizedRoot, input, env);
    // Check all copies before publishing a source-bound request. In particular,
    // a one-copy request fit alone does not establish a two-copy result fit.
    encodeRunRecord({ ...request, sourceId: input.sourceId }, "request.json");
    const inputRecord = { root: input.root, sourceId: input.sourceId };
    encodeRunRecord(inputRecord, "input.json");
    reserveResultSource(initial, runDir, input.sourceId);
    save(join(runDir, "input.json"), inputRecord);
    request.sourceId = input.sourceId;
    save(join(runDir, "request.json"), request);
    save(join(runDir, "results.json"), initial);
  } catch (error) {
    const result = readJson(join(runDir, "results.json"));
    Object.assign(result, {
      state: "failed",
      exitCode: 1,
      ended: new Date().toISOString(),
      error: error.message,
    });
    if (error.code === "RUN_RECORD_OUTPUT_LIMIT") refuseRunSource(result, error.artifact);
    attachFailureInvestigation(result, runDir);
    save(join(runDir, "results.json"), result);
  }
  return runDir;
}

const cacheDirectoryTag = [
  "Signature: 8a477f597d28d172789f06886806bc55",
  "# This file is a cache directory tag created by TermAl's test launcher for Cargo's build directory.",
  "# For information about cache directory tags see https://bford.info/cachedir/",
  "",
].join("\n");

// Cargo makes a missing build directory through a sibling named after it plus
// random characters, tags it, and renames it into place. A host that watches
// the worktree while a run is going ignores `target` but not that sibling, so
// the first build in a fresh worktree would read as a source change during
// the run. When Git ignores `target` at the root, so that making it cannot
// change the frozen input, the launcher makes it before any stage, tagged as
// Cargo tags it, and leaves Cargo nothing to create. A build directory set
// elsewhere (CARGO_TARGET_DIR, CARGO_BUILD_TARGET_DIR), one that exists, and
// one Git does not ignore are left as they are. Returns whether it made one.
export function ensureCargoTargetDirectory(root, env = process.env) {
  if (cargoOutputEnvironment(env, "CARGO_TARGET_DIR") ||
      cargoOutputEnvironment(env, "CARGO_BUILD_TARGET_DIR")) return false;
  const target = join(root, "target");
  if (existsSync(target)) return false;
  const ignored = spawnSync("git", ["check-ignore", "--quiet", "target/"], {
    cwd: root,
    env: isolatedGitEnvironment(env),
    windowsHide: true,
  });
  if (ignored.error || ignored.status !== 0) return false;
  mkdirSync(target, { recursive: true });
  try {
    writeFileSync(join(target, "CACHEDIR.TAG"), cacheDirectoryTag, { flag: "wx" });
  } catch (error) {
    if (error.code !== "EEXIST") throw error;
  }
  return true;
}

const gibibyte = 1024n ** 3n;
export const DISK_SPACE_WARNING_BYTES = 100n * gibibyte;
export const FULL_GATE_DISK_FLOOR_BYTES = 50n * gibibyte;

// Match Node's native child environment: Windows keeps the first sorted key
// among case-insensitive duplicates; POSIX preserves case-sensitive names.
function cargoOutputEnvironment(env, name, platform = process.platform) {
  if (platform !== "win32") return env[name];
  const key = Object.keys(env).sort().find((entry) => entry.toUpperCase() === name);
  return key === undefined ? undefined : env[key];
}

// A run's Rust panics are recorded by the test binary itself
// (src/test_support/panic_journal.rs) to this file in the run directory, outside
// libtest's output capture. The record survives a test process abort, which
// loses everything libtest had captured.
export const PANIC_JOURNAL_ENV = "TERMAL_TEST_PANIC_JOURNAL";
export const PANIC_JOURNAL_FILE = "rust-panics.jsonl";
const PANIC_JOURNAL_SUMMARY_RECORDS = 3;
const PANIC_JOURNAL_BACKTRACE_LINES = 12;

function sourceObservationEnvironment(env, sourceBinary) {
  // Match the host's source invocation so the producer uses the same Git
  // configuration at every boundary.
  const sourceEnv = scrubCancellationEnvironment(withoutGitOverrides(env));
  // Keep source helpers out of the caller's compile cache. Stages get a
  // separate cache from the launcher's temporary storage setup.
  for (const key of Object.keys(sourceEnv)) {
    if (key.toUpperCase() === "NODE_COMPILE_CACHE") delete sourceEnv[key];
  }
  sourceEnv.ENGRAM_SOURCE_BINARY = sourceBinary;
  return sourceEnv;
}

// The environment of a run's commands. Panics print backtraces unless the
// caller chose otherwise, and the test binary journals its panics for this
// run. RUST_BACKTRACE=1 on its own would also turn on library backtraces:
// every anyhow error would capture a stack, under std's process-wide
// backtrace lock. So when the launcher sets RUST_BACKTRACE and the caller did
// not set RUST_LIB_BACKTRACE, it also sets RUST_LIB_BACKTRACE=0, std's
// documented "panic backtraces only" pairing. A caller's own choice of either
// variable is kept. On Windows an existing name in another case is replaced,
// never duplicated.
export function runEnvironment(env, runDir, platform = process.platform) {
  const childEnv = isolatedGitEnvironment(scrubCancellationEnvironment({ ...env }));
  const panicBacktrace = cargoOutputEnvironment(env, "RUST_BACKTRACE", platform);
  const libraryBacktrace = cargoOutputEnvironment(env, "RUST_LIB_BACKTRACE", platform);
  if (panicBacktrace === undefined) {
    childEnv.RUST_BACKTRACE = "1";
    if (libraryBacktrace === undefined) childEnv.RUST_LIB_BACKTRACE = "0";
  }
  if (platform === "win32") {
    for (const key of Object.keys(childEnv)) {
      if (key.toUpperCase() === PANIC_JOURNAL_ENV) delete childEnv[key];
    }
  }
  childEnv[PANIC_JOURNAL_ENV] = join(runDir, PANIC_JOURNAL_FILE);
  return childEnv;
}

// A crash, as opposed to an exit: a signal, or a Windows status code such as
// 0xc0000409, which is no ordinary exit code.
function crashed(stage) {
  return Boolean(stage.signal) || (typeof stage.code === "number" && (stage.code < 0 || stage.code > 255));
}

// A Rust stage ended abnormally when its test process did not exit as a pass
// or an ordinary libtest failure.
// - Through cargo: cargo exits 101 for both an ordinary failure and an abort,
//   so the abort is read from cargo's own report about a test binary (one
//   under deps/) in the log: "process didn't exit successfully:
//   `…/deps/termal-….exe` (exit code: 0xc0000409, …)" or "(signal: 6, …)".
//   A build script's failure is not a test process ending.
// - A command that runs the test binary directly: it crashed, and the run's
//   journal shows the binary had the journal hook.
function abnormalRustExit(stage, journalExists) {
  if (stage.state !== "failed") return false;
  const command = stage.command ?? [];
  const throughCargo = stage.name === "rust-tests" ||
    command.some((part) => /(^|[\\/])cargo(\.exe)?$/iu.test(String(part)));
  if (crashed(stage) && (throughCargo || journalExists)) return true;
  if (!throughCargo || !stage.log || !existsSync(stage.log)) return false;
  return /process didn't exit successfully: `[^`]*[\\/]deps[\\/][^`]*` \((?:exit (?:code|status): (?!101\))[^)]*|signal: [^)]*)\)/u
    .test(readFileSync(stage.log, "utf8"));
}

// The journal's panics, oldest first, each with its thread. The hook writes a
// panic line (message, location, backtrace) and then a thread line; they are
// joined by process id and sequence. A panic whose thread line never came, or
// a line the abort cut short, is kept or skipped, never guessed at.
function journalPanics(text) {
  const lines = text.split("\n").flatMap((line) => {
    try { return line.trim() ? [JSON.parse(line)] : []; } catch { return []; }
  });
  const threads = new Map(lines.filter((line) => "thread" in line && !("message" in line))
    .map((line) => [`${line.pid}:${line.seq}`, line.thread]));
  return lines.filter((line) => "message" in line)
    .map((line) => ({ ...line, thread: line.thread ?? threads.get(`${line.pid}:${line.seq}`) }));
}

// The last recorded panics of an abnormally ended Rust stage, with the file
// they came from.
export function panicJournalSummaryLines(result, runDir) {
  const path = result.panicJournal ?? join(runDir, PANIC_JOURNAL_FILE);
  const journalExists = existsSync(path);
  if (!(result.stages ?? []).some((stage) => abnormalRustExit(stage, journalExists))) return [];
  if (!journalExists) {
    return [`rust panic journal: ${path} (none recorded; the test binary wrote no panic before it ended)`];
  }
  const records = journalPanics(readFileSync(path, "utf8"));
  const last = records.slice(-PANIC_JOURNAL_SUMMARY_RECORDS);
  const lines = [`rust panic journal: ${path} (${records.length} recorded; the last ${last.length} follow)`];
  for (const record of last) {
    lines.push(`  panic in ${record.thread ?? "<unknown thread>"} at ${record.location ?? "<unknown location>"}: ${record.message ?? ""}`.slice(0, diagnosticLimit));
    const backtrace = String(record.backtrace ?? "").split("\n").filter((frame) => frame.trim());
    for (const frame of backtrace.slice(0, PANIC_JOURNAL_BACKTRACE_LINES)) {
      lines.push(`    ${frame.trim()}`.slice(0, diagnosticLimit));
    }
    if (backtrace.length > PANIC_JOURNAL_BACKTRACE_LINES) lines.push("    [backtrace truncated; full record in the journal]");
  }
  return lines;
}

const diskErrorCodes = new Set(["EACCES", "EPERM", "ENOSYS", "ENOTSUP", "ENOENT", "ENOTDIR", "EINVAL", "EIO"]);

// statfs follows the filesystem containing the path. For a not-yet-created
// output directory, inspect its nearest existing ancestor without creating it.
// Dependency injection is for fixtures; the CLI always uses the native reader.
export function diskSpacePreflight(request, runDir, env = process.env, {
  statfs = (path, options) => fs.statfsSync(path, options),
  platform = process.platform,
} = {}) {
  const paths = [request.root, runDir];
  if (request.needsCargo) {
    const target = cargoOutputEnvironment(env, "CARGO_TARGET_DIR", platform);
    const buildTarget = cargoOutputEnvironment(env, "CARGO_BUILD_TARGET_DIR", platform);
    paths.push(resolve(request.root, target || "target"));
    if (buildTarget) paths.push(resolve(request.root, buildTarget));
  }
  const locations = [...new Set(paths)].map((path) => {
    let measuredPath = path;
    try {
      let stats;
      for (;;) {
        try {
          stats = statfs(measuredPath, { bigint: true });
          break;
        } catch (error) {
          const parent = dirname(measuredPath);
          if (error.code !== "ENOENT" || parent === measuredPath) throw error;
          measuredPath = parent;
        }
      }
      if (typeof stats.bavail !== "bigint" || stats.bavail < 0n ||
          typeof stats.bsize !== "bigint" || stats.bsize <= 0n) {
        throw Object.assign(new Error("invalid filesystem capacity"), { code: "INVALID_CAPACITY" });
      }
      const available = stats.bavail * stats.bsize;
      return { path, measuredPath, availableBytes: String(available),
        state: available < FULL_GATE_DISK_FLOOR_BYTES ? "low"
          : available < DISK_SPACE_WARNING_BYTES ? "warning" : "ok" };
    } catch (error) {
      const reason = error?.code === "INVALID_CAPACITY" ? "invalid-capacity"
        : diskErrorCodes.has(error?.code) ? error.code
          : error instanceof TypeError ? "statfs-unavailable" : "statfs-error";
      return { path, measuredPath, state: "unknown", reason };
    }
  });
  const messages = locations.filter(({ state }) => state !== "ok").map((entry) => {
    const tenths = entry.availableBytes === undefined ? undefined : BigInt(entry.availableBytes) * 10n / gibibyte;
    const capacity = entry.state === "unknown" ? `free space could not be established (${entry.reason})`
      : `${tenths / 10n}.${tenths % 10n} GiB available`;
    const remedy = entry.state === "unknown" ? "Resolve the filesystem capacity query failure before a full gate."
      : "Ask the coordinator to clean inactive worktree build output in a build window.";
    return `Disk space: ${entry.path}: ${capacity}; warning below 100 GiB, full-gate minimum 50 GiB. ${remedy}`;
  });
  return {
    checkedAt: new Date().toISOString(),
    warningThresholdBytes: String(DISK_SPACE_WARNING_BYTES),
    fullGateFloorBytes: String(FULL_GATE_DISK_FLOOR_BYTES),
    locations,
    warnings: messages,
    ...(request.full && locations.some(({ state }) => ["low", "unknown"].includes(state))
      ? { error: "full gate refused by disk-space preflight: need at least 50 GiB available at every checked location; unknown capacity is not sufficient" } : {}),
  };
}

export async function runCommand(command, args, { cwd, env, log, onStart }) {
  const fd = openSync(log, "wx");
  try {
    return await new Promise((done) => {
      let error;
      const child = spawn(command, args, {
        cwd,
        env,
        windowsHide: true,
        stdio: ["ignore", fd, fd],
      });
      if (onStart) child.once("spawn", onStart);
      child.on("error", (value) => { error = value.message; });
      child.on("close", (code, signal) => done({ code, signal, ...(error ? { error } : {}) }));
    });
  } finally {
    closeSync(fd);
  }
}

// Inspect logs once after close, never tail them. Full bytes stay on disk.
// Filtering never determines success.
export async function diagnostics(log, failed) {
  let selected = "";
  let tail = "";
  let pending = "";
  let matchingBytes = 0;
  let longLine = false;
  let continuation = false;
  let context = 0;
  const accept = (line) => {
    const clean = line.replace(/\x1b\[[0-9;]*[A-Za-z]/gu, "");
    if (/^\s*(?:ok\s+\d+\b|# Subtest:|test\s+.*\.\.\.\s+ok\b|test result: ok\.|[✔✓])/u.test(clean)) {
      return;
    }
    tail = `${tail}${clean}\n`.slice(-diagnosticLimit);
    const nodeWarning = /^\s*(?:#\s*)?\(node:\d+\)\s+(?:\[[^\]\r\n]+\]\s+)?[A-Za-z]*Warning:/u.test(clean);
    const match = nodeWarning || /\b(?:warning|error)(?:\b|\[)|^\s*(?:test .*\.\.\. FAILED|test result: FAILED|FAIL\s|not ok\b|✖|failures:|thread .*panicked|Caused by:)/iu.test(clean);
    if (match) context = 5;
    if (context > 0) {
      const text = `${clean}\n`;
      matchingBytes += text.length;
      selected += text.slice(0, Math.max(0, diagnosticLimit - selected.length));
      context -= 1;
    }
  };
  for await (const chunk of createReadStream(log, { encoding: "utf8", highWaterMark: 8192 })) {
    pending += chunk;
    let end;
    while ((end = pending.indexOf("\n")) >= 0) {
      if (!continuation) accept(pending.slice(0, end));
      continuation = false;
      pending = pending.slice(end + 1);
    }
    if (pending.length > 16384) {
      // Retain one bounded prefix per logical line. Never reinterpret a later
      // fragment as a passing-test header or a new failure/context line.
      if (!continuation) accept(pending.slice(0, 16384));
      pending = "";
      continuation = true;
      longLine = true;
    }
  }
  if (pending && !continuation) accept(pending);
  const fallback = failed && !selected;
  return {
    text: selected || (fallback ? tail : ""),
    truncated: longLine || matchingBytes > diagnosticLimit ||
      (fallback && statSync(log).size > diagnosticLimit),
    ...(fallback ? { fallback: "no recognized diagnostic; bounded failure tail" } : {}),
  };
}

function driftError(prefix, expected, observed) {
  return `${prefix}; ${sourceIdDifference(expected, observed)}`;
}

function normalizedSessionAddress(value, label) {
  if (typeof value !== "string") throw new Error(`${label} is missing`);
  const normalized = value.trim();
  if (!normalized || normalized.startsWith("-")) {
    throw new Error(`${label} must be nonempty and must not look like an option`);
  }
  return normalized;
}

function validateNotification(request, env) {
  const notifyTo = normalizedSessionAddress(request.notifyTo, "notification target");
  const owner = normalizedSessionAddress(request.owner, "notification sender");
  if (normalizedSessionAddress(env.TERMAL_SESSION_ID, "inherited TERMAL_SESSION_ID") !== owner) {
    throw new Error("notification requires the original inherited TERMAL_SESSION_ID; never impersonate");
  }
  if (notifyTo === owner) {
    throw new Error("self-send is not supported; use a genuine worker and coordinator, or foreground host completion wait");
  }
  if (!env.TERMAL_CLI || !isAbsolute(env.TERMAL_CLI)) {
    throw new Error("TERMAL_CLI must name the inherited absolute executable");
  }
  return {
    cli: executable(env.TERMAL_CLI, request.root, env),
    notifyTo,
    owner,
  };
}

function validateInitialRequest(runDir, request, env) {
  validateRequestRecord(runDir, request);
  if (request.requestMessageId !== undefined && !hasTermalContext(env)) {
    throw new Error("invalid selected worker mode or native host context");
  }
  if (request.notifyTo !== undefined) validateNotification(request, env);
}

// The checks a worker request passes on its own records, without the
// environment that launched it.
function validateRequestRecord(runDir, request) {
  if (!request || typeof request !== "object" || request.runId !== basename(runDir) ||
      !isAbsolute(request.root)) {
    throw new Error("invalid worker request identity or repository root");
  }
  if (!Array.isArray(request.stages) || request.stages.length === 0) {
    throw new Error("at least one stage is required");
  }
  const names = new Set();
  for (const stage of request.stages) {
    if (!stage || typeof stage !== "object" ||
        !/^[a-zA-Z0-9_-]+$/u.test(stage.name) || names.has(stage.name) ||
        typeof stage.command !== "string" || !Array.isArray(stage.args) ||
        !stage.args.every((arg) => typeof arg === "string") ||
        (stage.durationReport !== undefined && !durationReportKinds.includes(stage.durationReport)) ||
        !validUiProjects(stage.uiProjects) ||
        (stage.uiProjects !== undefined && stage.durationReport !== "vitest-json")) {
      throw new Error("worker request contains an invalid stage");
    }
    names.add(stage.name);
  }
  if (request.input !== undefined && request.input !== "commit") {
    throw new Error("worker request names an unsupported input");
  }
  if (request.requestMessageId !== undefined) {
    validateRequestMessageId(request.requestMessageId);
    if (typeof request.full !== "boolean" || request.scope !== undefined || request.liveEngram !== undefined) {
      throw new Error("invalid selected worker mode or native host context");
    }
  }
  if (typeof request.sourceBinary !== "string" || !isAbsolute(request.sourceBinary)
      || (request.sourceOwner !== undefined && (!sourceOwnerPinValid(request.sourceOwner)
        || request.sourceBinary !== request.sourceOwner.binaryPath))) {
    throw new Error("worker request has no matching absolute source owner");
  }
}

// Whether a committed-input status (captureCommitInputStatus) is clean: no
// status entry, no tracked path the index tells Git to skip, and no
// configured Git filter. Supported initialized, pinned submodules have already
// passed the child guards; unsupported children refuse the capture.
export function commitInputStatusClean(status) {
  return status.entries.length === 0
    && (status.skipped ?? []).length === 0
    && (status.filters ?? []).length === 0
    && (status.gitlinks ?? []).length === 0;
}

function boundedInputReason(reason) {
  const line = String(reason).replace(/\s+/gu, " ").trim();
  return line.length > diagnosticLimit ? `${line.slice(0, diagnosticLimit - 3)}...` : line;
}

// Why a committed-input status is not clean, for a refusal message.
function commitInputNotCleanReason(status) {
  const skipped = status.skipped ?? [];
  const filters = status.filters ?? [];
  const gitlinks = status.gitlinks ?? [];
  return [
    ...(status.entries.length ? [`${status.entries.length} path(s) reported by git status`] : []),
    ...(skipped.length
      ? [`${skipped.length} tracked path(s) Git is told to skip (assume-unchanged or skip-worktree)`]
      : []),
    ...(filters.length
      ? [`${filters.length} configured Git filter(s) (${filters.join(", ")}), which the committed-input status does not run`]
      : []),
    ...(gitlinks.length
      // Historical records used this field for blanket gitlink refusal.
      ? [`${gitlinks.length} submodule gitlink(s) (${gitlinks.join(", ")}), which the committed-input status does not inspect`]
      : []),
  ].join("; ");
}

// Classifies the checkout after a committed-input run whose checkout was clean
// before it: any untracked path Git reports afterwards is new. A tracked path
// the index now tells Git to skip hides its worktree copy, and a Git filter
// configured since stops the status being read, so either is a change.
export function commitInputOutcome(beforeCommit, after) {
  if (after.commit !== beforeCommit) return "input_changed";
  if ((after.skipped ?? []).length) return "input_changed";
  if ((after.filters ?? []).length) return "input_changed";
  if ((after.gitlinks ?? []).length) return "input_changed";
  return after.entries.length ? "input_changed" : "clean";
}

// One summary line for the committed-input flow; none for the staged lane.
export function commitInputSummaryLine(result) {
  if (result?.inputSelection?.kind === "plain") {
    return `input: plain; no committed-input verification: ${boundedInputReason(result.inputSelection.reason)}`;
  }
  const input = result?.input;
  if (input?.kind !== "commit") return undefined;
  if (input.cleanBefore === false) {
    const skipped = input.skippedPaths?.length
      ? `; ${input.skippedPaths.length} skipped tracked path(s)`
      : "";
    const filters = input.filters?.length ? `; ${input.filters.length} configured Git filter(s)` : "";
    const gitlinks = input.gitlinks?.length ? `; ${input.gitlinks.length} submodule gitlink(s)` : "";
    return `input: refused, not clean before the run: ${input.dirtyPaths?.length ?? 0} path(s)${skipped}${filters}${gitlinks}`;
  }
  const eligibility = input.eligible === true ? "eligible" : "not eligible";
  switch (input.outcome) {
    case "clean":
      return `input: commit ${input.commit} clean; ${eligibility}`;
    case "debris_pending_disposition":
      return `input: commit ${input.commit} debris (pending disposition): ${input.after?.paths?.length ?? 0} new untracked path(s); ${eligibility}`;
    case "input_changed":
      return `input: commit ${input.commit} input changed; ${eligibility}`;
    default:
      return `input: commit ${input.commit} clean before the run; no post-run input recorded; ${eligibility}`;
  }
}

// Stage success and validation of the source it ran on are separate judgments.
function commitInputGateSummaryLine(result) {
  const input = result.input;
  if (input?.kind !== "commit" || !isTerminal(result) ||
      (input.eligible === true && sourceIdsEqual(result.sourceIdBefore, result.sourceIdAfter))) return undefined;
  const after = input.after;
  let reason = input.unavailableReason || result.error;
  if (!reason && (input.outcome === "input_changed" || input.outcome === "debris_pending_disposition")) {
    reason = commitInputNotCleanReason({ entries: after?.paths ?? [], skipped: after?.skippedPaths,
      filters: after?.filters, gitlinks: after?.gitlinks }) || "committed-input identity changed";
  }
  reason ||= result.state === "failed" ? "one or more stages failed or were interrupted"
    : !sourceIdsEqual(result.sourceIdBefore, result.sourceIdAfter) ? "source_id differs or is unavailable" : "no eligible post-run input recorded";
  return `gate: not eligible; not a landing gate: ${boundedInputReason(reason)}`;
}

function validateInitialResult(request, result) {
  if (!result || typeof result !== "object" || result.runId !== request.runId ||
      !["running", "failed"].includes(result.state) || !Array.isArray(result.stages) ||
      result.stages.length !== request.stages.length ||
      result.stages.some((stage, index) => stage?.name !== request.stages[index].name)) {
    throw new Error("invalid initial worker results");
  }
  if (result.state === "running" && !sourceIdsEqual(request.sourceId, request.sourceId)) {
    throw new Error("worker request has no valid complete source_id");
  }
}

// How a committed-input run earns credit: it is told to every run that will
// not, in its summary or, when refused before it has one, in the refusal.
const registrationCorrection = "register at start with --input commit in the claim's named root";
const sourceOwnerRemedy = "configure the project's Engram binaryPath, or, for evidence only "
  + "without verification credit, start a separate foreground hostless run (TERMAL_BASE_URL, "
  + "TERMAL_SESSION_ID and TERMAL_CLI unset, an absolute ENGRAM_SOURCE_BINARY, no --notify "
  + "or request id)";

// Names a run whose worker stopped before readiness: no stage ran. A
// committed-input run's error carries the correction right after it.
const workerStartupFailure = "worker startup failed before readiness";
const committedStartupFailure = `${workerStartupFailure}: no tests ran; ${registrationCorrection}`;

function startupFailureResult(runDir, request, result, error, notificationEligible, requestValid) {
  const stages = Array.isArray(request?.stages)
    ? request.stages
      .filter((stage) => stage && typeof stage.name === "string")
      .map(({ name }) => ({ name, state: "unrun" }))
    : [];
  // The source the run measured at creation survives a startup failure; when
  // it cannot be read back, the record says so instead of dropping it.
  let source = result?.source;
  if (source === undefined) {
    try {
      source = readJson(join(runDir, "results.json")).source;
    } catch {
      source = undefined;
    }
  }
  if (!source || typeof source !== "object") source = unknownSource("source_unrecoverable");
  // A committed-input run names the correction in the error itself, so the
  // summary says it even without a readable request. Its kind is the input its
  // creation recorded (a committed input, or a plain selection); only when
  // those records hold no input evidence does the request decide, and only a
  // request that passed validation.
  let created;
  try { created = result ?? readJson(join(runDir, "results.json")); } catch { created = undefined; }
  const recordedKind = created?.input?.kind === "commit" ? true
    : created?.input?.kind !== undefined || created?.inputSelection?.kind === "plain" ? false : undefined;
  const committed = recordedKind ?? (requestValid === true && request?.input === "commit");
  const failed = {
    runId: basename(runDir),
    state: "failed",
    started: typeof result?.started === "string"
      ? result.started
      : typeof request?.started === "string" ? request.started : new Date().toISOString(),
    source,
    ...(created?.inputSelection ? { inputSelection: created.inputSelection } : {}),
    stages,
    preflight: [],
    exitCode: 1,
    ended: new Date().toISOString(),
    error: `${committed ? `${committedStartupFailure};` : `${workerStartupFailure}:`} ${error.message}`,
    notificationEligible,
  };
  attachFailureInvestigation(failed, runDir);
  return failed;
}

// A failed observation must not leak into a later, unrelated result save.
export function saveProgressObservation(resultPath, result, entry, observation, saveResult = save) {
  const previous = entry.stall;
  entry.stall = { ...observation, ...(observation.error
    ? { error: boundedRunError(observation.error, dirname(resultPath)) } : {}),
    observedAt: new Date().toISOString() };
  try { saveResult(resultPath, result); }
  catch (error) {
    if (previous === undefined) delete entry.stall;
    else entry.stall = previous;
    throw error;
  }
}

// The launch plan of each stage of a run that TermAl declared
// (scripts/test-stage-plan.mjs), in stage order, and `undefined` for every
// other stage. Read from the stages as the run requested them, before their
// commands and directories are resolved: a stage is TermAl's only when it is
// exactly the record a declaration gives on this host, whatever its name.
//
// A UI category gets no plan here. Whether one is TermAl's depends on the
// projects the checkout's manifest declares, and a run reads that manifest
// only when it accounts a UI stage, after the stages before it have run: an
// earlier stage may write it. A category's plan would supply nothing to the
// run in any case: its program is the run's Node, and it adds no variable and
// has no Rust fixtures.
function declaredStagePlans(request, runDir, env) {
  const host = {
    ...stageRecordHost(process.platform, env, process.execPath),
    root: request.root,
    runDir,
    full: request.full === true,
  };
  return (request.stages ?? []).map((stage) => {
    try {
      return ownedStageLaunchPlan(stage, host);
    } catch {
      // A root no plan can describe (a Windows path without its drive): the
      // stage keeps the launcher's command recognition.
      return undefined;
    }
  });
}

// The variable naming where the Rust wrapper records Cargo's own exit code.
const rustExitVariable = "TERMAL_RUST_EXIT_FILE";

// What a run supplies to one stage beyond its recorded command: the program
// it resolves for the stage (`cargo` is this run's Cargo, `posix-shell` the
// shell the Rust wrapper starts in) and the variables it adds.
// - A stage TermAl declared: read from its launch plan.
// - Any other stage is its caller's own command, and nothing is read from that
//   command here. A caller's stand-in that carries a gate stage's name keeps
//   what that name selected before stages were declared.
function stageSupplies(request, stage, plan, runDir) {
  if (plan) return { program: plan.program, environment: plan.environment };
  return {
    program: ["fmt", "cargo-check"].includes(stage.name)
      ? "cargo"
      : ["rust-tests", "engram-live"].includes(stage.name) ? "posix-shell" : undefined,
    environment: request.full && stage.name === "rust-tests"
      ? [{ name: rustExitVariable, value: join(runDir, "rust-tests.exit"), wslForward: "p" }]
      : [],
  };
}

// Whether a stage starts a Windows program directly, so WSL must forward the
// validated Windows temp paths to it. A declared stage does only when its own
// executable is one; any other stage's command is read for it.
function startsWindowsProgram(stage, plan) {
  return plan ? /\.exe$/iu.test(String(stage.command)) : stageUsesDirectWin32Interop(stage);
}

// A normal nonzero test exit fails FULL without ending the remaining tests.
// Owner or launch errors and interrupted commands still stop the run.
function completedTestFailure(request, name, outcome, owned, rustExitFile, report) {
  if (!request.full || !Number.isInteger(outcome.code) || outcome.code === 0 ||
      crashed(outcome) || outcome.error || outcome.interrupted) return false;
  if (owned && (outcome.cleanup?.state !== "reaped" || outcome.cleanup.trigger !== "command-exit")) return false;
  try {
    if (name === "node-helper-tests") {
      // A reporter load error can exit like a failed test. Only the runner's
      // final summary (not an individual file's summary) confirms completion.
      if (report?.kind !== "node-test-events") return false;
      const events = readFileSync(report.artifact, "utf8").trimEnd();
      const last = JSON.parse(events.slice(events.lastIndexOf("\n") + 1));
      return last.type === "test:summary" && last.file === null;
    }
    if (name !== "rust-tests") return false;
    // The shell, Node and Cargo can all return the same nonzero code.
    const receipt = fs.lstatSync(rustExitFile);
    return receipt.isFile() && receipt.size === String(outcome.code).length &&
      readFileSync(rustExitFile, "utf8") === String(outcome.code);
  } catch {
    return false;
  }
}

export async function executeRun(runDir, env = process.env, {
  onReady, diskSpace, signal, cancellationController, cancellationKey, progress, commandPhase, uiSetup,
  ownedCommand = runOwnedCommand, observeSource = captureCommitInputStatus,
} = {}) {
  if (cancellationController && (signal || !/^[a-f0-9]{64}$/u.test(cancellationKey ?? ""))) {
    throw new Error("launcher cancellation requires its own controller and launch key");
  }
  // Exclusive admission: an interrupted run is not a retryable test command.
  const executionLock = openSync(join(runDir, "execution.lock"), "wx");
  const resultPath = join(runDir, "results.json");
  let request;
  let result;
  let requestTrusted = false;
  let requestValid = false;
  try {
    try {
      const requestBytes = readFileSync(join(runDir, "request.json"));
      request = JSON.parse(requestBytes.toString("utf8"));
      validateInitialRequest(runDir, request, env);
      requestValid = true;
      const requestDigest = createHash("sha256").update(requestBytes).digest("hex");
      // Keep the worker identity even when results.json is lost. The same
      // exclusive file still prevents a second execution of this request.
      writeFileSync(executionLock, JSON.stringify({ pid: process.pid, requestDigest: `sha256:${requestDigest}` }));
      fsyncSync(executionLock);
    } finally {
      closeSync(executionLock);
    }
    await validateRunRegistration(request, env, runDir);
    requestTrusted = true;
    result = readJson(resultPath);
    validateInitialResult(request, result);
  } catch (error) {
    const failed = startupFailureResult(
      runDir,
      request,
      result,
      error,
      requestTrusted && request.notifyTo !== undefined,
      requestValid,
    );
    // The cause and a committed run's correction reach the caller even when
    // the failure result cannot be written; the write failure is named
    // beside them, as at a refused registration.
    try {
      save(resultPath, failed);
    } catch (artifactError) {
      const unsaved = ` (its failure result could not be saved: ${artifactError.message})`;
      throw new Error(failed.error.startsWith(committedStartupFailure)
        ? `${workerStartupFailure}: no tests ran: ${error.message}; run directory: ${runDir}${unsaved}; ${registrationCorrection}`
        : `${workerStartupFailure}: ${error.message}; run directory: ${runDir}${unsaved}`, { cause: error });
    }
    return failed;
  }
  if (result.state === "failed") {
    try {
      if (!request.full) await onReady?.();
    } catch (error) {
      result.error = `${result.error ? `${result.error}; ` : ""}detached readiness failed: ${error.message}`;
      attachFailureInvestigation(result, runDir);
      save(resultPath, result);
    }
    return result;
  }
  const sourceEnv = sourceObservationEnvironment(env, request.sourceBinary);
  const childEnv = runEnvironment(env, runDir);
  for (const key of Object.keys(childEnv)) {
    if (key.toUpperCase() === rustExitVariable) delete childEnv[key];
  }
  signal ??= cancellationController?.signal;
  let cancellation;
  const checkCancelled = () => {
    // The launcher controller owns admission and readiness. Direct focused
    // callers keep their signal path through runOwnedCommand so a pre-abort
    // still records the stage's interrupted outcome without starting a child.
    cancellation?.check();
    if (cancellationController?.signal.aborted) {
      throw new Error(String(cancellationController.signal.reason ?? "cancelled"));
    }
  };
  result.panicJournal = childEnv[PANIC_JOURNAL_ENV];
  save(resultPath, result);
  let cancellationCleanup;
  let unresolvedCleanup = false;
  let commandDecidedRun = false;
  let commandMayHaveUsedTemp = false;
  const markCommandStarted = () => { commandMayHaveUsedTemp = true; };
  const interrupted = () => signal?.aborted && !commandDecidedRun;
  const runStageCommand = async (entry, command, args, settings, { required, lastStage, canContinue } = {}) => {
    let stopProgress;
    const notices = [];
    const releaseCommandPhase = commandPhase?.();
    const previousCleanup = cancellationCleanup;
    cancellationCleanup = "unresolved";
    try {
      const outcome = await ownedCommand(command, args, {
        ...settings, signal: cancellation?.startCommand() ?? signal,
        onOwner: (owner) => {
          // An admitted owner may use TEMP even if the start message is lost.
          markCommandStarted();
          entry.processOwner = owner;
          save(resultPath, result);
        },
        onStart: (pid) => {
          markCommandStarted();
          entry.pid = pid;
          save(resultPath, result);
          stopProgress = watchCommandProgress({
            log: entry.log, pid, runId: request.runId, stage: entry.name,
            observe: (observation) => {
              saveProgressObservation(resultPath, result, entry, observation);
              cancellation?.observe(observation);
              if (observation.state !== "stalled") return;
              console.error(stallSummary(observation));
              const notice = progress?.notify
                ? progress.notify(observation)
                : notifyStall(runDir, observation, childEnv);
              notices.push(Promise.resolve(notice).catch((error) => {
                console.error(`stall notice failed: ${error.message}; the command was not retried`);
              }));
            },
          }, progress);
          progress?.onWatching?.(pid, entry.name);
        },
      });
      cancellation?.settleCommand(outcome);
      cancellationCleanup = outcome.cleanup?.state ?? "unresolved";
      unresolvedCleanup ||= cancellationCleanup === "unresolved";
      const decidesRun = lastStage || (required && (outcome.code !== 0 || outcome.error) &&
        !canContinue?.(outcome));
      // An owner can finish the deciding command before a crossed stop
      // arrives. Preserve that outcome through accounting and finalization.
      if (decidesRun && outcome.interrupted === false) commandDecidedRun = true;
      if (decidesRun || cancellationCleanup === "unresolved") cancellation?.close();
      return outcome;
    } catch (error) {
      if (entry.processOwner) unresolvedCleanup = true;
      else cancellationCleanup = previousCleanup;
      if (required || unresolvedCleanup) cancellation?.close();
      throw error;
    } finally {
      stopProgress?.();
      cancellation?.clearCommand();
      releaseCommandPhase?.();
      await Promise.all(notices);
    }
  };
  // `entries` is where the probe is recorded: `result.preflight` for a probe
  // that gates the run, `result.toolchainProbes` for provenance only, which
  // no failure reader treats as the run's failure.
  const probe = async (name, command, args, entries = result.preflight) => {
    const log = join(runDir, `preflight-${name}.log`);
    const entry = { name, command: [command, ...args], cwd: request.root, log };
    const field = entries === result.preflight ? "preflight" : "toolchainProbes";
    reserveCommandResult(result, entry, field, entries.length, runDir, request.sourceId,
      { owned: Boolean(cancellation) });
    const settings = { cwd: request.root, env: childEnv, log, onStart: markCommandStarted };
    const running = cancellation ? { ...entry, state: "running" } : entry;
    if (cancellation) {
      // The POSIX owner may spawn its child before onOwner is delivered.
      if (isDetachedPlainFocused(request)) {
        save(resultPath, { ...result, [field]: [...entries, running] });
      }
      entries.push(running);
    }
    let outcome;
    try {
      outcome = cancellation ? await runStageCommand(running, command, args, settings,
        { required: field === "preflight" })
        : await runCommand(command, args, settings);
    } catch (error) {
      if (error instanceof OwnerCleanupPending) throw error;
      if (cancellation) {
        Object.assign(running, { state: "failed", ended: new Date().toISOString(),
          error: boundedRunError(error.message, runDir) });
        save(resultPath, result);
      }
      throw error;
    }
    Object.assign(running, {
      ...outcome,
      ...(cancellation ? { state: outcome.code === 0 && !outcome.error ? "passed" : "failed" } : {}),
      ...(outcome.error ? { error: boundedRunError(outcome.error, runDir) } : {}),
      diagnostics: await diagnostics(log, outcome.code !== 0 || Boolean(outcome.error)),
    });
    if (!cancellation) entries.push(running);
    save(resultPath, result);
    if (cancellation && cancellationCleanup !== "reaped") {
      throw new Error(`${name} preflight cleanup could not be confirmed; see ${log}`);
    }
    if (outcome.code !== 0 || outcome.error) {
      throw new Error(`${name} preflight failed (${outcome.error ?? outcome.code}); see ${log}`);
    }
  };
  // The toolchain this gate ran under, from its own probes in this root. The
  // compiler is the one Cargo uses: RUSTC or CARGO_BUILD_RUSTC when set, else
  // the default rustc, which is probed only when it is unambiguous: the rustc
  // beside the chosen Cargo and the one on PATH are the same file, or only one
  // of them exists. When they differ, when a compiler wrapper is set, or when a
  // Cargo configuration is not known to be toolchain-neutral
  // (cargoConfigSelectsRustc), the selection is not resolved here and the
  // version is left unknown rather than attributed to a compiler Cargo may
  // not use. rustup's resolution is recorded only for a Cargo that sits
  // beside rustup (a rustup proxy); a Cargo named directly is not described
  // by whatever rustup is on PATH. These probes are provenance only
  // (`result.toolchainProbes`): a missing or failing probe with settled
  // cleanup leaves provenance unknown. Interruption or unconfirmed owner
  // cleanup still stops the gate before readiness.
  const recordToolchain = async (cargo) => {
    result.toolchainProbes = [];
    const output = (name) => preflightVersion(readFileSync(join(runDir, `preflight-${name}.log`), "utf8"), name);
    const beside = (name) => {
      const candidate = join(dirname(cargo), process.platform === "win32" ? `${name}.exe` : name);
      return existsSync(candidate) ? candidate : undefined;
    };
    const found = (name) => {
      try {
        return executable(name, request.root, childEnv);
      } catch {
        return undefined;
      }
    };
    const optionalProbe = async (name, command, args) => {
      if (!command) return "unavailable";
      try {
        await probe(name, command, args, result.toolchainProbes);
        return "ran";
      } catch (error) {
        if (error instanceof OwnerCleanupPending) throw error;
        checkCancelled();
        if (cancellation && unresolvedCleanup) throw error;
        return "failed";
      }
    };
    // RUSTC and CARGO_BUILD_RUSTC both name the compiler. When both are set
    // to different values, which one Cargo runs is not settled here, so the
    // compiler is left unknown rather than attributed to either.
    const overrides = [...new Set(["RUSTC", "CARGO_BUILD_RUSTC"]
      .map((name) => cargoOutputEnvironment(childEnv, name))
      .filter((value) => typeof value === "string" && value.trim())
      .map((value) => value.trim()))];
    const compilerOverride = overrides.length === 1 ? overrides[0] : undefined;
    // Fail closed: a compiler wrapper, or a Cargo configuration that is not
    // known to be toolchain-neutral, can change the compiler or its toolchain
    // even when RUSTC names it, so the version is left unknown.
    const configured = compilerWrapperInEnvironment(childEnv) ||
      cargoConfigSelectsRustc(request.root, childEnv);
    const sameFile = (left, right) => {
      try {
        return realpathSync.native(left) === realpathSync.native(right);
      } catch {
        return false;
      }
    };
    const defaultRustc = () => {
      const sibling = beside("rustc");
      const onPath = found("rustc");
      if (sibling && onPath && !sameFile(sibling, onPath)) return { ambiguous: true };
      return { command: sibling ?? onPath };
    };
    const selected = overrides.length > 1 ? { ambiguous: true }
      : compilerOverride ? { command: found(compilerOverride) } : defaultRustc();
    const rustc = configured ? "selection_unsupported"
      : selected.ambiguous ? "resolution_ambiguous"
        : await optionalProbe("rustc", selected.command, ["--version"]);
    const rustupProxy = beside("rustup");
    const rustup = rustupProxy ? await optionalProbe("rustup", rustupProxy, ["show", "active-toolchain"])
      : "not_beside_cargo";
    if (!result.source) return;
    const toolchain = {
      cargoVersion: output("cargo"),
      rustcVersion: rustc === "ran" ? output("rustc") : null,
      cargoExecutable: cargo,
      source: result.cargo.source,
      ...(rustup === "ran"
        ? parseRustupActiveToolchain(readFileSync(join(runDir, "preflight-rustup.log"), "utf8"))
        : { resolvedToolchain: null, rustupReason: `rustup_${rustup}`, rustupOverride: "unknown" }),
    };
    if (rustc !== "ran") toolchain.unknownReason = `rustc_${rustc}`;
    else if (!toolchain.cargoVersion || !toolchain.rustcVersion) toolchain.unknownReason = "version_unreadable";
    result.source.toolchain = toolchain;
    save(resultPath, result);
  };
  let tempStorage;
  try {
    result.pid = process.pid;
    result.owner = request.owner;
    result.preflight = [];
    if (cancellationController) {
      cancellation = watchRunCancellation(runDir, request, result, cancellationController, cancellationKey);
    }
    save(resultPath, result);
    result.diskSpace = diskSpacePreflight(request, runDir, childEnv, diskSpace);
    save(resultPath, result);
    for (const warning of result.diskSpace.warnings) console.error(warning);
    if (result.diskSpace.error) throw new Error(result.diskSpace.error);
    const resolvedStageDirectories = (request.stages ?? []).map((stage) =>
      resolveStageDirectoryPath(request.root, stage.cwd));
    // One plan per declared stage feeds both the checks below and the launch.
    const stagePlans = declaredStagePlans(request, runDir, env);
    try {
      let resolvedWrapperCargo;
      if (request.needsCargo && process.platform === "linux" && childEnv.WSL_INTEROP) {
        const explicitCargo = typeof env.TERMAL_TEST_CARGO === "string" &&
          env.TERMAL_TEST_CARGO.trim() ? env.TERMAL_TEST_CARGO.trim() : undefined;
        try {
          resolvedWrapperCargo = executable(explicitCargo ?? "cargo", request.root, childEnv);
        } catch {
          resolvedWrapperCargo = "";
        }
      }
      const plannedRequest = {
        ...request,
        stages: (request.stages ?? []).map((stage, index) => ({
          ...stage,
          cwd: resolvedStageDirectories[index],
        })),
      };
      const fixtureBudget = windowsFixtureBudgetPlan(plannedRequest, process.platform, { stagePlans });
      if (process.platform === "linux" && Boolean(childEnv.WSL_INTEROP)) {
        for (const [index, stage] of (request.stages ?? []).entries()) {
          // A declared stage sets none of the managed temp variables itself.
          const envConflict = stagePlans[index] ? undefined : wslDirectWin32StageEnvConflict(stage);
          if (envConflict) throw wslDirectWin32EnvConflictError(envConflict);
        }
      }
      const hasWin32Stage =
        Boolean(resolvedWrapperCargo && /\.exe$/iu.test(resolvedWrapperCargo)) ||
        fixtureBudget.repositoryRoots.some((entry) => entry.stageKind === "direct-win32") ||
        (request.stages ?? []).some((stage, index) => startsWindowsProgram(stage, stagePlans[index]));
      tempStorage = prepareLauncherTestTemp({
        root: request.root,
        repositoryRoots: fixtureBudget.repositoryRoots,
        wrapperInteropRoots: fixtureBudget.wrapperInteropRoots,
        directTempStages: fixtureBudget.directTempStages,
        env: childEnv,
        platform: process.platform,
        enforceWindowsFixtureBudget: fixtureBudget.mode,
        hasDirectWin32: Boolean(fixtureBudget.hasDirectWin32),
        resolvedCargo: resolvedWrapperCargo,
        prepareWindowsInteropEnv: process.platform === "linux" && Boolean(childEnv.WSL_INTEROP) && hasWin32Stage,
      });
      applyTestTempEnvironment(childEnv, tempStorage, process.platform);
    } catch (error) {
      throw new Error(`test temporary storage setup failed: ${error.message}`, { cause: error });
    }
    if (request.full) {
      let setupEntry;
      try {
        await bootstrapUiDependencies(request.root, {
          env: childEnv,
          log: join(runDir, "preflight-ui-dependencies.log"),
          // Injection is limited to API fixtures; the CLI always uses the
          // maintained owned runner and native npm discovery.
          ...uiSetup,
          run: (command, args, options) => {
            reserveCommandResult(result, setupEntry, "preflight", result.preflight.indexOf(setupEntry),
              runDir, request.sourceId, { owned: true });
            return (uiSetup?.run ?? ((program, arguments_, settings) =>
              runStageCommand(setupEntry, program, arguments_, settings, { required: true })))(command, args, options);
          },
          observe: (entry) => {
            const observed = { ...setupEntry, ...entry,
              ...(entry.error ? { error: boundedRunError(entry.error, runDir) } : {}) };
            const index = setupEntry ? result.preflight.indexOf(setupEntry) : result.preflight.length;
            const preflight = [...result.preflight];
            preflight[index] = observed;
            const proposed = { ...result, preflight };
            reserveResultSource(proposed, runDir, request.sourceId);
            save(resultPath, proposed);
            result.preflight = preflight;
            setupEntry = observed;
          },
        });
      } catch (error) {
        cancellation?.close();
        if (error instanceof OwnerCleanupPending) setupEntry = undefined;
        throw error;
      } finally {
        if (setupEntry && existsSync(setupEntry.log)) {
          setupEntry.diagnostics = await diagnostics(setupEntry.log, setupEntry.state === "failed");
          save(resultPath, result);
        }
      }
    }
    for (const path of request.prerequisiteFiles ?? []) requiredFile(path);
    let cargo;
    if (request.needsCargo) {
      const explicitCargo = typeof env.TERMAL_TEST_CARGO === "string" &&
        env.TERMAL_TEST_CARGO.trim() ? env.TERMAL_TEST_CARGO.trim() : undefined;
      cargo = executable(explicitCargo ?? "cargo", request.root, childEnv);
      childEnv.TERMAL_TEST_CARGO = cargo.replaceAll("\\", "/");
      result.cargo = {
        path: cargo,
        source: explicitCargo ? "TERMAL_TEST_CARGO" : "PATH",
      };
      // No version is claimed until this run's own preflight reports one.
      if (result.source) result.source.toolchain = pendingToolchain(cargo, result.cargo.source);
      save(resultPath, result);
      ensureCargoTargetDirectory(request.root, childEnv);
    }
    const names = new Set();
    // What each stage command resolved to on this host, and the duration
    // reporter the stages load: with the request's stages, the values a
    // reader needs to rebuild every recorded stage command
    // (`expectedStageEntries`).
    // No prototype, so every accepted stage name, `__proto__` included, is an
    // own entry that is saved and found again.
    const executables = Object.create(null);
    const supplies = request.stages.map((stage, index) => stageSupplies(request, stage, stagePlans[index], runDir));
    for (const [index, stage] of request.stages.entries()) {
      if (!/^[a-zA-Z0-9_-]+$/u.test(stage.name) || names.has(stage.name)) {
        throw new Error("stage names must be unique safe filenames");
      }
      names.add(stage.name);
      if (typeof stage.command !== "string" || !Array.isArray(stage.args) ||
          !stage.args.every((arg) => typeof arg === "string")) {
        throw new Error("stage must contain a command and string arguments");
      }
      stage.cwd = assertStageDirectoryExists(resolvedStageDirectories[index]);
      stage.command = request.needsCargo && supplies[index].program === "cargo"
        ? cargo
        : executable(stage.command, stage.cwd, childEnv,
          stage.name === "focused" && !request.full && isSdkBatchTest(stage.command, stage.args));
      executables[stage.name] = stage.command;
    }
    const hostBindings = { executables, durationReporterUrl: nodeDurationReporterUrl };
    reserveResultSource({ ...result, hostBindings }, runDir, request.sourceId);
    result.hostBindings = hostBindings;
    save(resultPath, result);
    if (request.notifyTo) validateNotification(request, env);
    for (const name of request.requiredBinaryEnv ?? []) {
      if (!/^[A-Z][A-Z0-9_]*$/u.test(name)) {
        throw new Error("invalid binary environment variable name");
      }
      if (!env[name] || !isAbsolute(env[name])) {
        throw new Error(`required binary environment variable ${name} must be an absolute executable path`);
      }
      let binary;
      try {
        binary = executable(env[name], request.root, childEnv);
      } catch (error) {
        throw new Error(`${name}: ${error.message}`);
      }
      await probe(name, binary, ["--version"]);
    }
    if (request.needsCargo) {
      await probe("cargo", cargo, ["--version"]);
      await recordToolchain(cargo);
      const shell = request.stages.find((_, index) => supplies[index].program === "posix-shell");
      if (shell && shell.command !== cargo) {
        await probe("test-shell", shell.command, ["-c", "exit 0"]);
      }
    }
    if (request.liveEngram) {
      const { path } = request.liveEngram;
      if (!isAbsolute(path)) throw new Error("live Engram requires an absolute binary path");
      const binary = executable(path, request.root, childEnv);
      result.liveEngram = { path: binary };
      save(resultPath, result);
      childEnv.TERMAL_TEST_LIVE_ENGRAM_BINARY = binary;
    }
    childEnv.ENGRAM_SOURCE_BINARY = request.sourceBinary;
    let before;
    try {
      before = await observeSource(request.root, sourceEnv, { pin: request.sourceOwner });
      result.sourceIdBefore = before.sourceId;
    } finally {
      // The periodic poll cannot fence readiness on its own. Consume a
      // request posted at the end of the observation, even if it rejected.
      checkCancelled();
    }
    const admissionComparison = compareSourceIds(request.sourceId, result.sourceIdBefore);
    if (admissionComparison !== "matched") {
      const changed = admissionComparison === "mismatch";
      result.reason = changed ? "input-changed" : "input-unverified";
      const detail = driftError(changed ? "source_id changed before execution; no stages run"
        : "source_id cannot be verified before execution; no stages run", request.sourceId, before.sourceId);
      if (!changed) {
        result.sourceInputReason = "input-unverified";
        result.sourceUnavailableReason = detail;
        if (result.input?.kind === "commit") result.input.unavailableReason = detail;
      }
      throw new Error(detail);
    }
    if (request.input === "commit" && (result.input?.kind !== "commit" ||
        !commitInputStatusClean(before) || result.input.cleanBefore !== true || result.input.commit !== before.commit)) {
      throw new Error("committed-input run has no recorded clean commit matching HEAD; no stages run");
    }
    result.limitations = sourceIdLimitations().join(" ");
    save(resultPath, result);
    if (result.sourceInputReason === "input-unverified") {
      throw new Error(result.sourceUnavailableReason);
    }
    checkCancelled();
    // STARTED means the detached worker cleared preflight, source validation
    // and the pre-workload cancellation check.
    try { await onReady?.(); }
    catch (error) { throw new Error(`detached readiness failed: ${error.message}`); }
    for (let index = 0; index < request.stages.length; index += 1) {
      checkCancelled();
      const stage = request.stages[index];
      const entry = result.stages[index];
      // The duration report only adds a machine-readable artifact beside the
      // stage's own output; it never decides the stage's state.
      const report = durationReportPlan(stage, runDir);
      const args = report
        ? [...report.prefix, ...stage.args, ...report.suffix]
        : stage.args;
      const rustExitFile = supplies[index].environment.find(({ name }) => name === rustExitVariable)?.value;
      if (rustExitFile && fs.lstatSync(rustExitFile, { throwIfNoEntry: false })) {
        throw new Error("Rust exit record already exists before launch");
      }
      const running = { ...entry,
        state: "running",
        started: new Date().toISOString(),
        command: [stage.command, ...args],
        cwd: stage.cwd,
        log: join(runDir, `${stage.name}.log`),
      };
      // The CLI supplies cancellation for every stage. Existing in-process
      // callers still own focused commands, without changing their other
      // subprocess or artifact contracts.
      const owned = Boolean(cancellation) || stage.name === "focused" && !request.full;
      reserveCommandResult(result, running, "stages", index, runDir, request.sourceId,
        { owned, report });
      const proposed = { ...result, stages: result.stages.map((value, position) => position === index ? running : value) };
      save(resultPath, proposed);
      // Only adopt running after the durable proposed record fits. Refusal
      // before this point leaves this unspawned stage unrun.
      Object.assign(entry, running);
      const wslWindowsInteropStage = Boolean(tempStorage.windowsInteropPaths) &&
        startsWindowsProgram(stage, stagePlans[index]);
      const stageEnv = wslWindowsInteropStage
        ? applyTestTempEnvironment({ ...childEnv }, tempStorage, process.platform, { wslWindowsInterop: true })
        : childEnv;
      const settings = {
        cwd: stage.cwd, env: stageEnv, log: entry.log, onStart: markCommandStarted,
        ...(wslWindowsInteropStage ? { ownerEnv: childEnv } : {}),
        dartBatch: stage.name === "focused" && !request.full && /\.bat$/iu.test(stage.command) &&
          isSdkBatchTest(stage.command, stage.args),
      };
      if (supplies[index].environment.length) settings.env = applyStageEnvironment(supplies[index], stageEnv);
      // Decide once, before closing cancellation, and reuse the decision after accounting.
      let continuation;
      const canContinue = (outcome) =>
        continuation ??= completedTestFailure(request, stage.name, outcome, owned, rustExitFile, report);
      const outcome = owned
        ? await runStageCommand(entry, stage.command, args, settings,
          { required: true, lastStage: index === request.stages.length - 1, canContinue })
        : await runCommand(stage.command, args, settings);
      Object.assign(entry, outcome, {
        ended: new Date().toISOString(),
        state: outcome.code === 0 && !outcome.error ? "passed" : "failed",
      });
      if (entry.error) entry.error = boundedRunError(entry.error, runDir);
      if (report) entry.durations = readDurationReport(report, stage.cwd);
      // A focused run's exit says nothing about how many tests ran; its
      // wrapped runner's own result lines do (scripts/test-counts.mjs).
      if (stage.name === "focused" && !request.full && existsSync(entry.log)) {
        const log = readFileSync(entry.log, "utf8");
        const counts = focusedTestCounts(log);
        if (counts) entry.tests = counts;
        const testThreads = focusedTestThreads({
          command: stage.command, args, env: childEnv, log, counts,
          availableParallelism: availableParallelism(),
          cargoConfigs: cargoConfigTexts(stage.cwd, childEnv),
        });
        if (testThreads) entry.testThreads = testThreads;
      }
      // A filtered live stage passes only when every named test ran: an
      // exact filter that matched nothing still exits 0.
      if (stage.liveTests?.length) {
        const log = existsSync(entry.log) ? readFileSync(entry.log, "utf8") : "";
        entry.liveTests = [...stage.liveTests];
        const counts = focusedTestCounts(log);
        if (counts) entry.tests = counts;
        const missing = missingLiveTests(stage.liveTests, log);
        if (missing.length) {
          entry.state = "failed";
          const reason = `named live tests did not run: ${missing.join(", ")}`;
          entry.error = entry.error ? `${entry.error}; ${reason}` : reason;
        }
      }
      if (stage.uiProjects !== undefined) {
        entry.accounting = await accountUiProjects(request.root, stage, report);
        // A project that failed, did not run, ran out of order or cannot be
        // accounted fails the stage: missing results never read as complete.
        if (entry.state === "passed" && entry.accounting.status !== "complete") {
          entry.state = "failed";
          entry.error = `UI project accounting ${entry.accounting.status}: ${entry.accounting.reason ?? "no reason recorded"}`;
        }
      }
      const stop = entry.state === "failed" && !canContinue(outcome);
      if (stop) cancellation?.close();
      if (entry.error) entry.error = boundedRunError(entry.error, runDir);
      entry.diagnostics = await diagnostics(entry.log, entry.state === "failed");
      fitDurationReport(result, entry, runDir, request.sourceId);
      save(resultPath, result);
      if (stop) break;
    }
    // The workload outcome is decided. A late command must not replace an
    // actual failure while the launcher captures its final source snapshot.
    cancellation?.close();
    let status, sourceRefusal;
    try {
      status = await captureCommitInputStatus(request.root, sourceEnv, { pin: request.sourceOwner });
    } catch (error) {
      sourceRefusal = boundedInputReason(`post-run source_id unavailable: ${error.message}`);
      if (result.input?.kind === "commit") result.input.unavailableReason = sourceRefusal;
    }
    result.sourceIdAfter = status?.sourceId ?? null;
    if (sourceRefusal) result.sourceUnavailableReason = sourceRefusal;
    if (request.input === "commit" && status) {
      result.input.after = {
        commit: status.commit,
        clean: commitInputStatusClean(status),
        paths: status.entries,
      };
      result.input.outcome = commitInputOutcome(result.input.commit, status);
    }
    result.state = result.stages.every((stage) => stage.state === "passed") ? "passed" : "failed";
    if (interrupted()) {
      result.state = "failed";
      result.interrupted = true;
      result.error = `interrupted: ${String(signal.reason ?? "requested")}`;
    }
    // A stage failed by its accounting exited 0 itself; the run still fails.
    const failedStage = result.stages.find((stage) => stage.state === "failed");
    result.exitCode = failedStage ? failedStage.code || 1 : result.state === "passed" ? 0 : 1;
    const terminalComparison = compareSourceIds(result.sourceIdBefore, result.sourceIdAfter);
    const sourceMatches = terminalComparison === "matched";
    if (!sourceMatches) {
      const changed = terminalComparison === "mismatch";
      const sourceReason = changed ? "input-changed" : "input-unverified";
      const sourceDetail = sourceRefusal ?? driftError(changed ? "source_id changed during execution"
        : "source_id cannot be verified after execution", result.sourceIdBefore, result.sourceIdAfter);
      result.sourceInputReason = sourceReason;
      result.error ??= sourceDetail;
      if (!changed) {
        result.sourceUnavailableReason = sourceDetail;
        if (result.input?.kind === "commit") {
          result.input.unavailableReason = sourceDetail;
          delete result.input.outcome;
        }
      }
      // Keep an actual command failure and its code. A passed stage alone
      // cannot turn missing or changed source evidence into a passing run.
      if (result.state === "passed") {
        result.state = "failed"; result.exitCode = 1; result.reason = sourceReason;
      } else { result.reason ??= sourceReason; }
      if (result.input?.kind === "commit" && changed) result.input.outcome = "input_changed";
    }
    if (result.input?.kind === "commit") {
      result.input.eligible = result.input.outcome === "clean" && result.state === "passed"
        && sourceMatches;
    }
  } catch (error) {
    if (error instanceof OwnerCleanupPending) {
      cancellation?.close();
      throw error;
    }
    result.state = "failed";
    const failedStage = result.stages.find((stage) => stage.state === "failed");
    result.exitCode = failedStage?.code || 1;
    result.error = boundedRunError(error.message, runDir);
    if (error.code === "RUN_RECORD_OUTPUT_LIMIT") refuseRunSource(result, error.artifact);
    if (result.input?.kind === "commit") result.input.eligible = false;
    if (interrupted() || error.interrupted) {
      result.interrupted = true;
      result.error = `interrupted: ${String(signal?.reason ?? error.message)}`;
    } else if (error.setupFailure) result.setupFailure = error.setupFailure;
    for (const stage of [...(result.preflight ?? []), ...(result.toolchainProbes ?? []), ...result.stages]) {
      if (stage.state === "running") {
        stage.state = "failed";
        stage.ended = new Date().toISOString();
        stage.error = boundedRunError(error.message, runDir);
      }
    }
  }
  cancellation?.close();
  if (cancellation?.wasRequested() && !commandDecidedRun) {
    result.cancelled = !unresolvedCleanup && cancellationCleanup !== "unresolved";
    result.reason ??= result.cancelled ? "cancelled" : "cancellation_cleanup_unresolved";
  }
  if (!result.cancelled) attachFailureInvestigation(result, runDir);
  if (result.error) result.error = boundedRunError(result.error, runDir);
  result.ended = new Date().toISOString();
  save(resultPath, result);
  if (tempStorage) {
    const cleanup = cleanupLauncherTestTemp(tempStorage, {
      removeRunRoot: !result.cancelled && !result.interrupted && !unresolvedCleanup &&
        (result.state === "passed" || !commandMayHaveUsedTemp),
    });
    if (cleanup.error) console.error(cleanup.error.message);
  }
  return result;
}

// Why a committed-input run earns no verification credit from its start;
// nothing when it was registered and bound, or when the host's answer is
// unknown. Credit rests on the host tracking the run from its start, so no
// later step registers a finished run: the correction is a new run
// registered that way. A plain-input run already says why on its
// `input: plain` line.
export function unregisteredCreditLine(request, result) {
  // The worker checks the request and registration again before readiness; a
  // committed-input run it stopped there ran nothing, whatever the launcher
  // saw at creation. Its error marks it so even when the request is unreadable.
  if (typeof result?.error === "string" && result.error.startsWith(committedStartupFailure)) {
    return `verification: none; no tests ran: the run's worker could not confirm its request or registration before readiness; ${registrationCorrection}`;
  }
  if (request?.input !== "commit" || result?.inputSelection?.kind === "plain") return undefined;
  const registration = request.registration;
  if (["failed", "pending"].includes(result?.registration?.state)) {
    // A store in repair is the cause; the claim and root are not at fault.
    if (result.registration.storeTransient) {
      return `verification: none; no tests ran: the project's Engram store stayed in repair; once it is ready, ${registrationCorrection}`;
    }
    // The host may hold the registration even though it was not confirmed;
    // what is certain is that no stage ran. A pending registration is not
    // resumed by this run: credit needs a new run.
    if (result.registration.state === "pending") {
      return `verification: none; no tests ran: the registration was not confirmed and the host may still hold it; for credit, start a new run: ${registrationCorrection}`;
    }
    return `verification: none; no tests ran: the registration was refused or could not be confirmed; ${registrationCorrection}`;
  }
  let cause;
  if (registration?.state === "untracked") {
    cause = "it had no TermAl host or session";
  } else if (registration?.state === "registered" && registration.bound === false) {
    cause = "it was not bound to a claim: the host bound it to no claim the session holds";
  } else if (registration === undefined && result?.registration === undefined) {
    // A launch stopped or killed while registering records no outcome, and
    // a stage runs only after its registration is recorded. Whether the host
    // still holds it is unknown.
    return `verification: none; no tests ran: its registration was never recorded as complete (the launch stopped while registering, or is still registering); ${registrationCorrection}`;
  } else {
    return undefined;
  }
  return `verification: none; not registered at start for credit: ${cause}; ${registrationCorrection}`;
}

// A launch killed between its two first records leaves only its request. A
// committed request that passes its own checks still says no tests ran and
// how to get credit; anything else has no summary.
function requestOnlySummary(runDir) {
  let request;
  try {
    request = readJson(join(runDir, "request.json"));
    validateRequestRecord(runDir, request);
  } catch { return undefined; }
  if (request.input !== "commit") return undefined;
  const creditLine = unregisteredCreditLine(request, undefined);
  return creditLine && `${[
    `UNKNOWN (no terminal result; running or interrupted) ${request.runId} exit=unknown`,
    `results: ${join(runDir, "results.json")} (never written)`,
    creditLine,
  ].join("\n")}\n`;
}

// Engram's receipt for the run's record, as the host mirrored it: the record
// ids and the run outcome Engram recorded. Text from the file is bounded and
// stripped of control characters; it is reported, never trusted as a verdict.
function verificationReceiptLine(verification) {
  const clean = (value) => String(value).replace(/[\x00-\x1f\x7f]/g, " ").slice(0, diagnosticLimit);
  const receipt = verification.receipt ?? {};
  const records = Array.isArray(receipt.verifications)
    ? receipt.verifications.map((entry) => entry?.record_id).filter((id) => typeof id === "string")
    : [];
  const status = verification.state === "settled" ? "settled"
    : verification.state === "unassociated" ? "unassociated" : "received, not yet settled";
  const ids = records.length ? clean(records.join(" ")) : "none named";
  const outcome = typeof receipt.run_outcome === "string" ? clean(receipt.run_outcome) : "unknown";
  return `verification: ${status}; Engram record(s) ${ids}; run outcome ${outcome}`;
}

export async function summarize(runDir) {
  let result;
  try {
    result = readJson(join(runDir, "results.json"));
  } catch (error) {
    const requestOnly = error.code === "ENOENT" ? requestOnlySummary(runDir) : undefined;
    if (requestOnly) return requestOnly;
    throw error;
  }
  const terminal = isTerminal(result);
  const lines = [
    `${terminal ? result.cancelled ? "CANCELLED" : result.state === "passed" ? "PASS" : "FAIL" : "UNKNOWN (no terminal result; running or interrupted)"} ${result.runId} exit=${terminal ? result.exitCode : "unknown"}`,
    `results: ${join(runDir, "results.json")}`,
  ];
  if (result.scope?.kind === "category") {
    lines.push(`scope: category ${result.scope.category} (Vitest project ${result.scope.project}): ${result.scope.label ?? partialCheckLabel}`);
  }
  const inputLine = commitInputSummaryLine(result);
  if (inputLine) lines.push(inputLine);
  if (Object.hasOwn(result, "sourceIdBefore") || Object.hasOwn(result, "sourceIdAfter")) {
    let request;
    try { request = readJson(join(runDir, "request.json")); } catch { /* Missing input is unknown. */ }
    const opening = compareSourceIds(request?.sourceId, result.sourceIdBefore);
    const comparison = opening === "matched"
      ? compareSourceIds(result.sourceIdBefore, result.sourceIdAfter)
      : opening;
    lines.push(`input: ${comparison}; source_id; boundary comparison only, not host check credit`);
  }
  // The host writes this separately after launcher completion. Reading it
  // reports delivery status; it never changes the run's native verdict.
  try {
    const verification = readJson(join(runDir, "engram-verification-record-state.json"));
    if (verification.state === "rejected") {
      const detail = typeof verification.detail === "string" ? verification.detail : "reason unavailable";
      lines.push(`verification: rejected: ${detail.replace(/[\r\n\x1b]/g, " ").slice(0, diagnosticLimit)}`);
    } else if (verification.state === "pending" && verification.reason?.kind === "binding_deferred") {
      const field = verification.reason.field;
      if (field === "claim_live" || field === "root_bound") {
        lines.push(`verification: pending (field: ${field}). Waiting for the original holder and workspace`);
      }
    } else if (verification.state === "settled" || verification.state === "received") {
      lines.push(verificationReceiptLine(verification));
    } else if (verification.state === "unassociated") {
      const reason = typeof verification.reason === "string" ? verification.reason : "reason unavailable";
      lines.push(`${verificationReceiptLine(verification)}; no host check credit: ${
        reason.replace(/[\r\n\x1b]/g, " ").slice(0, diagnosticLimit)}`);
    }
  } catch (error) {
    if (error.code !== "ENOENT") lines.push("verification: status unreadable");
  }
  let creditRequest;
  try { creditRequest = readJson(join(runDir, "request.json")); } catch { /* Unknown registration names no cause. */ }
  const creditLine = unregisteredCreditLine(creditRequest, result);
  if (creditLine) lines.push(creditLine);
  const gateLine = commitInputGateSummaryLine(result);
  if (gateLine) lines.push(gateLine);
  const liveTests = result.stages?.find((stage) => stage.liveTests?.length)?.liveTests;
  if (liveTests) lines.push(`live tests: ${liveTests.join(" ")}`);
  const investigation = result.cancelled ? undefined : result.failureInvestigation ??
    (terminal && result.state === "failed" ? failureInvestigation(runDir) : undefined);
  if (investigation) {
    lines.push(`INVESTIGATION REQUIRED: ${investigation.action}`);
    lines.push(investigation.retryPolicy);
  }
  if (result.error) lines.push(`runner: ${result.error.slice(0, diagnosticLimit)}`);
  lines.push(...(result.diskSpace?.warnings ?? []));
  let remaining = 6000;
  // Failure excerpts get first use of the shared budget; earlier successful
  // commands may emit warnings but must not crowd out the actual failure.
  const entries = [
    ...(result.preflight ?? []).filter((probe) => probe.diagnostics?.text || probe.error || probe.cleanup || probe.stall).map((probe) => ({
      ...probe,
      failed: probe.code !== 0 || Boolean(probe.error),
      header: `preflight ${probe.name}: exit=${probe.code} log=${probe.log}`,
    })),
    ...(result.toolchainProbes ?? []).filter((probe) => probe.interrupted ||
      (probe.processOwner && (probe.cleanup?.state !== "reaped" || probe.error))).map((probe) => ({
      ...probe, failed: Boolean(probe.interrupted) || probe.cleanup?.state !== "reaped",
      header: `toolchain probe ${probe.name}: exit=${probe.code ?? "unknown"} log=${probe.log}`,
    })),
    ...result.stages.map((stage) => ({
      ...stage,
      failed: stage.state === "failed",
      header: `${stage.name}: ${stage.state} exit=${stage.code ?? "unrun/unknown"}${stage.log ? ` log=${stage.log}` : ""}`,
    })),
  ].sort((left, right) => Number(right.failed) - Number(left.failed));
  for (const stage of entries) {
    lines.push(stage.header);
    if (stage.cleanup) lines.push(`cleanup=${stage.cleanup.state} trigger=${stage.cleanup.trigger} pids=${JSON.stringify(stage.cleanup.pids ?? [])} scope=${stage.cleanup.pidScope ?? "unspecified"}`.slice(0, diagnosticLimit));
    if (stage.ownerDiagnostics && stage.failed) lines.push(`owner exit=${stage.ownerDiagnostics.code ?? "unknown"} signal=${stage.ownerDiagnostics.signal ?? "none"} stderr=${stage.ownerDiagnostics.stderr}`.slice(0, diagnosticLimit));
    if (stage.stall) lines.push(`progress=${stage.stall.state} episode=${stage.stall.episode} inactive-ms=${stage.stall.inactiveMs ?? "unknown"} pid=${stage.stall.pid} log=${stage.stall.log}`.slice(0, diagnosticLimit));
    if (stage.error) lines.push(stage.error.slice(0, diagnosticLimit));
    if (stage.diagnostics?.text) {
      const text = stage.diagnostics.text.trimEnd();
      if (remaining > 0) lines.push(text.slice(0, remaining));
      if (text.length > remaining) lines.push("[summary diagnostics truncated; full output in log]");
      remaining = Math.max(0, remaining - text.length);
    }
    if (stage.diagnostics?.truncated) lines.push("[diagnostics truncated; full output in log]");
  }
  lines.push(...panicJournalSummaryLines(result, runDir));
  lines.push(...accountingSummaryLines(result.stages));
  lines.push(...focusedCountSummaryLines(result));
  lines.push(...durationSummaryLines(result.stages));
  if (result.limitations) lines.push(result.limitations);
  return `${lines.join("\n")}\n`;
}

export async function notifyRun(runDir, env = process.env, send = runCommand) {
  const request = readJson(join(runDir, "request.json"));
  const result = readJson(join(runDir, "results.json"));
  if (!isTerminal(result)) {
    throw new Error("cannot notify before terminal results are saved");
  }
  if (result.notificationEligible === false) {
    throw new Error("this run's request failed validation, so no completion may be sent for it");
  }
  const { cli, notifyTo } = validateNotification(request, env);
  const messageFile = join(runDir, "notification.message.txt");
  if (!existsSync(messageFile)) {
    const temporaryMessageFile = `${messageFile}.${process.pid}.${randomUUID()}.tmp`;
    try {
      writeFileSync(temporaryMessageFile, await summarize(runDir), { flag: "wx" });
      try {
        linkSync(temporaryMessageFile, messageFile);
      } catch (error) {
        if (error.code !== "EEXIST") throw error;
      }
    } finally {
      try {
        unlinkSync(temporaryMessageFile);
      } catch (error) {
        if (error.code !== "ENOENT") throw error;
      }
    }
  }
  const args = [
    "mailbox",
    "send",
    "--to",
    notifyTo,
    "--message-file",
    messageFile,
    "--idempotency-key",
    `termal-tests:${request.runId}`,
    "--json",
  ];
  const log = join(runDir, `notification-${randomUUID()}.log`);
  const outcome = await send(cli, args, { cwd: request.root, env, log });
  const receipt = { ...outcome, log, attempted: new Date().toISOString() };
  save(join(runDir, `notification-receipt-${randomUUID()}.json`), receipt);
  try {
    save(join(runDir, "notification.json"), receipt);
  } catch (error) {
    if (!["EACCES", "EPERM"].includes(error.code)) throw error;
    const concurrent = readJson(join(runDir, "notification.json"));
    if (!concurrent || typeof concurrent !== "object" ||
        typeof concurrent.attempted !== "string" || typeof concurrent.log !== "string") {
      throw error;
    }
  }
  if (outcome.code !== 0 || outcome.error) {
    throw new Error(`notification failed; tests were NOT rerun. Retry: node scripts/test-launcher.mjs notify "${runDir}"; log=${log}`);
  }
  return receipt;
}

function notificationDelivered(runDir) {
  const path = join(runDir, "notification.json");
  if (!existsSync(path)) return false;
  const receipt = readJson(path);
  return receipt?.code === 0 && !receipt.error;
}

function stallSummary(observation) {
  return `STALLED ${observation.runId} stage=${observation.stage} pid=${observation.pid} no-output-ms=${observation.inactiveMs} log=${observation.log}`;
}

// Stall keys are separate from the eventual completion and are never retried
// automatically. An absent --notify leaves the durable/holder notice only.
export async function notifyStall(runDir, observation, env = process.env, send = runOwnedCommand) {
  const request = readJson(join(runDir, "request.json"));
  if (request.notifyTo === undefined) return;
  const { cli, notifyTo } = validateNotification(request, env);
  const name = `stall-${observation.stage}-${observation.episode}`;
  const message = join(runDir, `${name}.message.txt`);
  writeFileSync(message, `${stallSummary(observation)}\nThe command remains running. No timeout, termination or retry was triggered.\n`, { flag: "wx" });
  const outcome = await send(cli, ["mailbox", "send", "--to", notifyTo,
    "--message-file", message, "--idempotency-key", `termal-tests:${request.runId}:${name}`, "--json"], {
    cwd: request.root, env, log: join(runDir, `${name}.notification.log`),
    signal: AbortSignal.timeout(15000),
  });
  save(join(runDir, `${name}.receipt.json`), outcome);
  if (outcome.code !== 0 || outcome.error) throw new Error(`stall notification failed; see ${name}.receipt.json`);
}

// One best-effort message from an admitted runner that could not save a
// terminal result, so its coordinator is not left waiting. It says UNKNOWN,
// never PASS, and uses its own idempotency key: the run's completion key stays
// free for the genuine result a later `recover` sends.
export async function notifyRunnerFailure(runDir, error, env = process.env, send = runCommand) {
  const request = readJson(join(runDir, "request.json"));
  if (request.notifyTo === undefined) return undefined;
  const { cli, notifyTo } = validateNotification(request, env);
  const messageFile = join(runDir, "notification.runner-error.txt");
  writeFileSync(messageFile, [
    `UNKNOWN ${request.runId}: the runner could not save a terminal result: ${error.message}`.slice(0, diagnosticLimit),
    "Nothing here is a PASS, and no stage was rerun.",
    `Inspect: node scripts/test-launcher.mjs summary "${runDir}"`,
    `Once the worker has exited, settle the run: node scripts/test-launcher.mjs recover "${runDir}"`,
    "If results.json itself cannot be written, recover fails the same way and the run stays UNKNOWN.",
    "",
  ].join("\n"));
  const args = [
    "mailbox",
    "send",
    "--to",
    notifyTo,
    "--message-file",
    messageFile,
    "--idempotency-key",
    `termal-tests:${request.runId}:runner-error`,
    "--json",
  ];
  return send(cli, args, {
    cwd: request.root,
    env,
    log: join(runDir, `notification-runner-error-${randomUUID()}.log`),
  });
}

function isDetachedPlainFocused(request) {
  return request.detached === true && !request.full && request.input === undefined &&
    request.scope === undefined && request.liveEngram === undefined &&
    request.stages?.length === 1 && request.stages[0]?.name === "focused";
}

// Older workers could die before saving a probe's running entry. Include
// those owner requests in the same proof as the recorded attempts.
function recoverPlainPosixCommands(runDir, request, result) {
  const directory = realpathSync.native(runDir);
  const probes = [...(result.preflight ?? []), ...(result.toolchainProbes ?? [])];
  const unknown = (name, reason) => {
    throw new Error(`UNKNOWN: ${name} cleanup not confirmed: ${reason}. Preserve the run and retry recover after owner settlement.`);
  };
  for (const file of fs.readdirSync(directory)) {
    const name = /^preflight-([a-zA-Z0-9_-]+)\.log\.owner-request\.json$/u.exec(file)?.[1];
    if (!name || probes.some((probe) => probe.name === name)) continue;
    const log = join(directory, `preflight-${name}.log`);
    const toolchain = request.needsCargo && ["rustc", "rustup"].includes(name);
    if (!(toolchain || request.needsCargo && name === "cargo" || request.requiredBinaryEnv?.includes(name))) {
      unknown(name, "unexpected probe owner request");
    }
    let command;
    try { command = readJson(join(directory, file)).command; }
    catch (error) { unknown(name, error.message); }
    const args = name === "rustup" ? ["show", "active-toolchain"] : ["--version"];
    if (!isAbsolute(command ?? "") || name === "cargo" && command !== result.cargo?.path) {
      unknown(name, "probe command mismatch");
    }
    const probe = { name, log, cwd: request.root, command: [command, ...args], state: "running" };
    (result[toolchain ? "toolchainProbes" : "preflight"] ??= []).push(probe);
    probes.push(probe);
  }
  const [focused] = result.stages;
  if (result.stages.length !== 1 || focused.name !== "focused") unknown("focused", "stage mismatch");
  for (const entry of [...probes, focused]) {
    const name = entry === focused ? "focused" : `preflight-${entry.name}`;
    if (!/^[a-zA-Z0-9_-]+$/u.test(name)) unknown(name, "invalid log name");
    const log = join(directory, name + ".log");
    if (entry === focused && entry.state === "unrun" && !entry.processOwner &&
        entry.pid === undefined && !existsSync(log + ".owner-request.json")) continue;
    if (entry.state !== "running") {
      if (entry.cleanup?.state !== "reaped") unknown(name, "missing command cleanup");
      continue;
    }
    try { entry.cleanup = recoveredPosixCleanup(log, entry); }
    catch (error) { unknown(name, error.message); }
  }
}

// A registration ACK precedes source measurement. Only accept the two
// complete initial states createRun writes, never a partly published input.
function validateUnstartedPlain(runDir, request, result, env) {
  if (request.detached !== true || request.full !== false || request.input !== undefined ||
      request.scope !== undefined || request.liveEngram !== undefined ||
      request.typedLaunchStamp !== undefined || request.requestMessageId !== undefined ||
      request.registration?.state !== "registered" || !request.notifyTo ||
      typeof request.started !== "string" || !Number.isFinite(Date.parse(request.started)) ||
      request.stages?.length !== 1 || request.stages[0]?.name !== "focused" ||
      !Number.isSafeInteger(request.creatorPid) || request.creatorPid <= 0 ||
      result.inputSelection?.kind !== "plain" || typeof result.inputSelection.reason !== "string" ||
      !result.inputSelection.reason.trim()) {
    throw new Error("no process ever took ownership of this run and it is not a registered detached plain focused launch; inspect it with summary");
  }
  validateInitialRequest(runDir, request, env);
  const expected = join(gitRunDirectory(request.root, isolatedGitEnvironment(env)), request.runId);
  if (realpathSync.native(runDir) !== expected) {
    throw new Error("run directory does not belong to the recorded checkout");
  }
  const source = unknownSource("not_yet_measured");
  const inputPath = join(runDir, "input.json");
  if (request.sourceId === undefined) {
    if (fs.lstatSync(inputPath, { throwIfNoEntry: false })) {
      throw new Error("incomplete source publication before admission");
    }
  } else {
    validateInitialResult(request, result);
    const input = readJson(inputPath);
    if (!isDeepStrictEqual(input, { root: input.root, sourceId: request.sourceId }) ||
        realpathSync.native(input.root) !== realpathSync.native(request.root)) {
      throw new Error("source record differs from the original request");
    }
    delete source.unknownReason;
    source.commit = request.sourceId.commit;
    source.tree = request.sourceId.tree;
    source.clean = result.source?.clean;
    source.launcherVersion = result.source?.launcherVersion;
    if (typeof source.clean !== "boolean" ||
        (request.sourceId.git_delta && source.clean === request.sourceId.git_delta.dirty) ||
        !(source.launcherVersion === null || /^[a-f0-9]{40}(?:[a-f0-9]{24})?$/u.test(source.launcherVersion))) {
      throw new Error("invalid initial source metadata");
    }
  }
  source.measuredAt = result.source?.measuredAt;
  if (typeof source.measuredAt !== "string" || !Number.isFinite(Date.parse(source.measuredAt)) ||
      !isDeepStrictEqual(result, {
        runId: request.runId, state: "running", started: request.started, source,
        sourceIdBefore: null, sourceIdAfter: null,
        inputSelection: { kind: "plain", reason: result.inputSelection.reason },
        preflight: [], stages: [{ name: "focused", state: "unrun" }],
      })) {
    throw new Error("missing worker pid without pristine initial results; execution cannot be excluded");
  }
}

// Called under recovery.lock. A dead creator cannot rule out a late child.
// Compete for the same permanent exclusive admission as executeRun. Even
// a failed save must leave execution.lock in place and the result unknown.
async function recoverBeforeAdmission(runDir, env, request, initial, readResult, isAlive, saveResult) {
  const requestPath = join(runDir, "request.json");
  const resultPath = join(runDir, "results.json");
  const original = readFileSync(requestPath);
  const before = readFileSync(resultPath);
  if (!isDeepStrictEqual(JSON.parse(original), request) || !isDeepStrictEqual(JSON.parse(before), initial)) {
    throw new Error("launch records changed during recovery");
  }
  validateUnstartedPlain(runDir, request, initial, env);
  const requireCreatorExited = () => {
    if (isAlive(request.creatorPid)) throw new Error("detached launcher creator may still be running");
  };
  requireCreatorExited();
  await validateRunRegistration(request, env, runDir);
  const recheck = () => {
    requireCreatorExited();
    if (!readFileSync(requestPath).equals(original)) throw new Error("request changed during recovery");
    const bytes = readFileSync(resultPath);
    const result = readResult(JSON.parse(bytes));
    if (isTerminal(result)) return result;
    if (!bytes.equals(before)) throw new Error("results changed during recovery");
    validateUnstartedPlain(runDir, request, initial, env);
    return null;
  };
  const completed = recheck();
  if (completed) return { result: completed, settled: false };
  const lock = join(runDir, "execution.lock");
  let fd;
  try {
    fd = openSync(lock, "wx");
  } catch (error) {
    if (error.code !== "EEXIST") throw error;
    throw new Error("execution.lock already exists. Admission cannot be excluded. Leave the evidence intact and use a disjoint worktree.", { cause: error });
  }
  try {
    fsyncSync(fd);
    await validateRunRegistration(request, env, runDir);
    const terminal = recheck();
    if (terminal) return { result: terminal, settled: false };
    const owned = fs.fstatSync(fd);
    const current = fs.lstatSync(lock);
    if (!current.isFile() || current.dev !== owned.dev || current.ino !== owned.ino || current.size !== 0) {
      throw new Error("exclusive admission changed during recovery");
    }
    const result = { ...initial, state: "failed", interrupted: true, exitCode: 1,
      ended: new Date().toISOString(), error: "interrupted before admission; no stage ran" };
    attachFailureInvestigation(result, runDir);
    saveResult(resultPath, result);
    return { result, settled: true };
  } catch (error) {
    throw new Error(`UNKNOWN after exclusive admission. Keep execution.lock and use a disjoint worktree. ${error.message}`, { cause: error });
  } finally {
    closeSync(fd);
  }
}

// Settles a run once, on request. It refuses while a recorded worker may
// still be alive. Before ownership, only the exclusive detached plain
// recovery above may settle a run. A settled run is failed and marked
// interrupted; a stage that was running has an unknown outcome, never a pass.
// `recovery.lock` serialises settlement and is released after every attempt,
// allowing a retry for a recorded worker. The result is reread under it so a
// terminal result the worker saved meanwhile is kept, not overwritten. The
// completion then goes out as `notify` would send it, under the run's own key,
// and only from the session that owns the run.
export async function recoverRun(runDir, env = process.env, {
  send = runCommand,
  isAlive = processMayBeAlive,
  saveResult = save,
} = {}) {
  const resultPath = join(runDir, "results.json");
  const request = readJson(join(runDir, "request.json"));
  const readResult = (current = readJson(resultPath)) => {
    if (!current || typeof current !== "object" || current.runId !== basename(runDir) ||
        !Array.isArray(current.stages)) {
      throw new Error(`results.json does not describe run ${basename(runDir)}`);
    }
    return current;
  };
  let result = readResult();
  const commandEntries = () => [...(result.preflight ?? []), ...(result.toolchainProbes ?? []), ...result.stages];
  const requireOwnersExited = () => {
    for (const entry of commandEntries()) {
      if (entry.state !== "running" || !entry.processOwner) continue;
      const { pid, bootstrapPid } = entry.processOwner;
      const active = [pid, bootstrapPid].find((candidate) =>
        Number.isSafeInteger(candidate) && candidate > 0 && isAlive(candidate));
      if (active !== undefined) {
        const remedy = isDetachedPlainFocused(request)
          ? "Start a new run in a disjoint worktree."
          : "Start a new run.";
        throw new Error(`process owner pid ${active} may still be cleaning up. Wait before recovering. If this PID was reused, the run stays UNKNOWN. ${remedy} Leave its evidence intact (docs/test.md).`);
      }
    }
  };
  let settled = false;
  if (!isTerminal(result)) {
    const beforeAdmission = result.pid === undefined;
    if (!beforeAdmission && (!Number.isSafeInteger(result.pid) || result.pid <= 0)) {
      throw new Error("no process ever took ownership of this run; invalid worker pid");
    }
    if (!beforeAdmission && isAlive(result.pid)) {
      throw new Error(`worker pid ${result.pid} may still be running; wait for its completion, or see docs/test.md if that pid now belongs to another process`);
    }
    if (!beforeAdmission) requireOwnersExited();
    const lock = join(runDir, "recovery.lock");
    let locked = false;
    try {
      closeSync(openSync(lock, "wx"));
      locked = true;
    } catch (error) {
      if (error.code !== "EEXIST") throw error;
    }
    try {
      // Read again under the lock: the worker, or a concurrent recovery,
      // may have saved a terminal result since the first read.
      const initial = result;
      result = readResult();
      if (!isTerminal(result) && !locked) {
        throw new Error(`another recovery of this run is in progress, or one was killed before releasing ${lock}`);
      }
      if (!isTerminal(result) && beforeAdmission) {
        if (!isDeepStrictEqual(result, initial)) throw new Error("results changed before recovery");
        ({ result, settled } = await recoverBeforeAdmission(runDir, env, request, initial, readResult, isAlive, saveResult));
      } else if (!isTerminal(result)) {
        requireOwnersExited();
        const plainPosix = process.platform !== "win32" && isDetachedPlainFocused(request);
        if (plainPosix) recoverPlainPosixCommands(runDir, request, result);
        const interruption = `worker ${result.pid} exited without saving a terminal result`;
        const firstFailure = result.stages.find((stage) => stage.state === "failed");
        for (const stage of commandEntries()) {
          if (stage.state === "running") {
            if (!plainPosix && stage.processOwner) {
              try {
                const owned = readJson(stage.processOwner.ledger);
                if (owned.nonce !== stage.processOwner.nonce) throw new Error("process owner ledger nonce mismatch");
                stage.cleanup = owned.cleanup;
              } catch (error) {
                stage.cleanup = { state: "unresolved", trigger: "launcher-exit", error: error.message };
              }
            }
            stage.state = "failed";
            stage.interrupted = true;
            stage.ended = new Date().toISOString();
            stage.error = `interrupted: ${interruption}; this command's outcome is unknown`;
          }
        }
        Object.assign(result, {
          state: "failed",
          exitCode: Number.isInteger(firstFailure?.code) && firstFailure.code !== 0 ? firstFailure.code : 1,
          interrupted: true,
          error: `interrupted: ${interruption}; no stage was rerun`,
          ended: new Date().toISOString(),
        });
        if (result.input?.kind === "commit") result.input.eligible = false;
        delete result.cancellationKeyDigest;
        attachFailureInvestigation(result, runDir);
        saveResult(resultPath, result);
        settled = true;
      }
    } finally {
      if (locked) {
        try {
          unlinkSync(lock);
        } catch (error) {
          if (error.code !== "ENOENT") throw error;
        }
      }
    }
  }
  let notification = "not requested";
  if (request.notifyTo !== undefined) {
    if (result.notificationEligible === false) {
      notification = "not sent: the run's request failed validation";
    } else if (notificationDelivered(runDir)) notification = "already delivered";
    else if (env.TERMAL_SESSION_ID?.trim() !== request.owner) {
      notification = "not sent: only the session that owns the run may send its completion";
    } else {
      await notifyRun(runDir, env, send);
      notification = "sent";
    }
  }
  return { settled, notification };
}

async function sendWorkerReady(runDir) {
  if (typeof process.send !== "function") {
    throw new Error("detached worker has no readiness IPC channel");
  }
  await new Promise((resolveReady, rejectReady) => {
    process.send({ type: "READY", runDir: resolve(runDir) }, (error) => {
      if (error) rejectReady(error);
      else resolveReady();
    });
  });
}

async function finish(runDir, { workerHandshake = false, cancellationKey } = {}) {
  // Admission is the point after which this process owns the run: a failure
  // before it (another owner's lock) must not speak for the run.
  let admitted = false;
  let result;
  const interruption = new AbortController();
  const onInterrupt = () => interruption.abort("SIGINT");
  const onTerminate = () => interruption.abort("SIGTERM");
  try {
    result = await executeRun(runDir, process.env, {
      cancellationController: interruption,
      cancellationKey,
      commandPhase: () => {
        process.once("SIGINT", onInterrupt);
        process.once("SIGTERM", onTerminate);
        return () => {
          process.off("SIGINT", onInterrupt);
          process.off("SIGTERM", onTerminate);
        };
      },
      onReady: async () => {
        admitted = true;
        if (workerHandshake) await sendWorkerReady(runDir);
      },
    });
  } catch (error) {
    process.exitCode = 1;
    // A terminal result may already be on disk (a later annotation failed):
    // then the run's own completion goes out, not an UNKNOWN notice.
    let saved;
    try {
      const current = readJson(join(runDir, "results.json"));
      if (isTerminal(current)) saved = current;
    } catch {
      // Unreadable results are exactly what the UNKNOWN notice reports.
    }
    const reportRunnerFailure = admitted || error instanceof OwnerCleanupPending;
    process.stderr.write(!reportRunnerFailure
      ? `FAIL launcher: failed before admission: ${error.message}\n`
      : saved
        ? `FAIL launcher: runner error after its terminal result was saved: ${error.message}\n`
        : `FAIL launcher: no terminal result was saved: ${error.message}\n`);
    if (reportRunnerFailure) {
      try {
        if (!saved) {
          const outcome = await notifyRunnerFailure(runDir, error);
          if (outcome && (outcome.code !== 0 || outcome.error)) {
            process.stderr.write(`runner-failure notification failed: ${outcome.error ?? `exit ${outcome.code}`}\n`);
          }
        } else if (saved.notificationEligible !== false &&
            readJson(join(runDir, "request.json")).notifyTo) {
          await notifyRun(runDir);
        }
      } catch (notifyError) {
        process.stderr.write(`notification failed: ${notifyError.message}\n`);
      }
    }
    return;
  } finally {
    process.off("SIGINT", onInterrupt);
    process.off("SIGTERM", onTerminate);
  }
  process.stdout.write(await summarize(runDir));
  process.exitCode = result.exitCode;
  if (result.notificationEligible !== false && readJson(join(runDir, "request.json")).notifyTo) {
    try {
      await notifyRun(runDir);
    } catch (error) {
      process.stderr.write(`${error.message}\n`);
      process.exitCode ||= 1;
    }
  }
}

function closedBeforeReadyError(log, code, signal) {
  let detail = "";
  try {
    detail = readFileSync(log, "utf8").slice(-diagnosticLimit).trim();
  } catch {
    // The close status still identifies the failed admission.
  }
  // The run's own credit line, read from its records, so a long log tail
  // cannot push it out of the refusal.
  const runDir = dirname(log);
  let request;
  let result;
  try { request = readJson(join(runDir, "request.json")); } catch { /* An unreadable request names no input. */ }
  try { result = readJson(join(runDir, "results.json")); } catch { /* Unreadable results name no cause. */ }
  const credit = unregisteredCreditLine(request, result);
  return new Error(
    `detached worker closed before readiness (exit=${code ?? "unknown"}, signal=${signal ?? "none"})${detail ? `: ${detail}` : ""}${credit ? `; ${credit}` : ""}`,
  );
}

export async function startDetachedRun(runDir, env = process.env, cancellationKey = randomBytes(32).toString("hex")) {
  const log = join(runDir, "launcher.log");
  const fd = openSync(log, "wx");
  try {
    const child = spawn(process.execPath, [script, "_run", runDir], {
      detached: true,
      windowsHide: true,
      stdio: ["ignore", fd, fd, "ipc"],
      env: scrubCancellationEnvironment({ ...env }),
    });
    const completion = new Promise((resolveCompletion) => {
      child.once("exit", (code, signal) => resolveCompletion({ code, signal }));
    });
    await new Promise((resolveReady, rejectReady) => {
      let settled = false;
      let keySent = false;
      const cleanup = () => {
        child.off("message", onMessage);
        child.off("error", onError);
        child.off("close", onClose);
      };
      const settle = (action, value) => {
        if (settled) return;
        settled = true;
        cleanup();
        action(value);
      };
      const onMessage = (message) => {
        if (message?.type === "CANCELLATION_KEY_REQUEST" && !keySent) {
          keySent = true;
          child.send({ type: "CANCELLATION_KEY", key: cancellationKey }, (error) => {
            if (error) {
              settle(rejectReady, error);
              if (child.connected) child.disconnect();
            }
          });
        } else if (keySent && message?.type === "READY" && message.runDir === resolve(runDir)) {
          settle(resolveReady);
        }
      };
      const onError = (error) => settle(rejectReady, error);
      const onClose = (code, signal) => {
        settle(rejectReady, closedBeforeReadyError(log, code, signal));
      };
      child.on("message", onMessage);
      child.once("error", onError);
      child.once("close", onClose);
    });
    if (child.connected) child.disconnect();
    child.unref();
    return { pid: child.pid, completion };
  } finally {
    closeSync(fd);
  }
}

function readDetachedCancellationKey() {
  // A direct internal worker invocation has no caller to receive a key.
  // Keep its admission diagnostics without enabling external cancellation.
  if (!process.connected) return randomBytes(32).toString("hex");
  return new Promise((resolveKey, reject) => {
    const disconnected = () => reject(new Error("detached launcher lost its parent before receiving its key"));
    process.once("disconnect", disconnected);
    process.once("message", (message) => {
      process.off("disconnect", disconnected);
      if (message?.type !== "CANCELLATION_KEY" || !/^[a-f0-9]{64}$/u.test(message.key ?? "")) {
        reject(new Error("detached launcher received an invalid cancellation key"));
        return;
      }
      resolveKey(message.key);
    });
    process.send({ type: "CANCELLATION_KEY_REQUEST" }, (error) => {
      if (error) reject(error);
    });
  });
}

function parseCommon(args) {
  let notifyTo;
  let detach = false;
  let liveBinary;
  let input;
  let requestMessageId;
  const requiredBinaryEnv = [];
  while (args.length && args[0] !== "--") {
    const flag = args.shift();
    if (flag === "--detach") detach = true;
    else if (flag === "--input" && ["commit", "plain"].includes(args[0])) input = args.shift();
    else if (flag === "--request-message-id") {
      if (requestMessageId !== undefined || !args.length) throw new Error("request-message-id requires one non-duplicate message id");
      requestMessageId = validateRequestMessageId(args.shift());
    }
    else if (flag === "--notify" && args.length) notifyTo = args.shift();
    else if (flag === "--require-binary-env" && /^[A-Z][A-Z0-9_]*$/u.test(args[0] ?? "")) {
      requiredBinaryEnv.push(args.shift());
    } else if (flag === "--engram-binary" && args.length) liveBinary = args.shift();
    else if (flag === "--engram-sha256") throw new Error("--engram-sha256 was removed; select the program with --engram-binary. Engram source_id identifies the input.");
    else throw new Error(`invalid option: ${flag}`);
  }
  if (args[0] === "--") args.shift();
  return { notifyTo, detach, liveBinary, input, requestMessageId, requiredBinaryEnv, rest: args };
}

async function main(args) {
  const mode = args.shift();
  if (mode === "plan") {
    // Comparison data only: prints the plan for the host the input describes.
    if (args.length !== 1) throw new Error("plan requires one input JSON file");
    process.stdout.write(`${JSON.stringify(fullGatePlan(readJson(resolve(args[0]))), null, 2)}\n`);
    return;
  }
  if (mode === "cancel") {
    const cancellationKey = process.env[cancelKeyEnvironment];
    scrubCancellationEnvironment(process.env);
    const stalledOnly = args[0] === "--stalled";
    if (stalledOnly) args.shift();
    if (args.length !== 1) throw new Error("cancel requires [--stalled] RUN_DIRECTORY");
    const runDir = realpathSync.native(resolve(args[0]));
    const request = readJson(join(runDir, "request.json"));
    validateRequestRecord(runDir, request);
    if (realpathSync.native(gitRunDirectory(request.root, isolatedGitEnvironment(process.env))) !== dirname(runDir)) {
      throw new Error("run directory does not belong to the recorded checkout");
    }
    if (!cancellationKey && stalledOnly && request.full && request.detached &&
        usesPrivateCancellation()) {
      await requestPrivateCancellation(request.runId, { action: "stop" });
    } else {
      requestRunCancellation(runDir, request, readJson(join(runDir, "results.json")),
        cancellationKey, stalledOnly);
    }
    console.log(`Cancellation requested; the owner will record the outcome. ${runDir}`);
    return;
  }
  if (["summary", "notify", "recover", "_run"].includes(mode)) {
    if (args.length !== 1) throw new Error(`${mode} requires one run directory`);
    const runDir = resolve(args[0]);
    if (mode === "summary") {
      process.stdout.write(await summarize(runDir));
      return;
    }
    if (mode === "notify") {
      await notifyRun(runDir);
      console.log(`Notification sent; tests not rerun. ${runDir}`);
      return;
    }
    if (mode === "recover") {
      const { settled, notification } = await recoverRun(runDir);
      process.stdout.write(await summarize(runDir));
      console.log(`${settled ? "Settled as interrupted" : "Already terminal"}; notification ${notification}; tests not rerun.`);
      return;
    }
    scrubCancellationEnvironment(process.env);
    const cancellationKey = await readDetachedCancellationKey();
    await finish(runDir, { workerHandshake: true, cancellationKey });
    return;
  }
  if (!["full", "focused", "live", "category"].includes(mode)) {
    throw new Error("usage: test-launcher.mjs full|focused|live [--notify SESSION] [--detach] [--input commit|plain] [--request-message-id MESSAGE_ID (full/focused only)] [--require-binary-env NAME] [--engram-binary ABSOLUTE] [-- COMMAND ARGS... | -- LIVE_TEST_PATH...] | category NAME [--notify SESSION] [--detach] [--input commit|plain] | summary|notify|recover RUN_DIR | cancel [--stalled] RUN_DIR | plan INPUT_JSON");
  }
  // A category is resolved, or refused, before any run directory exists.
  let category;
  if (mode === "category") {
    const name = args.shift();
    if (!name || name.startsWith("-")) {
      throw new Error("category requires a NAME: one of the UI categories in ui/test-categories.ts");
    }
    category = resolveCategory(await loadCategoryManifest(repository), name);
  }
  const options = parseCommon(args);
  if (options.requestMessageId !== undefined && !["full", "focused"].includes(mode)) {
    throw new Error("request-message-id is supported only by full and focused");
  }
  if (mode === "category" && (options.rest.length || options.liveBinary ||
      options.requiredBinaryEnv.length)) {
    throw new Error("category takes only NAME, --notify and --detach, plus --input commit or plain");
  }
  if (mode === "full" && options.rest.length) throw new Error("full takes no command");
  if (mode === "focused" && !options.rest.length) throw new Error("focused requires -- COMMAND ARGS");
  if (mode === "live" && !options.liveBinary) {
    throw new Error("live requires --engram-binary ABSOLUTE, optionally followed by -- LIVE_TEST_PATH...");
  }
  // Named live tests are refused before any run directory exists.
  const liveTests = mode === "live" ? liveTestNames(options.rest) : [];
  if (mode !== "live" && options.liveBinary) {
    throw new Error("Engram pin options are valid only in live mode");
  }
  if (options.detach && !options.notifyTo) {
    throw new Error("detached mode requires a different coordinator --notify SESSION; otherwise use foreground host completion wait");
  }
  const stages = mode === "full"
    ? requiredStages()
    : mode === "live"
      ? [liveStage(process.platform, process.env, liveTests)]
      : mode === "category"
        ? [categoryStage(category)]
        : [{ name: "focused", command: options.rest[0], args: options.rest.slice(1) }];
  scrubCancellationEnvironment(process.env);
  const runDir = await createRun({
    stages,
    notifyTo: options.notifyTo,
    requiredBinaryEnv: options.requiredBinaryEnv,
    prerequisiteFiles: mode === "full"
      ? requiredFiles()
      : mode === "live"
        ? [join(repository, "src", "tests", "engram_root_recovery_live.rs")]
        : mode === "category" ? categoryRequiredFiles() : [],
    ...(mode === "category"
      ? { scope: {
        kind: "category",
        category: categoryName(category),
        project: category.name,
        label: partialCheckLabel,
      } }
      : {}),
    needsCargo: mode === "full" || mode === "live",
    liveEngram: mode === "live"
      ? { path: options.liveBinary }
      : undefined,
    full: mode === "full",
    ...(options.requestMessageId === undefined ? {} : { requestMessageId: options.requestMessageId }),
    detached: Boolean(options.detach),
    ...(options.input ? { input: options.input } : {}),
    automaticInput: ORDINARY_COMMIT_INPUT_DEFAULT && options.input === undefined,
    onRunCreated: (directory) => console.log(`RUN ${directory}`),
  });
  const cancellationKey = randomBytes(32).toString("hex");
  const privateCancellation = mode === "full" && options.detach && usesPrivateCancellation();
  if (!privateCancellation) console.log(`CANCEL_KEY ${cancellationKey}`);
  if (!options.detach) {
    // The run directory is known before any stage executes, so an interrupted
    // host wait can still inspect or settle this run without rerunning it.
    await finish(runDir, { cancellationKey });
    return;
  }
  // No inherited terminal handles: process lifetime is independent of the turn.
  // STARTED is printed only after the child owns admission and validates state.
  const detached = await startDetachedRun(runDir, process.env, cancellationKey);
  if (mode === "focused" && readJson(join(runDir, "request.json")).input === "commit") {
    console.log("Detached focused launch. See the run summary for the worker's verification status at completion.");
  }
  console.log(`STARTED ${runDir}\npid=${detached.pid} completion=mailbox:${options.notifyTo.trim()} basis=source_id input=${join(runDir, "input.json")}\nEnd your turn; do not poll. Missing terminal results mean running/interrupted, not PASS.`);
  if (privateCancellation) {
    // A provider can deliver RUN only with the final tool result. The host
    // accepts pending custody without making worker readiness wait for it.
    try {
      const { runId } = readJson(join(runDir, "request.json"));
      const available = await requestPrivateCancellation(runId, {
        action: "retain", key: cancellationKey, workerPid: detached.pid,
      });
      console.log(available
        ? "Private stalled cancellation is available to the original owner."
        : "Private stalled cancellation is pending the host's original RUN observation.");
    } catch (error) {
      console.error(`Private stalled cancellation unavailable: ${error.message}`);
    }
  }
}

// Node resolves this module's own path through links (macOS /var is a link
// to /private/var; a Windows junction or 8.3 name also differs), while argv
// keeps the spelling the caller used: compare canonical paths, or a launcher
// started through an alias would exit silently without running.
function invokedDirectly() {
  if (!process.argv[1]) return false;
  try {
    return realpathSync.native(resolve(process.argv[1])) === realpathSync.native(script);
  } catch {
    return false;
  }
}

if (invokedDirectly()) {
  main(process.argv.slice(2)).catch((error) => {
    console.error(`FAIL launcher: ${error.message}`);
    process.exitCode = 1;
  });
}
