// Exercises launcher diagnostics, notification, recovery, atomic persistence, and focused count contracts.
import assert from "node:assert/strict";
import childProcess, { execFile, execFileSync, spawn } from "node:child_process";
import { promisify } from "node:util";
import { createHash } from "node:crypto";
import { createServer } from "node:http";
import { runOwnedCommand } from "./test-process-owner.mjs";
import fs, {
  chmodSync,
  closeSync,
  copyFileSync,
  cpSync,
  existsSync,
  linkSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  openSync,
  readdirSync,
  readFileSync,
  realpathSync,
  rmSync,
  statSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { basename, delimiter, dirname, isAbsolute, join, relative } from "node:path";
import { syncBuiltinESMExports } from "node:module";
import test, { describe } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import {
  categoryRequiredFiles,
  categoryStage,
  createRun,
  diagnostics,
  diskSpacePreflight,
  DISK_SPACE_WARNING_BYTES,
  ensureCargoTargetDirectory,
  executeRun,
  expectedStageEntries,
  FULL_GATE_DISK_FLOOR_BYTES,
  HELPER_TEST_HANG_GUARD_MS,
  helperTestArgs,
  helperTestFiles,
  liveStage,
  liveTestNames,
  missingLiveTests,
  notifyRun,
  RENAME_SHARING_BUDGET_MS,
  RENAME_SHARING_FIRST_BACKOFF_MS,
  RENAME_SHARING_MAX_BACKOFF_MS,
  recoverRun,
  replaceAtomically,
  requiredFiles,
  requiredStages,
  runCommand,
  save,
  startDetachedRun,
  summarize,
} from "./test-launcher.mjs";
import { captureCommitInputStatus, sourceIdsEqual, RUN_RECORD_JSON_BYTES } from "./test-launcher-input.mjs";
import { requestRunCancellation } from "./test-run-cancellation.mjs";
import { isolatedGitEnvironment } from "./git-environment.mjs";
import { cargoConfigTexts, focusedCountSummaryLines, focusedTestCounts, focusedTestThreads } from "./test-counts.mjs";
import { removeFixture, removeFixtureOnPass } from "./test-fixture-cleanup.mjs";
import { testTempDirectory } from "./test-temp-root.mjs";
import { registrationHost, withHostedRegistrationFixture } from "./test-launcher-registration-fixtures.mjs";
import {
  capacity,
  copiedLauncherFiles,
  fixtureEnv,
  GiB,
  isolatedDetachedRepository,
  json,
  launcherScript,
  logPath,
  nativeStatfsSync,
  ownerAliveSource,
  processGone,
  projectRoot,
  repository,
  sourceMetadataRepository,
  stage,
  untilFileExistsSource,
  workerExit,
  writeDiskCapacityFixture,
  writeNodeStandIn,
} from "./test-launcher-test-fixtures.mjs";
import * as launcherSourceMetadata from "./test-launcher.mjs";

// The fixture runner's spawn options, shared with the witness below. Its
// working directory lies outside the fixture directory `base`: node --test
// runs the file in a child that inherits it, and that child starts the
// barrier, so all of them may still be exiting when the passing test's
// after-hook removes `base`. On Windows a live process's working directory
// pins that directory, and the removal would fail with EPERM until every such
// process is gone. Every fixture path is absolute, so nothing depends on it.
const fixtureRunnerOptions = (base, env) => {
  const cwd = projectRoot;
  const fromBase = relative(base, cwd);
  assert.ok(
    fromBase.startsWith("..") || isAbsolute(fromBase),
    `the fixture runner's working directory ${cwd} must lie outside ${base}`,
  );
  return { cwd, env, stdio: ["ignore", "pipe", "pipe"], windowsHide: true };
};

// Serial tests below mock process-global fs.writeFileSync or setTimeout.
// Missing named tests produce a long stage diagnostic. The failing stage
// also changes the Git delta so terminal publication records both conditions.
async function terminalDiagnosticFixture(t, { writeError } = {}) {
  await repository(t, async (root, env) => {
    const workerOutput = "worker stage output\n";
    const failedOutput = "test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n";
    const absent = Array.from({ length: 18 }, (_, index) => `fixture::missing_${index}_${"x".repeat(150)}`);
    const runDir = await createRun({ root, input: "commit", stages: [
      stage("worker", `process.stdout.write(${JSON.stringify(workerOutput)})`),
      { ...stage("focused", [
        "require('node:fs').writeFileSync('tracked.txt', 'changed during failing stage');",
        `process.stdout.write(${JSON.stringify(failedOutput)}); process.exitCode = 7;`,
      ].join("\n")), liveTests: absent },
    ] }, env);
    const request = json(join(runDir, "request.json"));
    const originalWrite = fs.writeFileSync;
    const diagnostics = [];
    const writeMock = t.mock.method(fs, "writeFileSync", (path, data, options) => {
      if (typeof path === "string" && dirname(path) === runDir && basename(path).startsWith("launcher.diagnostic-")) {
        diagnostics.push({ path, data, options });
        if (writeError) throw Object.assign(new Error("diagnostic storage refused"), { code: writeError });
      }
      return originalWrite(path, data, options);
    });
    syncBuiltinESMExports();
    let result;
    try {
      result = await executeRun(runDir, env);
    } finally {
      writeMock.mock.restore();
      syncBuiltinESMExports();
    }
    assert.equal(result.state, "failed");
    assert.equal(result.exitCode, 7, "source drift and diagnostic storage cannot replace the command's exit");
    assert.ok(result.ended);
    assert.equal(result.sourceInputReason, "input-changed");
    assert.equal(result.input.eligible, false);
    assert.equal(result.input.outcome, "input_changed");
    assert.equal(result.sourceIdAfter.commit, request.sourceId.commit);
    assert.equal(result.sourceIdAfter.tree, request.sourceId.tree);
    assert.equal(result.sourceIdAfter.git_delta.dirty, true);
    assert.notEqual(result.sourceIdAfter.git_delta.sha256, request.sourceId.git_delta.sha256);
    assert.match(result.error, /source_id changed during execution; Git delta differs/u);
    assert.deepEqual(result.stages.map(({ state, code }) => ({ state, code })), [
      { state: "passed", code: 0 }, { state: "failed", code: 7 },
    ]);
    assert.deepEqual(result.stages[1].tests, { runner: "cargo-libtest", passed: 1, failed: 1, ignored: 0 });
    assert.equal(readFileSync(logPath(runDir, result.stages[0]), "utf8"), workerOutput);
    assert.equal(readFileSync(logPath(runDir, result.stages[1]), "utf8"), failedOutput);
    const persisted = json(join(runDir, "results.json"));
    assert.equal(persisted.state, "failed");
    assert.equal(persisted.exitCode, 7);
    assert.equal(persisted.ended, result.ended);
    assert.equal(persisted.sourceInputReason, "input-changed");
    assert.equal(persisted.input.eligible, false);
    assert.equal(persisted.input.outcome, "input_changed");
    assert.deepEqual(persisted.sourceIdBefore, request.sourceId);
    assert.deepEqual(persisted.sourceIdAfter, result.sourceIdAfter);
    assert.deepEqual(persisted.stages.map(({ name, state, code }) => ({ name, state, code })), [
      { name: "worker", state: "passed", code: 0 }, { name: "focused", state: "failed", code: 7 },
    ]);
    assert.deepEqual(persisted.stages[1].tests, { runner: "cargo-libtest", passed: 1, failed: 1, ignored: 0 });
    assert.equal(persisted.error, result.error);
    assert.ok(statSync(join(runDir, "results.json")).size <= RUN_RECORD_JSON_BYTES);
    assert.match(await summarize(runDir), /^FAIL .*exit=7/mu);
    assert.equal(diagnostics.length, 1, "the long stage diagnostic reaches diagnostic persistence");
    const diagnostic = diagnostics[0];
    assert.ok(diagnostic.data.length > 2400);
    assert.equal(diagnostic.data, `named live tests did not run: ${absent.join(", ")}\n`);
    const stageError = result.stages[1].error;
    assert.equal(persisted.stages[1].error, stageError);
    assert.ok(stageError.length <= 2400);
    if (writeError) {
      assert.ok(stageError.endsWith(`[full diagnostic unavailable: ${writeError}]`));
      assert.equal(stageError.includes("[full diagnostic in "), false);
      assert.equal(existsSync(diagnostic.path), false);
    } else {
      assert.ok(stageError.endsWith(`[full diagnostic in ${basename(diagnostic.path)}]`));
      assert.deepEqual(diagnostic.options, { flag: "wx", mode: 0o600 });
      assert.equal(readFileSync(diagnostic.path, "utf8"), diagnostic.data);
      assert.notEqual(diagnostic.path, logPath(runDir, result.stages[0]));
    }
  });
}

test("terminal facts survive a failed long-diagnostic write", async (t) => {
  for (const writeError of ["EACCES", "EBUSY", "EISDIR"]) {
    await t.test(writeError, async (t) => terminalDiagnosticFixture(t, { writeError }));
  }
});

test("long launcher diagnostics retain their own file without changing a worker stage log", async (t) => {
  await terminalDiagnosticFixture(t);
});

test("a detached worker that completes correctly after more time has passed is judged by its outcome", async (t) => {
  await isolatedDetachedRepository(t, async (root, env) => {
    // The stage holds the worker until the test releases it; it waits idle,
    // so no CPU load is involved. Mocked time stands in for a slow host: it
    // passes the 10 s that a fixed deadline once allowed a worker, and the
    // worker is still judged by its outcome.
    const release = join(root, ".git", "release-held-stage");
    const runDir = await createRun({
      root,
      stages: [stage("held", untilFileExistsSource(release))],
      notifyTo: "Termal::Codex",
    }, env);
    const detached = await startDetachedRun(runDir, env);
    t.mock.timers.enable({ apis: ["setTimeout"] });
    let outcome;
    try {
      const waiting = workerExit(detached);
      t.mock.timers.tick(10_000);
      writeFileSync(release, "");
      outcome = await waiting;
    } finally {
      t.mock.timers.reset();
      writeFileSync(release, "");
      await workerExit(detached);
    }
    assert.deepEqual(outcome, { code: 0, signal: null });
    assert.equal(json(join(runDir, "results.json")).state, "passed");
  });
});

describe("launcher-recovery-and-counts", { concurrency: 4 }, () => {
test("incomplete runs report UNKNOWN and cannot notify", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const runDir = await createRun({
      root,
      stages: [stage("not-started")],
      notifyTo: "fixture-parent",
    }, registrationFixtureEnv);
    assert.match(await summarize(runDir), /UNKNOWN/u);
    let sent = false;
    await assert.rejects(
      notifyRun(runDir, registrationFixtureEnv, async () => { sent = true; return { code: 0 }; }),
      /terminal/u,
    );
    assert.equal(sent, false);
  });
});

test("execution lock prevents rerunning a terminal run", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const counter = join(root, ".git", "execution-count");
    const runDir = await createRun({ root, stages: [stage(
      "count-once",
      `require('node:fs').appendFileSync(${JSON.stringify(counter)}, 'run\\n')`,
    )] }, registrationFixtureEnv);
    await executeRun(runDir, registrationFixtureEnv);
    const resultBytes = readFileSync(join(runDir, "results.json"), "utf8");
    const requestDigest = createHash("sha256").update(readFileSync(join(runDir, "request.json"))).digest("hex");
    assert.deepEqual(json(join(runDir, "execution.lock")), { pid: process.pid, requestDigest: `sha256:${requestDigest}` });
    await assert.rejects(executeRun(runDir, registrationFixtureEnv), /EEXIST|exist/u);
    assert.equal(readFileSync(counter, "utf8"), "run\n");
    assert.equal(readFileSync(join(runDir, "results.json"), "utf8"), resultBytes);
  });
});

test("failed-run notification carries investigation handoff and retries without rerunning", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const counter = join(root, ".git", "execution-count");
    const runDir = await createRun({
      root,
      stages: [stage("count-once", `require('node:fs').appendFileSync(${JSON.stringify(counter)}, 'run\\n'); console.error('error: diagnose fixture'); process.exitCode = 9`)],
      notifyTo: "fixture-parent",
    }, registrationFixtureEnv);
    await executeRun(runDir, registrationFixtureEnv);
    const resultBytes = readFileSync(join(runDir, "results.json"), "utf8");
    const calls = [];
    const send = async (command, args, options) => {
      assert.equal(json(join(runDir, "results.json")).state, "failed");
      assert.equal(command, process.execPath);
      assert.equal(options.env.TERMAL_SESSION_ID, "fixture-owner");
      calls.push(args);
      return { code: calls.length === 1 ? 7 : 0, signal: null };
    };
    await assert.rejects(notifyRun(runDir, registrationFixtureEnv, send), /tests were NOT rerun/u);
    const message = readFileSync(join(runDir, "notification.message.txt"), "utf8");
    assert.match(message, /^FAIL/u);
    assert.match(message, /INVESTIGATION REQUIRED/u);
    assert.match(message, /passing retry is not a diagnosis or closure/u);
    assert.match(message, /error: diagnose fixture/u);
    await notifyRun(runDir, registrationFixtureEnv, send);
    assert.deepEqual(calls[1], calls[0]);
    const args = calls[0];
    assert.equal(args[args.indexOf("--to") + 1], "fixture-parent");
    assert.equal(args[args.indexOf("--idempotency-key") + 1], `termal-tests:${basename(runDir)}`);
    assert.equal(readFileSync(join(runDir, "notification.message.txt"), "utf8"), message);
    assert.equal(readFileSync(join(runDir, "results.json"), "utf8"), resultBytes);
    assert.equal(readFileSync(counter, "utf8"), "run\n");
  });
});

test("separate notify-only processes publish an intact receipt without rerunning", async (t) => {
  await isolatedDetachedRepository(t, async (root, env, notificationMarker) => {
    const counter = join(root, ".git", "execution-count");
    const runDir = await createRun({
      root,
      stages: [stage(
        "count-once",
        `require('node:fs').appendFileSync(${JSON.stringify(counter)}, 'run\\n')`,
      )],
      notifyTo: "Termal::Codex",
    }, env);
    assert.equal((await executeRun(runDir, env)).state, "passed");
    const expectedMessage = await summarize(runDir);
    const notificationLogs = Array.from(
      { length: 4 },
      (_, index) => join(runDir, `notify-process-${index + 1}.log`),
    );
    const invoke = (log) => runCommand(
      process.execPath,
      [launcherScript, "notify", runDir],
      { cwd: root, env: { ...env, FIXTURE_NOTIFICATION_BARRIER: "4" }, log },
    );
    const outcomes = await Promise.all(notificationLogs.map(invoke));
    assert.deepEqual(
      outcomes,
      notificationLogs.map(() => ({ code: 0, signal: null })),
      notificationLogs.map((log) => readFileSync(log, "utf8").slice(-1200)).join("\n"),
    );
    assert.equal(readFileSync(counter, "utf8"), "run\n");
    const calls = readFileSync(notificationMarker, "utf8")
      .trim()
      .split("\n")
      .map((line) => JSON.parse(line));
    assert.equal(calls.length, 4);
    for (const call of calls) assert.equal(call.body, expectedMessage);
    for (const call of calls.slice(1)) assert.deepEqual(call.args, calls[0].args);
    const args = calls[0].args;
    const messageFile = args[args.indexOf("--message-file") + 1];
    assert.equal(messageFile, join(runDir, "notification.message.txt"));
    assert.equal(
      args[args.indexOf("--idempotency-key") + 1],
      `termal-tests:${basename(runDir)}`,
    );
    assert.equal(json(join(runDir, "notification.json")).code, 0);
    assert.equal(
      readdirSync(runDir).filter((name) => /^notification-receipt-.*\.json$/u.test(name)).length,
      4,
    );
    assert.equal(readFileSync(messageFile, "utf8"), expectedMessage);
  });
});

test("invalid notification prerequisites fail before a run is created", async (t) => {
  await isolatedDetachedRepository(t, async (root, env) => {
    const runRoot = join(root, ".git", "review-runs");
    for (const [notifyTo, changedEnv, expected] of [
      ["   ", env, /target.*nonempty/iu],
      ["--pretend-option", env, /look like an option/iu],
      ["fixture-owner", env, /self-send/iu],
      ["Termal::Codex", { ...env, TERMAL_SESSION_ID: " " }, /TERMAL_SESSION_ID|sender/iu],
      ["Termal::Codex", { ...env, TERMAL_CLI: "relative-cli" }, /absolute executable/iu],
    ]) {
      await assert.rejects(
        createRun({ root, stages: [stage("unused")], notifyTo }, changedEnv),
        expected,
      );
      assert.equal(existsSync(runRoot), false);
    }
  });
});

test("changed notification sender is rejected without resending", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const runDir = await createRun({
      root,
      stages: [stage("clean")],
      notifyTo: "fixture-parent",
    }, registrationFixtureEnv);
    await executeRun(runDir, registrationFixtureEnv);
    let sent = false;
    const send = async () => { sent = true; return { code: 0 }; };
    await assert.rejects(
      notifyRun(runDir, { ...registrationFixtureEnv, TERMAL_SESSION_ID: "different-owner" }, send),
      /session|sender|owner/iu,
    );
    assert.equal(sent, false);
  });
});

test("detached worker reaches readiness, runs once, and sends one notification", async (t) => {
  await isolatedDetachedRepository(t, async (root, env, notificationMarker) => {
    const counter = join(root, ".git", "execution-count");
    const runDir = await createRun({
      root,
      stages: [stage(
        "count-once",
        `require('node:fs').appendFileSync(${JSON.stringify(counter)}, 'run\\n')`,
      )],
      notifyTo: "  Termal::Codex  ",
    }, env);
    assert.equal(json(join(runDir, "request.json")).notifyTo, "Termal::Codex");
    const detached = await startDetachedRun(runDir, env);
    assert.ok(Number.isInteger(detached.pid));
    assert.deepEqual(await workerExit(detached), {
      code: 0,
      signal: null,
    });
    assert.equal(json(join(runDir, "results.json")).state, "passed");
    assert.equal(readFileSync(counter, "utf8"), "run\n");
    const notifications = readFileSync(notificationMarker, "utf8").trim().split("\n");
    assert.equal(notifications.length, 1);
    const { args, body } = JSON.parse(notifications[0]);
    assert.equal(args[args.indexOf("--to") + 1], "Termal::Codex");
    assert.equal(args[args.indexOf("--idempotency-key") + 1], `termal-tests:${basename(runDir)}`);
    assert.equal(body, await summarize(runDir));
  });
});

test("a failed or hung test keeps its fixture directory and names it; a passing test removes it", async (t) => {
  const base = mkdtempSync(join(testTempDirectory(), "launcher-keep-"));
  removeFixtureOnPass(t, base);
  const cleanup = new URL("./test-fixture-cleanup.mjs", import.meta.url).href;
  const fixture = join(base, "fixture.test.mjs");
  const directory = (name) => join(base, name);
  // A barrier that is never released, held by the hung test: a fixture
  // process like the launcher tests' own, whose owner is the test process
  // that started it (its first argument).
  const barrier = join(base, "barrier.cjs");
  writeFileSync(barrier, untilFileExistsSource(directory("never-released"), "Number(process.argv[2])"));
  const barrierPid = directory("barrier.pid");
  writeFileSync(fixture, [
    'import { spawn } from "node:child_process";',
    'import { mkdirSync, writeFileSync } from "node:fs";',
    'import test from "node:test";',
    `import { removeFixtureOnPass } from ${JSON.stringify(cleanup)};`,
    "const fixtureWith = (t, path) => {",
    "  mkdirSync(path);",
    "  writeFileSync(`${path}/worker.log`, 'worker output\\n');",
    "  removeFixtureOnPass(t, path);",
    "};",
    // Both are synchronous, so they settle before the command-line bound
    // below can fire, however slow the host.
    `test("passes", (t) => { fixtureWith(t, ${JSON.stringify(directory("passed"))}); });`,
    `test("fails", (t) => { fixtureWith(t, ${JSON.stringify(directory("failed"))}); throw new Error("fixture failure"); });`,
    // It awaits a child that waits forever on its barrier, as a hung launcher
    // test awaits its worker: the child's handle keeps this process alive, so
    // only the runner's timeout stops the test, and only --test-force-exit
    // then ends this process, which in turn ends the child.
    `test("hangs", async (t) => {`,
    `  fixtureWith(t, ${JSON.stringify(directory("hung"))});`,
    `  const child = spawn(process.execPath, [${JSON.stringify(barrier)}, String(process.pid)], { stdio: "ignore", windowsHide: true });`,
    `  writeFileSync(${JSON.stringify(barrierPid)}, String(child.pid));`,
    "  await new Promise((resolveExit) => child.once('exit', resolveExit));",
    "});",
  ].join("\n"));
  const env = { ...fixtureEnv };
  delete env.NODE_TEST_CONTEXT;
  // The guard's own shape, as the stage and CI pass it, with a short bound:
  // the per-test timeout must stop the hung test with its after-hooks run
  // (not a bound on the whole file, which starts earlier), and force-exit
  // must then end the runner although the hung child is still referenced.
  // spec output keeps Windows paths unescaped whether or not stdout is a TTY.
  const shape = helperTestArgs.filter((arg) => !helperTestFiles.includes(arg) && !arg.startsWith("--test-timeout="));
  assert.deepEqual(shape, ["--test", "--test-force-exit"]);
  const child = spawn(
    process.execPath,
    [...shape, "--test-reporter=spec", "--test-timeout=500", fixture],
    fixtureRunnerOptions(base, env),
  );
  let output = "";
  child.stdout.on("data", (chunk) => { output += chunk; });
  child.stderr.on("data", (chunk) => { output += chunk; });
  const code = await new Promise((resolveExit) => child.once("close", resolveExit));
  assert.equal(code, 1, output);
  assert.equal(existsSync(directory("passed")), false, output);
  for (const [verdict, test] of [["failed", "fails"], ["hung", "hangs"]]) {
    assert.equal(readFileSync(join(directory(verdict), "worker.log"), "utf8"), "worker output\n", output);
    assert.ok(
      output.includes(`${verdict}: ${test}; fixture kept at ${directory(verdict)}`),
      output,
    );
  }
  // The hung test's own child ends once its owner is gone, without a
  // release: nothing is left running. This waits on that event, not a clock.
  const orphan = Number(readFileSync(barrierPid, "utf8"));
  while (!processGone(orphan)) await new Promise((resolveTick) => setTimeout(resolveTick, 10));
});

test("a live process started with the fixture runner's options leaves the fixture directory removable", async () => {
  // The fixture runner's own children (node --test's file subprocess, the
  // barrier it starts) inherit its working directory and may still be exiting
  // when the passing test's after-hook removes the fixture directory. This
  // holds such a process alive on purpose, deterministically, and removes the
  // directory under it: nothing waits on a clock or on load.
  const base = mkdtempSync(join(testTempDirectory(), "launcher-runner-cwd-"));
  // The runner's own environment: without the parent runner's test context,
  // a node child would act as a test-runner child instead of running its code.
  const env = { ...fixtureEnv };
  delete env.NODE_TEST_CONTEXT;
  const options = fixtureRunnerOptions(base, env);
  // Holds a live process in `cwd` while `check` runs. The process reports it
  // is running with a synchronous write, then waits on a release that never
  // comes, and ends by itself once this test process is gone, so an
  // interrupted test leaves nothing running. Ordinary cleanup kills it, and
  // only a process that actually started is waited on.
  const heldSource = [
    "const fs = require('node:fs');",
    ...ownerAliveSource(),
    "fs.writeSync(1, 'ready\\n');",
    `while (!fs.existsSync(${JSON.stringify(join(base, "never-released"))})) {`,
    "  if (!ownerAlive()) process.exit(4);",
    "  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 10);",
    "}",
  ].join("\n");
  const holdWhile = async (cwd, check) => {
    const held = spawn(process.execPath, ["-e", heldSource], { ...options, cwd });
    const closed = new Promise((resolveClose) => held.once("close", resolveClose));
    let started = false;
    try {
      await new Promise((resolveReady, rejectReady) => {
        let output = "";
        held.once("spawn", () => { started = true; });
        held.once("error", rejectReady);
        held.once("exit", (code, signal) => rejectReady(new Error(`held process ended before ready: ${code ?? signal}`)));
        held.stdout.on("data", (chunk) => {
          output += chunk;
          if (output.includes("ready\n")) resolveReady();
        });
      });
      check();
      // The removal above ran while the process was alive, not after it ended.
      assert.equal(held.exitCode, null, "the held process must outlive the removal");
    } finally {
      if (started) {
        held.kill();
        await closed;
      }
    }
  };
  try {
    if (process.platform === "win32") {
      // The control: a live process whose working directory is the fixture
      // directory pins it, so this witness can tell a runner that keeps its
      // children out of `base` from one that does not.
      await holdWhile(base, () => assert.throws(
        () => rmSync(base, { recursive: true, force: true }),
        { code: /^(?:EPERM|EBUSY)$/u },
      ));
    }
    await holdWhile(options.cwd, () => {
      rmSync(base, { recursive: true, force: true });
      assert.equal(existsSync(base), false);
    });
  } finally {
    rmSync(base, { recursive: true, force: true });
  }
});

test("a run records whether it is detached and which process created it", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const foreground = json(join(await createRun({ root, stages: [stage("clean")] }, registrationFixtureEnv), "request.json"));
    assert.equal(foreground.detached, false);
    assert.equal(foreground.creatorPid, process.pid);
    const runDir = await createRun({ root, stages: [stage("clean")], detached: true }, registrationFixtureEnv);
    const detached = json(join(runDir, "request.json"));
    assert.equal(detached.detached, true);
    assert.equal(detached.creatorPid, process.pid);
    // The fields are metadata for TermAl's index; the worker ignores them.
    assert.equal((await executeRun(runDir, registrationFixtureEnv)).state, "passed");
  });
});

test("detached lock contention closes before readiness without changing results", async (t) => {
  await isolatedDetachedRepository(t, async (root, env, notificationMarker) => {
    const counter = join(root, ".git", "execution-count");
    const runDir = await createRun({
      root,
      stages: [stage(
        "must-not-run",
        `require('node:fs').appendFileSync(${JSON.stringify(counter)}, 'run\\n')`,
      )],
      notifyTo: "Termal::Codex",
    }, env);
    const resultBytes = readFileSync(join(runDir, "results.json"), "utf8");
    writeFileSync(join(runDir, "execution.lock"), "owned\n");
    await assert.rejects(startDetachedRun(runDir, env), /closed before readiness.*exist/isu);
    assert.equal(readFileSync(join(runDir, "results.json"), "utf8"), resultBytes);
    assert.equal(existsSync(counter), false);
    assert.equal(existsSync(notificationMarker), false);
  });
});

test("detached corrupt request fails visibly without inventing a notification route", async (t) => {
  await isolatedDetachedRepository(t, async (root, env, notificationMarker) => {
    const runDir = await createRun({
      root,
      stages: [stage("must-not-run")],
      notifyTo: "Termal::Codex",
    }, env);
    const request = json(join(runDir, "request.json"));
    request.runId = "forged-run-id";
    writeFileSync(join(runDir, "request.json"), `${JSON.stringify(request, null, 2)}\n`);
    await assert.rejects(startDetachedRun(runDir, env), /closed before readiness/iu);
    const result = json(join(runDir, "results.json"));
    assert.equal(result.state, "failed");
    assert.match(result.error, /startup failed before readiness/iu);
    assert.equal(result.notificationEligible, false);
    assert.equal(existsSync(notificationMarker), false);
  });
});

test("detached corrupt results persist failure and notify before closing unready", async (t) => {
  await isolatedDetachedRepository(t, async (root, env, notificationMarker) => {
    const runDir = await createRun({
      root,
      stages: [stage("must-not-run")],
      notifyTo: "Termal::Codex",
    }, env);
    writeFileSync(join(runDir, "results.json"), "{not-json\n");
    await assert.rejects(startDetachedRun(runDir, env), /closed before readiness/iu);
    const result = json(join(runDir, "results.json"));
    assert.equal(result.state, "failed");
    assert.match(result.error, /startup failed before readiness/iu);
    assert.equal(result.notificationEligible, true);
    assert.equal(result.stages[0].state, "unrun");
    assert.equal(readFileSync(notificationMarker, "utf8").trim().split("\n").length, 1);
  });
});

test("legacy live request executes with its historical expectedSha256 field", async (t) => {
  await repository(t, async (root, env) => {
    const runDir = await createRun({
      root,
      stages: [stage("live-updated")],
      liveEngram: { path: process.execPath, expectedSha256: "a".repeat(64) },
    }, env);
    const result = await executeRun(runDir, env);
    assert.equal(result.state, "passed");
    assert.equal(result.stages[0].state, "passed");
  });
});

test("an admitted worker that cannot save its terminal result sends one UNKNOWN notice under its own key", async (t) => {
  await isolatedDetachedRepository(t, async (root, env, notificationMarker) => {
    // The stage turns results.json into a directory, so every later save fails.
    // The worker saves results.json again once the stage's command has started,
    // with the command's pid, and after that only when its progress watcher
    // records a change. A save that lands between the stage's removal and its
    // mkdir puts the file back, and the mkdir fails with EEXIST. The stage then
    // does the two steps again. It makes at most sixteen attempts: each one
    // after the first follows one more save by the worker, and a stage's start
    // has far fewer. Any other error, or EEXIST on the last attempt, fails the
    // stage with that error.
    const runDir = await createRun({
      root,
      stages: [stage("break-results", [
        "const fs = require('node:fs');",
        "const path = require('node:path');",
        "const base = path.join('.git', 'review-runs');",
        "const [run] = fs.readdirSync(base);",
        "const results = path.join(base, run, 'results.json');",
        "for (let left = 16; ; left -= 1) {",
        "  fs.rmSync(results);",
        "  try { fs.mkdirSync(results); break; }",
        "  catch (error) { if (error.code !== 'EEXIST' || left === 1) throw error; }",
        "}",
      ].join(" "))],
      notifyTo: "Termal::Codex",
    }, env);
    const detached = await startDetachedRun(runDir, env);
    assert.deepEqual(await workerExit(detached), {
      code: 1,
      signal: null,
    });
    const calls = readFileSync(notificationMarker, "utf8")
      .trim()
      .split("\n")
      .map((line) => JSON.parse(line));
    assert.equal(calls.length, 1);
    const { args, body } = calls[0];
    assert.equal(args[args.indexOf("--to") + 1], "Termal::Codex");
    assert.equal(
      args[args.indexOf("--idempotency-key") + 1],
      `termal-tests:${basename(runDir)}:runner-error`,
    );
    assert.match(body, /^UNKNOWN /u);
    assert.match(body, /Nothing here is a PASS/u);
    assert.match(body, /recover/u);
    assert.match(body, /recover fails the same way and the run stays UNKNOWN/u);
    assert.equal(existsSync(join(runDir, "notification.json")), false);
  });
});

const plainBeforeStart = (root, env, options = {}) => createRun({
  root, detached: true, input: "plain", notifyTo: "fixture-parent", stages: [stage("focused")], ...options,
}, env);

test("recover requires group cleanup after POSIX spawn before the owner reports", {
  skip: process.platform === "win32",
}, async (t) => {
  await repository(t, async (root, env) => {
    const host = { ...env, FIXTURE_PROBE: process.execPath };
    for (const probe of [true, false]) {
      const runDir = await plainBeforeStart(root, host, probe ? { requiredBinaryEnv: ["FIXTURE_PROBE"] } : {});
      const resultPath = join(runDir, "results.json");
      let atSpawn, owner;
      const result = await executeRun(runDir, host, {
        cancellationController: new AbortController(), cancellationKey: "c".repeat(64),
        ownedCommand: (command, args, settings) => runOwnedCommand(command, args, settings, {
          spawnOwner(_program, [, request]) {
            owner = json(request);
            atSpawn = json(resultPath);
            throw new Error("stop before onOwner");
          },
        }),
      });
      assert.ok(atSpawn, result.error);
      const entry = probe ? atSpawn.preflight[0] : atSpawn.stages[0];
      assert.equal(entry.state, "running");
      assert.equal(entry.processOwner, undefined);
      assert.equal(entry.log, owner.log);
      // Simulate death at this boundary, before the launcher's catch.
      save(resultPath, atSpawn);
      const calls = [];
      const options = { send: recordingSend(calls), isAlive: () => false };
      const refuse = async () => {
        await assert.rejects(recoverRun(runDir, host, options), /UNKNOWN: (preflight-FIXTURE_PROBE|focused) cleanup/u);
        assert.deepEqual(json(resultPath), atSpawn);
        assert.equal(calls.length, 0);
      };
      await refuse();
      if (probe) {
        // Earlier workers left only an owner request before onOwner.
        atSpawn.preflight = [];
        save(resultPath, atSpawn);
        await refuse();
      }
      const cleanup = { state: "reaped", trigger: "launcher-exit", pids: [723], ownership: "posix-process-group" };
      const proof = { code: 1, signal: null, nonce: owner.nonce, pid: 723, interrupted: true, cleanup };
      for (const bad of [{ nonce: "other" }, { pid: 724 }, { cleanup: { ...cleanup, state: "unresolved" } }]) {
        save(owner.ledger, { ...proof, ...bad });
        await refuse();
      }
      if (!probe) {
        // An owner can also have reported its PID before the interruption.
        // Check the known owner independently of the child process group.
        entry.processOwner = { pid: 725, nonce: owner.nonce, ledger: owner.ledger };
        save(resultPath, atSpawn);
        await assert.rejects(recoverRun(runDir, host, { ...options, isAlive: (pid) => pid === 725 }),
          /process owner pid 725.*disjoint worktree/u);
        save(owner.ledger, { ...proof, pid: null, cleanup: { ...cleanup, pids: [], trigger: "command-exit" } });
        await refuse();
      }
      save(owner.ledger, proof);
      await recoverRun(runDir, host, options);
      const recovered = json(resultPath);
      const settled = probe ? recovered.preflight[0] : recovered.stages[0];
      assert.equal(recovered.interrupted, true);
      assert.equal(settled.interrupted, true);
      assert.deepEqual(settled.cleanup, cleanup);
      assert.equal(calls.length, 1);
    }
  });
});

test("recover excludes a late detached plain worker before settling without a pid", async (t) => {
  await repository(t, async (root, env) => {
    const runDir = await plainBeforeStart(root, env);
    const request = json(join(runDir, "request.json"));
    assert.equal(request.registration.state, "registered");
    assert.equal(request.creatorPid, process.pid);
    const result = json(join(runDir, "results.json"));
    assert.equal(result.inputSelection.kind, "plain");
    assert.equal(result.pid, undefined);
    assert.equal(result.state, "running");
    const calls = [];
    const options = { send: recordingSend(calls), isAlive: () => false };
    assert.deepEqual(await recoverRun(runDir, env, options), { settled: true, notification: "sent" });
    const terminal = json(join(runDir, "results.json"));
    assert.equal(terminal.state, "failed");
    assert.equal(terminal.exitCode, 1);
    assert.equal(terminal.interrupted, true);
    assert.ok(terminal.ended);
    assert.equal(terminal.pid, undefined);
    assert.deepEqual(terminal.stages, [{ name: "focused", state: "unrun" }]);
    assert.match(terminal.error, /before admission/u);
    await assert.rejects(executeRun(runDir, env), { code: "EEXIST" });
    assert.deepEqual(await recoverRun(runDir, env, options), { settled: false, notification: "already delivered" });
    assert.equal(calls.length, 1);
  });
});

test("recover can exclude admission after ACK before the plain source measurement", async (t) => {
  await repository(t, async (root, env) => {
    let directory, before;
    const runDir = await plainBeforeStart(root, env, {
      onRunCreated: (dir) => { directory = dir; },
      commitInputStatus: () => {
        before = json(join(directory, "results.json"));
        throw new Error("stop fixture before measurement");
      },
    });
    // Reproduce creator exit at the captured boundary, before its error handler.
    assert.equal(json(join(runDir, "request.json")).sourceId, undefined);
    assert.equal(existsSync(join(runDir, "input.json")), false);
    save(join(runDir, "results.json"), before);
    const calls = [];
    const options = { send: recordingSend(calls), isAlive: () => false };
    assert.equal((await recoverRun(runDir, env, options)).settled, true);
    assert.equal(json(join(runDir, "results.json")).interrupted, true);
    assert.equal(calls.length, 1);
  });
});

test("recover requires the original plain owner, dead creator and pristine records", async (t) => {
  await repository(t, async (root, env) => {
    const runDir = await plainBeforeStart(root, env);
    const requestPath = join(runDir, "request.json");
    const resultPath = join(runDir, "results.json");
    const request = json(requestPath);
    const initial = json(resultPath);
    const calls = [];
    const options = { send: recordingSend(calls), isAlive: () => false };
    await assert.rejects(recoverRun(runDir, env, { send: options.send }), /creator may still/u);
    await assert.rejects(recoverRun(runDir, { ...env, TERMAL_SESSION_ID: "other" }, options), /original inherited/u);
    for (const patch of [{ registration: { state: "pending" } }, { registration: { state: "untracked" } },
      { registration: undefined }, { scope: { kind: "category" } }, { input: "commit" },
      { typedLaunchStamp: {} }, { requestMessageId: "selected" }, { liveEngram: {} }]) {
      save(requestPath, { ...request, ...patch });
      await assert.rejects(recoverRun(runDir, env, options), /no process ever took ownership/u);
    }
    save(requestPath, request);
    for (const patch of [{ heartbeat: "started" }, { cancellationKeyDigest: "recorded" },
      { preflight: [{ state: "running" }] }, { stages: [{ name: "focused", state: "unrun", attempts: [] }] },
      { stages: [{ name: "focused", state: "running", processOwner: { pid: process.pid } }] }]) {
      save(resultPath, { ...initial, ...patch });
      await assert.rejects(recoverRun(runDir, env, options), /pristine/u);
      assert.deepEqual(json(resultPath), { ...initial, ...patch });
    }
    assert.equal(existsSync(join(runDir, "execution.lock")), false);
    assert.equal(existsSync(join(runDir, "recovery.lock")), false);
    assert.equal(calls.length, 0);
  });
});

test("recover never takes over an empty execution lock, including after a failed save", async (t) => {
  await repository(t, async (root, env) => {
    const calls = [];
    const options = { send: recordingSend(calls), isAlive: () => false };
    for (const workerFirst of [true, false]) {
      const runDir = await plainBeforeStart(root, env);
      const resultPath = join(runDir, "results.json");
      const before = readFileSync(resultPath);
      const lock = join(runDir, "execution.lock");
      if (workerFirst) closeSync(openSync(lock, "wx"));
      else {
        await assert.rejects(recoverRun(runDir, env, {
          ...options, saveResult() { throw new Error("failed write"); },
        }), /UNKNOWN.*failed write/u);
      }
      const original = statSync(lock);
      await assert.rejects(recoverRun(runDir, env, options), /execution\.lock already exists/u);
      assert.equal(statSync(lock).ino, original.ino);
      assert.equal(statSync(lock).size, 0);
      assert.deepEqual(readFileSync(resultPath), before);
      assert.equal(existsSync(join(runDir, "recovery.lock")), false);
    }
    assert.equal(calls.length, 0);
  });
});

test("recover rechecks durable registration and preserves changes during confirmation", async (t) => {
  await repository(t, async (root, env) => {
    let transform;
    await registrationHost(async ({ url }) => {
      const host = { ...env, TERMAL_BASE_URL: url };
      const calls = [];
      const options = { isAlive: () => false, send: recordingSend(calls) };
      for (const fault of ["registration", "request", "result", "terminal"]) {
        transform = undefined;
        const runDir = await plainBeforeStart(root, host);
        const resultPath = join(runDir, "results.json");
        const requestPath = join(runDir, "request.json");
        let expected = json(resultPath);
        transform = (run) => {
          if (!existsSync(join(runDir, "execution.lock"))) return run;
          if (fault === "registration") return { ...run, trackingDurability: "unconfirmed" };
          if (fault === "request") save(requestPath, { ...json(requestPath), creatorPid: 1 });
          else {
            expected = fault === "terminal"
              ? { ...expected, state: "failed", exitCode: 1, ended: expected.started, error: "already settled" }
              : { ...expected, heartbeat: "changed" };
            save(resultPath, expected);
          }
          return run;
        };
        if (fault === "terminal") {
          assert.equal((await recoverRun(runDir, host, options)).settled, false);
          assert.equal(calls.length, 1);
        } else {
          await assert.rejects(recoverRun(runDir, host, options), /UNKNOWN/u);
          assert.equal(calls.length, 0);
        }
        assert.deepEqual(json(resultPath), expected);
        assert.equal(existsSync(join(runDir, "execution.lock")), true);
        assert.equal(existsSync(join(runDir, "recovery.lock")), false);
      }
    }, { autoAcknowledge: true, queryTransform: (run) => transform ? transform(run) : run });
  });
});

test("recover refuses a live worker and a run no worker ever owned", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const runDir = await createRun({
      root,
      stages: [stage("unrun")],
      notifyTo: "fixture-parent",
    }, registrationFixtureEnv);
    let sent = false;
    const send = async () => { sent = true; return { code: 0, signal: null }; };
    await assert.rejects(recoverRun(runDir, registrationFixtureEnv, { send }), /no process ever took ownership/u);
    const resultPath = join(runDir, "results.json");
    const result = json(resultPath);
    result.pid = process.pid;
    writeFileSync(resultPath, `${JSON.stringify(result, null, 2)}\n`);
    const bytes = readFileSync(resultPath, "utf8");
    await assert.rejects(
      recoverRun(runDir, registrationFixtureEnv, { send }),
      new RegExp(`worker pid ${process.pid} may still be running`, "u"),
    );
    assert.equal(readFileSync(resultPath, "utf8"), bytes);
    assert.equal(existsSync(join(runDir, "recovery.lock")), false);
    assert.equal(sent, false);
  });
});

test("recover settles a dead worker's run as interrupted, and only the owner notifies, once", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const runDir = await createRun({
      root,
      stages: [stage("done"), stage("interrupted"), stage("never-started")],
      notifyTo: "fixture-parent",
    }, registrationFixtureEnv);
    const resultPath = join(runDir, "results.json");
    const running = json(resultPath);
    running.pid = 4242;
    Object.assign(running.stages[0], { state: "passed", code: 0 });
    running.stages[1].state = "running";
    const ledger = join(runDir, "preflight-rustup.log.owner-result.json");
    const cleanup = { state: "reaped", trigger: "launcher-exit", pids: [] };
    const nonce = "fixture-rustup-owner";
    running.toolchainProbes = [{ name: "rustup", state: "running",
      processOwner: { pid: 4243, bootstrapPid: 4244, ledger, nonce } }];
    writeFileSync(resultPath, `${JSON.stringify(running, null, 2)}\n`);
    const calls = [];
    const send = async (command, args) => {
      calls.push(args);
      return { code: 0, signal: null };
    };
    const gone = () => false;
    const runningBytes = readFileSync(resultPath, "utf8");
    for (const activeOwner of [4243, 4244]) {
      await assert.rejects(
        recoverRun(runDir, registrationFixtureEnv, { send, isAlive: (pid) => pid === activeOwner }),
        new RegExp(`process owner pid ${activeOwner} may still be cleaning up`, "u"),
      );
      assert.equal(readFileSync(resultPath, "utf8"), runningBytes);
      assert.equal(existsSync(join(runDir, "recovery.lock")), false);
      assert.equal(calls.length, 0);
    }
    writeFileSync(ledger, JSON.stringify({ nonce, cleanup }));

    // The waiting coordinator may settle the run but cannot speak for its owner.
    const coordinator = { ...registrationFixtureEnv, TERMAL_SESSION_ID: "fixture-parent" };
    assert.deepEqual(await recoverRun(runDir, coordinator, { send, isAlive: gone }), {
      settled: true,
      notification: "not sent: only the session that owns the run may send its completion",
    });
    const settled = json(resultPath);
    assert.equal(settled.state, "failed");
    assert.equal(settled.exitCode, 1);
    assert.equal(settled.interrupted, true);
    assert.match(settled.error, /worker 4242 exited without saving a terminal result/u);
    assert.deepEqual(settled.stages.map(({ state }) => state), ["passed", "failed", "unrun"]);
    assert.match(settled.stages[1].error, /outcome is unknown/u);
    assert.equal(settled.toolchainProbes[0].state, "failed");
    assert.equal(settled.toolchainProbes[0].interrupted, true);
    assert.deepEqual(settled.toolchainProbes[0].cleanup, cleanup);
    assert.equal(settled.failureInvestigation.status, "required");
    assert.match(await summarize(runDir), /^FAIL /u);
    assert.equal(calls.length, 0);

    assert.deepEqual(await recoverRun(runDir, registrationFixtureEnv, { send, isAlive: gone }), {
      settled: false,
      notification: "sent",
    });
    assert.equal(calls.length, 1);
    assert.equal(
      calls[0][calls[0].indexOf("--idempotency-key") + 1],
      `termal-tests:${basename(runDir)}`,
    );
    assert.match(readFileSync(join(runDir, "notification.message.txt"), "utf8"), /interrupted/u);

    const bytes = readFileSync(resultPath, "utf8");
    assert.deepEqual(await recoverRun(runDir, registrationFixtureEnv, { send, isAlive: gone }), {
      settled: false,
      notification: "already delivered",
    });
    assert.equal(calls.length, 1);
    assert.equal(readFileSync(resultPath, "utf8"), bytes);
  });
});

test("helper scripts run when started through a linked directory", async (t) => {
  // macOS reaches its temp directory through /var -> /private/var, and a
  // Windows junction is the same kind of alias. Node resolves a module's own
  // URL through links while argv keeps the caller's spelling, so an entry
  // guard comparing them lexically makes the script exit silently.
  // The link targets a private copy of the scripts, so no cleanup can reach
  // the checkout through it.
  const base = mkdtempSync(join(testTempDirectory(), "launcher-link-"));
  removeFixtureOnPass(t, base);
  const real = join(base, "real");
  mkdirSync(join(real, "scripts"), { recursive: true });
  for (const name of copiedLauncherFiles) {
    copyFileSync(join(projectRoot, "scripts", name), join(real, "scripts", name));
  }
  const linked = join(base, "linked");
  symlinkSync(real, linked, "junction");
  const run = (name, args = [], cwd = base) => new Promise((resolveRun) => {
    const child = spawn(process.execPath, [join(linked, "scripts", name), ...args], {
      cwd, env: fixtureEnv, stdio: ["ignore", "pipe", "pipe"], windowsHide: true,
    });
    let output = "";
    child.stdout.on("data", (chunk) => { output += chunk; });
    child.stderr.on("data", (chunk) => { output += chunk; });
    child.once("close", (code) => resolveRun({ code, output }));
  });
  const launcher = await run("test-launcher.mjs");
  assert.match(launcher.output, /FAIL launcher: usage:/u, launcher.output);
  assert.equal(launcher.code, 1);
  const tempRoot = await run("test-temp-root.mjs");
  assert.match(tempRoot.output, /Usage: node scripts\/test-temp-root\.mjs/u, tempRoot.output);
  assert.equal(tempRoot.code, 2);
});

test("a foreground run prints its run receipt before any stage completes", async (t) => {
  await repository(t, async (root, env) => {
    // The launcher roots its runs at its own repository, so run a copy of it
    // from inside the fixture.
    const scripts = join(root, "scripts");
    mkdirSync(scripts);
    for (const name of copiedLauncherFiles) {
      copyFileSync(join(projectRoot, "scripts", name), join(scripts, name));
    }
    const gate = mkdtempSync(join(testTempDirectory(), "launcher-receipt-"));
    removeFixtureOnPass(t, gate);
    const release = join(gate, "release");
    const child = spawn(process.execPath, [
      join(scripts, "test-launcher.mjs"),
      "focused",
      "--",
      process.execPath,
      "-e",
      untilFileExistsSource(release),
    ], { cwd: root, env, stdio: ["ignore", "pipe", "pipe"], windowsHide: true });
    let stdout = "";
    let stderr = "";
    child.stderr.on("data", (chunk) => { stderr += chunk; });
    const exited = new Promise((resolveExit) => child.once("close", (code) => resolveExit(code)));
    try {
      const receipt = await new Promise((resolveReceipt, rejectReceipt) => {
        child.stdout.on("data", (chunk) => {
          stdout += chunk;
          if (stdout.includes("\n")) resolveReceipt(stdout.split("\n")[0].trim());
        });
        child.once("close", () => {
          rejectReceipt(new Error(`launcher exited before a receipt: ${stdout}${stderr}`));
        });
      });
      const match = /^RUN (.+)$/u.exec(receipt);
      assert.ok(match, receipt);
      const runDir = match[1];
      // The stage cannot finish before `release` exists, so no verdict may
      // have been printed yet. results.json is not read here, so the test
      // cannot race the launcher's own replacement of it.
      assert.doesNotMatch(stdout, /^(?:PASS|FAIL) /mu, stdout);
      // RUN follows the initial atomic request write. These identity fields
      // already exist; registration and admitted sourceId are added later.
      const request = json(join(runDir, "request.json"));
      assert.equal(request.detached, false);
      assert.equal(request.creatorPid, child.pid, "the foreground launcher runs its own stages");
      writeFileSync(release, "go\n");
      assert.equal(await exited, 0, `${stdout}${stderr}`);
      assert.match(stdout, new RegExp(`^RUN .+\\r?\\n(?:.*\\r?\\n)*PASS ${basename(runDir)} exit=0`, "u"));
    } finally {
      // Never leave the launcher running in the fixture directory, which the
      // fixture removes next: release its stage and wait for it to end.
      if (!existsSync(release)) writeFileSync(release, "go\n");
      await exited;
    }
  });
});

// Rewrites a run's results.json in place, as a fixture for recovery states.
function rewriteResult(runDir, change) {
  const path = join(runDir, "results.json");
  const result = json(path);
  change(result);
  writeFileSync(path, `${JSON.stringify(result, null, 2)}\n`);
  return result;
}

const recordingSend = (calls) => async (command, args) => {
  calls.push(args);
  return { code: 0, signal: null };
};

test("recover preserves the first FULL failure when the worker exits during Vitest", async (t) => {
  await repository(t, async (root, env) => {
    const runDir = await createRun({
      root, input: "commit", full: true, stages: [stage("rust-tests"), stage("vitest")],
    }, env);
    rewriteResult(runDir, (running) => {
      running.pid = 4242;
      Object.assign(running.stages[0], { state: "failed", code: 101 });
      running.stages[1].state = "running";
    });
    await recoverRun(runDir, env, { isAlive: () => false });
    const result = json(join(runDir, "results.json"));
    assert.equal(result.state, "failed");
    assert.equal(result.exitCode, 101);
    assert.equal(result.input.eligible, false);
    assert.equal(result.interrupted, true);
    assert.equal(result.stages[0].code, 101);
    assert.equal(result.stages[1].interrupted, true);
  });
});

test("recover keeps a terminal result the worker saved after recovery first read the run", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const runDir = await createRun({
      root,
      stages: [stage("finishing")],
      notifyTo: "fixture-parent",
    }, registrationFixtureEnv);
    const running = rewriteResult(runDir, (result) => {
      result.pid = 4242;
      result.stages[0].state = "running";
    });
    const calls = [];
    // The worker saves its terminal result between recovery's first read and
    // its liveness check, then exits.
    const finishesThenExits = () => {
      writeFileSync(join(runDir, "results.json"), `${JSON.stringify({
        ...running,
        state: "passed",
        exitCode: 0,
        ended: new Date().toISOString(),
        stages: [{ ...running.stages[0], state: "passed", code: 0 }],
      }, null, 2)}\n`);
      return false;
    };
    assert.deepEqual(
      await recoverRun(runDir, registrationFixtureEnv, { send: recordingSend(calls), isAlive: finishesThenExits }),
      { settled: false, notification: "sent" },
    );
    const kept = json(join(runDir, "results.json"));
    assert.equal(kept.state, "passed");
    assert.equal(kept.interrupted, undefined);
    assert.equal(calls.length, 1);
    assert.match(readFileSync(join(runDir, "notification.message.txt"), "utf8"), /^PASS /u);
    assert.equal(existsSync(join(runDir, "recovery.lock")), false);
  });
});

test("a recovery whose settlement write fails releases its lock and can be retried", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const runDir = await createRun({
      root,
      stages: [stage("interrupted")],
      notifyTo: "fixture-parent",
    }, registrationFixtureEnv);
    rewriteResult(runDir, (result) => {
      result.pid = 4242;
      result.stages[0].state = "running";
    });
    const calls = [];
    let failures = 1;
    const failingOnce = (path, value) => {
      if (failures > 0) {
        failures -= 1;
        throw Object.assign(new Error("fixture: disk full"), { code: "ENOSPC" });
      }
      writeFileSync(path, `${JSON.stringify(value, null, 2)}\n`);
    };
    const options = { send: recordingSend(calls), isAlive: () => false, saveResult: failingOnce };
    await assert.rejects(recoverRun(runDir, registrationFixtureEnv, options), /disk full/u);
    assert.equal(existsSync(join(runDir, "recovery.lock")), false);
    assert.equal(json(join(runDir, "results.json")).state, "running");
    assert.equal(calls.length, 0);
    assert.deepEqual(await recoverRun(runDir, registrationFixtureEnv, options), {
      settled: true,
      notification: "sent",
    });
    assert.equal(json(join(runDir, "results.json")).state, "failed");
    assert.equal(calls.length, 1);
  });
});

test("recover leaves a recovery lock it does not own and settles nothing behind it", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const runDir = await createRun({
      root,
      stages: [stage("interrupted")],
      notifyTo: "fixture-parent",
    }, registrationFixtureEnv);
    const running = rewriteResult(runDir, (result) => {
      result.pid = 4242;
      result.stages[0].state = "running";
    });
    const lock = join(runDir, "recovery.lock");
    writeFileSync(lock, "another recovery\n");
    const calls = [];
    await assert.rejects(
      recoverRun(runDir, registrationFixtureEnv, { send: recordingSend(calls), isAlive: () => false }),
      /another recovery of this run is in progress/u,
    );
    assert.equal(existsSync(lock), true);
    assert.equal(json(join(runDir, "results.json")).state, "running");
    // Once the other recovery has saved a terminal result, this one sends it.
    const settledElsewhere = () => {
      writeFileSync(join(runDir, "results.json"), `${JSON.stringify({
        ...running,
        state: "failed",
        exitCode: 1,
        interrupted: true,
        error: "interrupted: settled by the other recovery",
        ended: new Date().toISOString(),
      }, null, 2)}\n`);
      return false;
    };
    assert.deepEqual(
      await recoverRun(runDir, registrationFixtureEnv, { send: recordingSend(calls), isAlive: settledElsewhere }),
      { settled: false, notification: "sent" },
    );
    assert.equal(existsSync(lock), true);
    assert.equal(calls.length, 1);
  });
});

test("a run whose request failed validation gets no completion from notify or recover", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const runDir = await createRun({
      root,
      stages: [stage("never-run")],
      notifyTo: "fixture-parent",
    }, registrationFixtureEnv);
    rewriteResult(runDir, (result) => {
      Object.assign(result, {
        state: "failed",
        exitCode: 1,
        ended: new Date().toISOString(),
        error: "worker startup failed before readiness: fixture",
        notificationEligible: false,
      });
    });
    const calls = [];
    await assert.rejects(notifyRun(runDir, registrationFixtureEnv, recordingSend(calls)), /failed validation/u);
    assert.deepEqual(
      await recoverRun(runDir, registrationFixtureEnv, { send: recordingSend(calls), isAlive: () => false }),
      { settled: false, notification: "not sent: the run's request failed validation" },
    );
    assert.equal(calls.length, 0);
    assert.equal(existsSync(join(runDir, "notification.message.txt")), false);
  });
});

test("recover without a notification route settles and says nothing was requested", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const runDir = await createRun({ root, stages: [stage("interrupted")] }, registrationFixtureEnv);
    rewriteResult(runDir, (result) => {
      result.pid = 4242;
      result.stages[0].state = "running";
    });
    const calls = [];
    assert.deepEqual(
      await recoverRun(runDir, registrationFixtureEnv, { send: recordingSend(calls), isAlive: () => false }),
      { settled: true, notification: "not requested" },
    );
    assert.equal(calls.length, 0);
  });
});

test("a worker refused admission never speaks for the run", async (t) => {
  await isolatedDetachedRepository(t, async (root, env, notificationMarker) => {
    const runDir = await createRun({
      root,
      stages: [stage("must-not-run")],
      notifyTo: "Termal::Codex",
    }, env);
    const resultBytes = readFileSync(join(runDir, "results.json"), "utf8");
    writeFileSync(join(runDir, "execution.lock"), "owned\n");
    const log = join(root, ".git", "unadmitted-worker.log");
    const outcome = await runCommand(process.execPath, [launcherScript, "_run", runDir], { cwd: root, env, log });
    assert.equal(outcome.code, 1);
    assert.match(readFileSync(log, "utf8"), /failed before admission/u);
    assert.equal(existsSync(notificationMarker), false);
    assert.equal(readFileSync(join(runDir, "results.json"), "utf8"), resultBytes);
  });
});

test("an admitted worker that fails after a terminal result was saved sends that result, not an UNKNOWN notice", async (t) => {
  if (process.platform !== "win32") {
    // The fault must fail the follow-up save while results.json stays
    // readable and the run directory writable (admission creates
    // execution.lock there). POSIX replaces a read-only file freely; Windows
    // refuses to, which is exactly that fault.
    t.skip("needs Windows' refusal to replace a read-only results.json");
    return;
  }
  await isolatedDetachedRepository(t, async (root, env, notificationMarker) => {
    const runDir = await createRun({
      root,
      stages: [stage("must-not-run")],
      notifyTo: "Termal::Codex",
    }, env);
    // A run is already terminal when its worker starts if creation failed it.
    rewriteResult(runDir, (result) => {
      Object.assign(result, {
        state: "failed",
        exitCode: 1,
        ended: new Date().toISOString(),
        error: "fixture: failed at creation",
        notificationEligible: true,
      });
    });
    const resultPath = join(runDir, "results.json");
    const resultBytes = readFileSync(resultPath, "utf8");
    // Run as a plain child, the worker has no readiness IPC channel, so its
    // readiness fails after admission. The read-only results.json then
    // refuses the readiness-failure annotation, and the worker errors with
    // the creation failure still saved.
    chmodSync(resultPath, 0o444);
    const log = join(root, ".git", "readiness-worker.log");
    let outcome;
    try {
      outcome = await runCommand(process.execPath, [launcherScript, "_run", runDir], { cwd: root, env, log });
    } finally {
      chmodSync(resultPath, 0o644);
    }
    assert.equal(outcome.code, 1);
    const output = readFileSync(log, "utf8");
    assert.match(output, /runner error after its terminal result was saved/u);
    assert.doesNotMatch(output, /no terminal result was saved/u);
    assert.equal(readFileSync(resultPath, "utf8"), resultBytes);
    const calls = readFileSync(notificationMarker, "utf8")
      .trim()
      .split("\n")
      .map((line) => JSON.parse(line));
    assert.equal(calls.length, 1, "one completion and no runner-error notice");
    const { args, body } = calls[0];
    assert.equal(args[args.indexOf("--to") + 1], "Termal::Codex");
    assert.equal(args[args.indexOf("--idempotency-key") + 1], `termal-tests:${basename(runDir)}`);
    assert.equal(body, await summarize(runDir));
  });
});

test("the recover command reports an already terminal run without changing it", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const runDir = await createRun({ root, stages: [stage("clean")] }, registrationFixtureEnv);
    assert.equal((await executeRun(runDir, registrationFixtureEnv)).state, "passed");
    const resultPath = join(runDir, "results.json");
    const resultBytes = readFileSync(resultPath, "utf8");
    const log = join(root, ".git", "recover-command.log");
    const outcome = await runCommand(process.execPath, [launcherScript, "recover", runDir], {
      cwd: root,
      env: registrationFixtureEnv,
      log,
    });
    const output = readFileSync(log, "utf8");
    assert.equal(outcome.code, 0, output);
    assert.match(output, /^PASS /mu);
    assert.match(output, /Already terminal; notification not requested; tests not rerun\./u);
    assert.equal(readFileSync(resultPath, "utf8"), resultBytes);
  });
});

// On Windows a rename that replaces a file fails with EPERM while any other
// handle on that file is open, even one that shares delete; a handle this
// process holds stands for another process's reader, such as the host's.
const windowsSharing = process.platform === "win32" ? false : "Windows file-sharing semantics";

test("ordinary artifact saves count exact compact UTF-8 bytes before atomic publication", (t) => {
  const directory = mkdtempSync(join(testTempDirectory(), "launcher-save-bound-"));
  removeFixtureOnPass(t, directory);
  for (const name of ["request.json", "input.json", "results.json"]) {
    const target = join(directory, name);
    const value = { text: "é😀" };
    value.text += "x".repeat(RUN_RECORD_JSON_BYTES - Buffer.byteLength(`${JSON.stringify(value)}\n`));
    save(target, value);
    const original = readFileSync(target);
    assert.equal(original.length, RUN_RECORD_JSON_BYTES);
    assert.deepEqual(JSON.parse(original), value);
    value.text += "x";
    assert.throws(() => save(target, value), /output_limit/u);
    assert.deepEqual(readFileSync(target), original, "over-limit bytes cannot replace the readable artifact");
  }
  assert.deepEqual(readdirSync(directory).sort(), ["input.json", "request.json", "results.json"]);
});

test("the terminal writer retains stage exit and counts when the closing source cannot fit", (t) => {
  const directory = mkdtempSync(join(testTempDirectory(), "launcher-source-overflow-"));
  removeFixtureOnPass(t, directory);
  const source = { commit: "a".repeat(40), tree: "b".repeat(40), submodules: [], changes: [] };
  for (const code of [0, 7]) {
    const result = { state: code === 0 ? "passed" : "failed", exitCode: code,
      ended: new Date().toISOString(), sourceIdBefore: source,
      sourceIdAfter: { ...source, changes: [{ path: "é".repeat(300_000), status: "??",
        origin: null, blob: "c".repeat(40), mode: "100644" }] },
      metadata: "x".repeat(500_000),
      stages: [{ name: "focused", state: code === 0 ? "passed" : "failed", code,
        tests: { passed: 5, failed: code === 0 ? 0 : 1 }, log: "actual-stage.log" }] };
    const stages = structuredClone(result.stages);
    const target = join(directory, "results.json");
    save(target, result);
    const persisted = json(target);
    assert.ok(statSync(target).size <= RUN_RECORD_JSON_BYTES);
    assert.deepEqual(persisted.stages, stages);
    assert.equal(persisted.exitCode, code || 1);
    assert.equal(persisted.state, "failed");
    assert.deepEqual(persisted.sourceIdBefore, source);
    assert.equal(persisted.sourceIdAfter, null);
    assert.equal(persisted.sourceInputReason, "input-unverified");
  }
});

test("running result saves recheck matching-source capacity after actual metadata changes", (t) => {
  const directory = mkdtempSync(join(testTempDirectory(), "launcher-source-reserve-"));
  removeFixtureOnPass(t, directory);
  const target = join(directory, "results.json");
  const source = { commit: "a".repeat(40), tree: "b".repeat(40), submodules: [],
    changes: [{ path: "x".repeat(500_000), status: "??", origin: null,
      blob: "c".repeat(40), mode: "100644" }] };
  const result = { state: "running", sourceIdBefore: source, sourceIdAfter: null,
    stages: [{ name: "focused", state: "failed", code: 7, tests: { failed: 1 } }] };
  save(target, result);
  assert.equal(json(target).state, "running");
  const stages = structuredClone(result.stages);
  result.metadata = "x".repeat(60_000);
  assert.throws(() => save(target, result), /results.json: output_limit/u);
  const persisted = json(target);
  assert.equal(persisted.state, "failed");
  assert.equal(persisted.exitCode, 7);
  assert.deepEqual(persisted.stages, stages);
  assert.deepEqual(persisted.sourceIdBefore, source);
  assert.equal(persisted.sourceIdAfter, null);
  assert.ok(statSync(target).size <= RUN_RECORD_JSON_BYTES);
});

test("save() replaces a results file another handle holds open once that handle closes", { skip: windowsSharing }, (t) => {
  const directory = mkdtempSync(join(testTempDirectory(), "launcher-save-"));
  removeFixtureOnPass(t, directory);
  const target = join(directory, "results.json");
  writeFileSync(target, `${JSON.stringify({ state: "running" })}\n`);
  let held = openSync(target, "r");
  const sleeps = [];
  try {
    save(target, { state: "passed" }, {
      sleep: (milliseconds) => {
        sleeps.push(milliseconds);
        if (held !== null) {
          // The first backoff releases this test's handle. A later one means
          // another process (a scanner) briefly holds the new file too; it
          // waits as the real sleep would.
          closeSync(held);
          held = null;
        } else {
          Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, milliseconds);
        }
      },
    });
  } finally {
    if (held !== null) closeSync(held);
  }
  assert.deepEqual(json(target), { state: "passed" });
  assert.equal(sleeps[0], RENAME_SHARING_FIRST_BACKOFF_MS, "the held target cost a backoff");
  assert.deepEqual(readdirSync(directory), ["results.json"], "no temporary file is left behind");
});

test("save() starts no replace once its budget is spent, even when the holder lets go late", { skip: windowsSharing }, (t) => {
  const directory = mkdtempSync(join(testTempDirectory(), "launcher-save-"));
  removeFixtureOnPass(t, directory);
  const target = join(directory, "results.json");
  writeFileSync(target, `${JSON.stringify({ state: "running" })}\n`);
  let held = openSync(target, "r");
  let clock = 0;
  const sleeps = [];
  try {
    assert.throws(
      () => save(target, { state: "passed" }, {
        now: () => clock,
        sleep: (milliseconds) => {
          // The thread wakes after the budget, and the holder has let go by then.
          sleeps.push(milliseconds);
          clock += RENAME_SHARING_BUDGET_MS + 1;
          closeSync(held);
          held = null;
        },
      }),
      (error) => error.code === "EPERM" && error.syscall === "rename",
    );
  } finally {
    if (held !== null) closeSync(held);
  }
  assert.equal(sleeps.length, 1);
  assert.deepEqual(json(target), { state: "running" }, "no replace started after the deadline");
  assert.deepEqual(readdirSync(directory), ["results.json"], "no temporary file is left behind");
});

test("save() keeps the previous results when the target stays held past its budget", { skip: windowsSharing }, (t) => {
  const directory = mkdtempSync(join(testTempDirectory(), "launcher-save-"));
  removeFixtureOnPass(t, directory);
  const target = join(directory, "results.json");
  writeFileSync(target, `${JSON.stringify({ state: "running" })}\n`);
  const held = openSync(target, "r");
  let clock = 0;
  const sleeps = [];
  try {
    assert.throws(
      () => save(target, { state: "passed" }, {
        now: () => clock,
        sleep: (milliseconds) => {
          sleeps.push(milliseconds);
          clock += milliseconds;
        },
      }),
      (error) => error.code === "EPERM" && error.syscall === "rename",
    );
  } finally {
    closeSync(held);
  }
  assert.deepEqual(json(target), { state: "running" }, "the previous complete file stays");
  assert.deepEqual(readdirSync(directory), ["results.json"], "no temporary file is left behind");
  assert.equal(sleeps.reduce((total, milliseconds) => total + milliseconds, 0), RENAME_SHARING_BUDGET_MS);
  assert.equal(sleeps[0], RENAME_SHARING_FIRST_BACKOFF_MS);
  assert.ok(sleeps.every((milliseconds) => milliseconds <= RENAME_SHARING_MAX_BACKOFF_MS));
});

test("the atomic replace throws any other error at once, without waiting", (t) => {
  const directory = mkdtempSync(join(testTempDirectory(), "launcher-save-"));
  removeFixtureOnPass(t, directory);
  const sleeps = [];
  assert.throws(
    () => replaceAtomically(join(directory, "missing.tmp"), join(directory, "results.json"), {
      platform: "win32",
      sleep: (milliseconds) => sleeps.push(milliseconds),
    }),
    (error) => error.code === "ENOENT",
  );
  assert.deepEqual(sleeps, []);
});

test("the atomic replace waits for a held target only on Windows", { skip: windowsSharing }, (t) => {
  const directory = mkdtempSync(join(testTempDirectory(), "launcher-save-"));
  removeFixtureOnPass(t, directory);
  const target = join(directory, "results.json");
  writeFileSync(target, "{}\n");
  const temporary = `${target}.tmp`;
  writeFileSync(temporary, "{}\n");
  const held = openSync(target, "r");
  const sleeps = [];
  try {
    assert.throws(
      () => replaceAtomically(temporary, target, {
        platform: "linux",
        sleep: (milliseconds) => sleeps.push(milliseconds),
      }),
      (error) => error.code === "EPERM",
    );
  } finally {
    closeSync(held);
  }
  assert.deepEqual(sleeps, [], "another platform's error is not retried");
});

test("focused counts sum every libtest binary and ignore other output", () => {
  const output = [
    "   Compiling termal v0.1.0",
    "running 39 tests",
    "test result: ok. 39 passed; 0 failed; 0 ignored; 0 measured; 3863 filtered out; finished in 0.00s",
    "running 2 tests",
    "test result: FAILED. 1 passed; 1 failed; 2 ignored; 0 measured; 0 filtered out; finished in 0.01s",
    "test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s",
  ].join("\r\n");
  assert.deepEqual(focusedTestCounts(output), {
    runner: "cargo-libtest",
    passed: 44,
    failed: 1,
    ignored: 2,
  });
  // A runner whose result lines are not recognised records no counts, so its
  // focused run is never credited from them.
  assert.equal(focusedTestCounts("# pass 3\n# fail 0\nTests  3 passed (3)\n"), undefined);
  assert.equal(focusedTestCounts(""), undefined);
});

test("a focused run records its runner's counts and prints them with the source input comparison", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const output = [
      "test result: ok. 39 passed; 0 failed; 0 ignored; 0 measured; 3863 filtered out; finished in 0.00s",
      "test result: ok. 2 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s",
    ].join("\n");
    const runDir = await createRun({
      root,
      stages: [stage("focused", `console.log(${JSON.stringify(output)})`)],
    }, registrationFixtureEnv);
    const result = await executeRun(runDir, registrationFixtureEnv);
    assert.equal(result.state, "passed");
    assert.deepEqual(json(join(runDir, "results.json")).stages[0].tests, {
      runner: "cargo-libtest",
      passed: 41,
      failed: 0,
      ignored: 1,
    });
    const summary = await summarize(runDir);
    assert.match(summary, /^tests: passed=41 failed=0 ignored=1$/mu);
    assert.match(summary, /^input: matched; source_id; boundary comparison only, not host check credit$/mu);
  });
});

test("focused test threads name what set them, and libtest's choice when nothing did", () => {
  const cargo = { command: "cargo", availableParallelism: 144, platform: "linux" };
  const unknown = { source: "unknown", threads: null };
  const threads = (args, env = {}, extra = {}) => focusedTestThreads({ ...cargo, args, env, ...extra });
  assert.deepEqual(threads(["test", "--bin", "termal", "--", "filter"]),
    { source: "libtest-default", threads: null, availableParallelism: 144 });
  assert.deepEqual(threads(["test"], { RUST_TEST_THREADS: "4" }), { source: "RUST_TEST_THREADS", threads: 4 });
  // The harness's own argument wins over the variable, as it does in libtest.
  for (const args of [["test", "--", "--test-threads=2"], ["+stable", "test", "--", "--test-threads", "2"]]) {
    assert.deepEqual(threads(args, { RUST_TEST_THREADS: "4" }), { source: "--test-threads", threads: 2 });
  }
  assert.deepEqual(threads(["-q", "--config", "a=1", "test", "--", "--test-threads=2"]),
    { source: "--test-threads", threads: 2 });
  // None of these spellings is a thread option to libtest.
  for (const args of [
    ["test", "--test-threads=2"],
    ["test", "--", "--", "--test-threads=2"],
    ["test", "--", "--skip", "--test-threads=2"],
  ]) assert.equal(threads(args).source, "libtest-default", args.join(" "));
  // An effect the launcher can't be sure of is unknown, not a guess.
  assert.deepEqual(threads(["test", "--", "--test-threads=2", "--test-threads=3"]), unknown);
  assert.deepEqual(threads(["--config", "env.RUST_TEST_THREADS='2'", "test"]), unknown);
  assert.deepEqual(threads(["--config", "ci.toml", "test"]), unknown);
  assert.deepEqual(threads(["--config=ci.toml", "test"]), unknown);
  // Cargo configuration naming the variable can set or override it.
  const configured = { cargoConfigs: ["[env]\nRUST_TEST_THREADS = \"2\"\n"] };
  assert.deepEqual(threads(["test"], {}, configured), unknown);
  assert.deepEqual(threads(["test"], { RUST_TEST_THREADS: "4" }, configured), unknown);
  assert.equal(threads(["test"], {}, { cargoConfigs: ["[build]\njobs = 4\n"] }).source, "libtest-default");
  // Rust's parse, not a looser or a stricter one.
  for (const [value, expected] of [["4", 4], ["04", 4], ["+4", 4], [" 4", null], ["0", null], ["many", null]]) {
    assert.deepEqual(threads(["test"], { RUST_TEST_THREADS: value }), { source: "RUST_TEST_THREADS", threads: expected }, value);
  }
  // Windows reads the variable under any spelling; two spellings are ambiguous.
  const windows = { platform: "win32" };
  assert.deepEqual(threads(["test"], { rust_test_threads: "2" }, windows), { source: "RUST_TEST_THREADS", threads: 2 });
  assert.deepEqual(threads(["test"], { rust_test_threads: "2", RUST_TEST_THREADS: "3" }, windows), unknown);
  assert.equal(threads(["test"], { rust_test_threads: "2" }).source, "libtest-default");
  assert.deepEqual(focusedTestThreads({ command: "C:\\tools\\cargo.exe", args: ["test"], env: { RUST_TEST_THREADS: "1" }, platform: "win32" }),
    { source: "RUST_TEST_THREADS", threads: 1 });
  // The wrapper says what it exported, only when argv itself runs it and nothing may override it.
  const log = "Rust test gate: cargo=cargo, fd soft limit=4096, test threads=4\n";
  for (const args of [
    ["scripts/test-rust.sh"],
    ["C:\\repo\\scripts\\test-rust.sh", "--bin", "termal"],
    ["-c", "exec scripts/test-rust.sh --bin termal"],
  ]) {
    assert.deepEqual(focusedTestThreads({ command: "bash", args, log }), { source: "scripts/test-rust.sh", threads: 4 });
  }
  for (const [args, text, extra] of [
    [["scripts/test-rust.sh", "--bin", "termal", "--", "--test-threads=1"], log],
    [["-c", "exec scripts/test-rust.sh -- --test-threads=1"], log],
    [["-c", "TERMAL_TEST_THREADS=1 scripts/test-rust.sh && cargo test"], log],
    [["-c", "exec scripts/test-rust.sh && cargo test --bin b"], log],
    [["ci.sh"], log],
    [["scripts/test-rust.sh"], `${log}${log.replace("=4", "=1")}`],
    [["scripts/test-rust.sh"], log, configured],
    [["scripts/test-rust.sh", "--config", "ci.toml"], log],
  ]) assert.deepEqual(focusedTestThreads({ command: "bash", args, log: text, ...extra }), unknown, args.join(" "));
  // A command that runs libtest some other way may set anything.
  for (const [command, args] of [
    ["env", ["RUST_TEST_THREADS=4", "cargo", "test"]],
    ["bash", ["-c", "cargo test -- --test-threads=1"]],
    ["./target/debug/deps/termal-abc", ["--test-threads=2"]],
  ]) {
    assert.deepEqual(focusedTestThreads({ command, args, counts: { runner: "cargo-libtest" }, availableParallelism: 8 }), unknown);
  }
  // An indirect run that aborted before its result line still started libtest.
  assert.deepEqual(focusedTestThreads({ command: "bash", args: ["-c", "cargo test"], log: "running 3 tests\n" }), unknown);
  // Other Cargo commands and other runners have no libtest threads to report.
  assert.equal(threads(["build"]), undefined);
  assert.equal(threads(["-q", "check"]), undefined);
  assert.equal(focusedTestThreads({ command: "node", args: ["--test"], counts: { runner: "node-test" } }), undefined);
});

test("Cargo configuration is read from the stage's directory upward and from Cargo's home", async (t) => {
  await repository(t, async (root) => {
    const inner = join(root, "a", "b");
    mkdirSync(join(root, ".cargo"), { recursive: true });
    mkdirSync(inner, { recursive: true });
    writeFileSync(join(root, ".cargo", "config.toml"), "[env]\nRUST_TEST_THREADS = \"2\"\n");
    const home = join(root, "cargo-home");
    mkdirSync(home);
    writeFileSync(join(home, "config"), "# home\n");
    const texts = cargoConfigTexts(inner, { CARGO_HOME: home });
    assert.ok(texts.some((text) => text.includes("RUST_TEST_THREADS")));
    assert.ok(texts.includes("# home\n"));
  });
});

test("the summary states a focused run's test threads in each form", () => {
  const line = (testThreads) => focusedCountSummaryLines({ stages: [{ name: "focused", testThreads }] });
  assert.deepEqual(line({ source: "RUST_TEST_THREADS", threads: 4 }), ["test threads: 4 (RUST_TEST_THREADS)"]);
  assert.deepEqual(line({ source: "RUST_TEST_THREADS", threads: null }), ["test threads: not a valid count (RUST_TEST_THREADS)"]);
  assert.deepEqual(line({ source: "libtest-default", threads: null, availableParallelism: 144 }),
    ["test threads: none set, so libtest chooses; the launcher sees 144 available"]);
  assert.match(line({ source: "unknown", threads: null })[0], /^test threads: unknown; /u);
});

test("a focused run records its test threads and prints them, and no other stage does", async (t) => {
  const output = "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s";
  // The fixture command isn't `cargo test`, so its setting isn't visible, whatever the variable says.
  await repository(t, async (root, registrationFixtureEnv) => {
    const env = { ...registrationFixtureEnv, RUST_TEST_THREADS: "4" };
    const runDir = await createRun({
      root,
      stages: [stage("focused", `console.log(${JSON.stringify(output)})`)],
    }, env);
    await executeRun(runDir, env);
    assert.deepEqual(json(join(runDir, "results.json")).stages[0].testThreads, { source: "unknown", threads: null });
    assert.match(await summarize(runDir), /^test threads: unknown; /mu);
  });
  await repository(t, async (root, registrationFixtureEnv) => {
    const runDir = await createRun({
      root,
      stages: [stage("focused", "console.log('all good')")],
    }, registrationFixtureEnv);
    await executeRun(runDir, registrationFixtureEnv);
    assert.equal(json(join(runDir, "results.json")).stages[0].testThreads, undefined);
    assert.doesNotMatch(await summarize(runDir), /^test threads: /mu);
  });
  await repository(t, async (root, registrationFixtureEnv) => {
    const runDir = await createRun({
      root,
      stages: [stage("report", `console.log(${JSON.stringify(output)})`)],
    }, registrationFixtureEnv);
    await executeRun(runDir, registrationFixtureEnv);
    assert.equal(json(join(runDir, "results.json")).stages[0].testThreads, undefined);
  });
});

test("a focused run without recognisable counts records none, and other stages never count", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const runDir = await createRun({
      root,
      stages: [stage("focused", "console.log('all good')")],
    }, registrationFixtureEnv);
    const result = await executeRun(runDir, registrationFixtureEnv);
    assert.equal(result.state, "passed");
    assert.equal(json(join(runDir, "results.json")).stages[0].tests, undefined);
    assert.doesNotMatch(await summarize(runDir), /^tests: /mu);
  });
  await repository(t, async (root, registrationFixtureEnv) => {
    const runDir = await createRun({
      root,
      stages: [stage("report", "console.log('test result: ok. 5 passed; 0 failed; 0 ignored;')")],
    }, registrationFixtureEnv);
    await executeRun(runDir, registrationFixtureEnv);
    assert.equal(json(join(runDir, "results.json")).stages[0].tests, undefined);
  });
});

test("focused counts read libtest lines a forced-colour runner wraps in terminal codes", () => {
  const output = [
    "test result: \u001b[32mok\u001b[0m. 39 passed; 0 failed; 0 ignored; 0 measured; 3863 filtered out; finished in 0.00s",
    "test result: \u001b[31mFAILED\u001b[0m. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s",
  ].join("\n");
  assert.deepEqual(focusedTestCounts(output), {
    runner: "cargo-libtest",
    passed: 40,
    failed: 1,
    ignored: 0,
  });
});

test("focused native Node counts require one coherent complete TAP or spec footer", () => {
  const footer = (prefix, passed = 1, failed = 0, skipped = 0, todo = 0) => [
    `${prefix} tests ${passed + failed + skipped + todo}`,
    `${prefix} suites 0`, `${prefix} pass ${passed}`, `${prefix} fail ${failed}`,
    `${prefix} cancelled 0`, `${prefix} skipped ${skipped}`, `${prefix} todo ${todo}`,
    `${prefix} duration_ms 1.5`,
  ].join("\n");
  for (const prefix of ["#", "ℹ"]) {
    const good = footer(prefix);
    assert.deepEqual(focusedTestCounts(good), { runner: "node-test", passed: 1, failed: 0, ignored: 0 });
    assert.deepEqual(focusedTestCounts(`${footer(prefix, 0, 1)}\n✖ failing tests:\nstack detail`),
      { runner: "node-test", passed: 0, failed: 1, ignored: 0 });
    assert.deepEqual(focusedTestCounts(footer(prefix, 0, 0, 1, 1)),
      { runner: "node-test", passed: 0, failed: 0, ignored: 2 });
    for (const invalid of [
      good.replace(`${prefix} tests 1`, `${prefix} tests 2`),
      good.replace(`${prefix} pass 1`, `${prefix} pass -1`),
      good.replace(`${prefix} pass 1`, `${prefix} pass 1.5`),
      good.replace(`${prefix} suites 0\n`, ""),
      good.replace(`${prefix} duration_ms 1.5`, ""),
      good.replace(`${prefix} pass 1`, `${prefix} pass 9007199254740992`),
      `${good}\n${good}`, `${good}\n${prefix} pass 1`,
      `${good}\ntest result: ok. 1 passed; 0 failed; 0 ignored;`,
    ]) assert.equal(focusedTestCounts(invalid), undefined, invalid);
  }
});

test("focused native Node launcher writes real TAP/spec success and failure counts", async (t) => {
  const directory = join(projectRoot, ".tmp");
  mkdirSync(directory, { recursive: true });
  for (const reporter of ["tap", "spec"]) {
    for (const failed of [false, true]) {
      await repository(t, async (root, registrationFixtureEnv) => {
        writeFileSync(join(root, "fixture.test.mjs"),
          `import test from 'node:test'; test('selected case', () => {${failed ? "throw new Error('fixture failure');" : ""}});\n`);
        const env = { ...registrationFixtureEnv };
        delete env.NODE_TEST_CONTEXT;
        const runDir = await createRun({ root, stages: [{ name: "focused", command: process.execPath,
          args: ["--test", `--test-reporter=${reporter}`, "--test-name-pattern", "selected case", "fixture.test.mjs"] }] }, env);
        const result = await executeRun(runDir, env);
        assert.equal(result.exitCode, failed ? 1 : 0);
        assert.equal(result.state, failed ? "failed" : "passed");
        assert.deepEqual(json(join(runDir, "results.json")).stages[0].tests,
          { runner: "node-test", passed: failed ? 0 : 1, failed: failed ? 1 : 0, ignored: 0 });
        assert.equal(sourceIdsEqual(result.sourceIdBefore, result.sourceIdAfter), true);
      }, fixtureEnv, directory);
    }
  }
});
});
