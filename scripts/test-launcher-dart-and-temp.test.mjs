// Exercises the Dart SDK credit rules and repository-local temp isolation for the test launcher.
import assert from "node:assert/strict";
import childProcess, { execFile, execFileSync, spawn } from "node:child_process";
import { promisify } from "node:util";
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
import { basename, dirname, isAbsolute, join } from "node:path";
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
import { withHostedRegistrationFixture } from "./test-launcher-registration-fixtures.mjs";
import {
  capacity,
  copiedLauncherFiles,
  fixtureEnv,
  GiB,
  isolatedDetachedRepository,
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
import { focusedDartReportSummary, startDartReport, supportsFocusedDartTest } from "./test-launcher-dart-report.mjs";
import * as launcherSourceMetadata from "./test-launcher.mjs";

const execFileAsync = promisify(execFile);

function clearTempOverrides(sourceEnv, sentinelTemp) {
  const env = { ...sourceEnv };
  for (const key of Object.keys(env)) {
    const upper = key.toUpperCase();
    if (["TERMAL_TEST_USER_TEMP", "TERMAL_TEST_RUN_ROOT", "NODE_COMPILE_CACHE",
      "TERMAL_TEST_CARGO", "WSL_INTEROP", "WSLENV",
      "TEMP", "TMP", "TMPDIR"].includes(upper)) {
      delete env[key];
    }
  }
  if (sentinelTemp !== undefined) {
    env.TEMP = sentinelTemp;
    env.TMP = sentinelTemp;
    env.TMPDIR = sentinelTemp;
  }
  return env;
}

describe("launcher-dart-and-temp", { concurrency: 4 }, () => {
test("focused Dart SDK credit accepts only the supported direct command form", (t) => {
  for (const [command, args, supported] of [
    ["flutter", ["test"], true],
    ["flutter", ["test", "--no-pub"], true],
    ["dart", ["test", "--plain-name", "sample widget", "-t", "integration smoke", "--concurrency=4", "--run-skipped"], true],
    ["dart", ["test", "--no-pub"], false],
    ["dart", ["test", "--file-reporter", "json:caller.json"], false],
    ["dart", ["test", "--watch"], false],
    ["dart", ["test", "test/widgets"], false],
    ["dart", ["test", "--plain-name", "widget", "test/widget_test.dart"], false],
    ["dart", ["test", "--tags", "first", "-t", "second"], false],
    ["dart", ["test", "--concurrency=0"], false],
    ["dart", ["run"], false],
    ["node", ["test"], false],
  ]) {
    assert.equal(supportsFocusedDartTest(command, args), supported, JSON.stringify([command, args]));
  }
  const request = (command, args) => ({ input: "commit", stages: [{ name: "focused", command, args }] });
  const unavailable = /Dart Test credit unavailable\..*flutter test.*omit --file-reporter/u;
  assert.match(focusedDartReportSummary(request("dart", ["test", "--watch"]), { stages: [] }, "."), unavailable);
  assert.match(focusedDartReportSummary(request("sh", ["-c", "echo dart test"]), { stages: [] }, "."), unavailable);
  assert.equal(focusedDartReportSummary(request("flutter", ["test"]), { stages: [] }, "."), "Dart JSON reporter: unavailable");
  assert.equal(focusedDartReportSummary(request("node", ["--test"]), { stages: [] }, "."), undefined);

  const runDir = mkdtempSync(join(testTempDirectory(), "launcher-dart-report-"));
  removeFixtureOnPass(t, runDir);
  const report = startDartReport(runDir, ["test", "--plain-name", "sample widget"]);
  assert.equal(report.owned, join(realpathSync.native(runDir), "focused.dart.json"));
  assert.deepEqual(report.args, ["test", "--plain-name", "sample widget", "--file-reporter", `json:${report.owned}`]);
  writeFileSync(report.owned, "");
  assert.throws(() => startDartReport(runDir, ["test"]), /already exists for this run/u);
});

test("launcher provisions isolated repository-local temp for committed full and focused runs without prior scratch", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const gitEnv = isolatedGitEnvironment(registrationFixtureEnv);
    const git = async (args, cwd = root) => (await execFileAsync("git", args, {
      cwd, env: gitEnv, encoding: "utf8", windowsHide: true,
    })).stdout;
    const currentIgnore = readFileSync(join(root, ".gitignore"), "utf8");
    writeFileSync(join(root, ".gitignore"), `${currentIgnore}.tmp\n`);
    await git(["add", ".gitignore"]);
    await git(["commit", "--quiet", "--no-gpg-sign", "-m", "ignore tmp"]);
    assert.equal(existsSync(join(root, ".tmp")), false);

    const canonicalMain = realpathSync.native(root);
    const expectedUserTemp = join(canonicalMain, ".tmp", "t");
    const expectedTestsRoot = join(expectedUserTemp, "termal", "tests");
    const outsideTemp = mkdtempSync(join(testTempDirectory(), "launcher-outside-temp-"));
    removeFixtureOnPass(t, outsideTemp);
    const outsideCache = mkdtempSync(join(testTempDirectory(), "launcher-outside-cache-"));
    removeFixtureOnPass(t, outsideCache);
    const linked = mkdtempSync(join(testTempDirectory(), "launcher-linked-wt-"));
    removeFixtureOnPass(t, linked);
    const linkedCheckout = join(linked, "wt");
    await git(["worktree", "add", "--quiet", "--detach", linkedCheckout, "HEAD"]);

    const tempModuleUrl = new URL("./test-temp-root.mjs", import.meta.url).href;
    const expectedCache = join(expectedUserTemp, "termal", "node-compile-cache");
    const probeStage = (name, reportPath) => ({
      name,
      command: process.execPath,
      args: ["--input-type=module", "-e", `
        import assert from "node:assert/strict";
        import { writeFileSync } from "node:fs";
        import { basename, dirname, join } from "node:path";
        import { testTempDirectory } from ${JSON.stringify(tempModuleUrl)};
        assert.equal(process.env.TERMAL_TEST_USER_TEMP, ${JSON.stringify(expectedUserTemp)});
        assert.equal(dirname(process.env.TERMAL_TEST_RUN_ROOT), ${JSON.stringify(expectedTestsRoot)});
        assert.ok(basename(process.env.TERMAL_TEST_RUN_ROOT).startsWith("run-"));
        assert.equal(process.env.TEMP, process.env.TERMAL_TEST_RUN_ROOT);
        assert.equal(process.env.TMP, process.env.TERMAL_TEST_RUN_ROOT);
        assert.equal(process.env.TMPDIR, process.env.TERMAL_TEST_RUN_ROOT);
        assert.equal(process.env.NODE_COMPILE_CACHE, ${JSON.stringify(expectedCache)});
        assert.equal(testTempDirectory(), process.env.TERMAL_TEST_RUN_ROOT);
        writeFileSync(join(process.env.TEMP, "stage-scratch.txt"), "isolated");
        writeFileSync(${JSON.stringify(reportPath)}, process.env.TERMAL_TEST_RUN_ROOT);
      `],
    });

    const createEnv = clearTempOverrides(registrationFixtureEnv, outsideTemp);
    const executeEnv = {
      ...createEnv,
      NODE_COMPILE_CACHE: outsideCache,
    };
    const fullReport = join(linked, "full-run-root.txt");
    const fullRunDir = await createRun({
      root,
      full: true,
      input: "commit",
      stages: [probeStage("node-helper-tests", fullReport)],
    }, createEnv);
    const fullResult = await executeRun(fullRunDir, executeEnv);
    assert.equal(fullResult.state, "passed", fullResult.error);
    assert.equal(fullResult.input.eligible, true);
    assert.equal(sourceIdsEqual(fullResult.sourceIdBefore, fullResult.sourceIdAfter), true);
    const fullRunRoot = readFileSync(fullReport, "utf8");
    assert.equal(existsSync(fullRunRoot), false);

    const focusedReport = join(linked, "focused-run-root.txt");
    const focusedRunDir = await createRun({
      root: linkedCheckout,
      input: "commit",
      stages: [probeStage("focused", focusedReport)],
    }, createEnv);
    const focusedResult = await executeRun(focusedRunDir, executeEnv);
    assert.equal(focusedResult.state, "passed", focusedResult.error);
    assert.equal(focusedResult.input.eligible, true);
    assert.equal(sourceIdsEqual(focusedResult.sourceIdBefore, focusedResult.sourceIdAfter), true);
    const focusedRunRoot = readFileSync(focusedReport, "utf8");
    assert.notEqual(focusedRunRoot, fullRunRoot);
    assert.equal(existsSync(focusedRunRoot), false);
    assert.deepEqual(readdirSync(outsideTemp), []);
    assert.deepEqual(readdirSync(outsideCache), []);
  });
});

test("launcher provisions missing explicit TERMAL_TEST_USER_TEMP without ENOENT and separates concurrent runs", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const gitEnv = isolatedGitEnvironment(registrationFixtureEnv);
    const currentIgnore = readFileSync(join(root, ".gitignore"), "utf8");
    writeFileSync(join(root, ".gitignore"), `${currentIgnore}.tmp\n`);
    await execFileAsync("git", ["add", ".gitignore"], { cwd: root, env: gitEnv, windowsHide: true });
    await execFileAsync("git", ["commit", "--quiet", "--no-gpg-sign", "-m", "ignore tmp"], { cwd: root, env: gitEnv, windowsHide: true });
    const missingExplicitTemp = join(realpathSync.native(root), ".tmp", "tshort");
    assert.equal(existsSync(dirname(missingExplicitTemp)), false);

    const arrivals = [];
    const responses = [];
    let aborted = false;
    let bothExistedSimultaneously = false;
    const releaseWaiting = (status, body) => {
      if (status >= 500) aborted = true;
      while (responses.length) {
        const pending = responses.shift();
        if (!pending.writableEnded) {
          pending.writeHead(status);
          pending.end(body);
        }
      }
    };
    const server = createServer((req, res) => {
      let body = "";
      req.on("data", (chunk) => { body += chunk; });
      req.on("end", () => {
        if (aborted) {
          res.writeHead(500);
          res.end("peer-exited-before-barrier");
          return;
        }
        arrivals.push(JSON.parse(body));
        responses.push(res);
        if (arrivals.length === 2) {
          bothExistedSimultaneously = existsSync(arrivals[0].runRoot) && existsSync(arrivals[1].runRoot);
          releaseWaiting(200, "release");
        }
      });
    });
    await new Promise((resolveListen) => server.listen(0, "127.0.0.1", resolveListen));
    t.after(() => {
      releaseWaiting(500, "closed");
      server.close();
    });
    const { port } = server.address();

    const env = {
      ...clearTempOverrides(registrationFixtureEnv),
      TERMAL_TEST_USER_TEMP: missingExplicitTemp,
    };
    const barrierStage = (label) => ({
      name: "focused",
      command: process.execPath,
      args: ["--input-type=module", "-e", `
        import assert from "node:assert/strict";
        import { writeFileSync } from "node:fs";
        import { join } from "node:path";
        import { testTempDirectory } from ${JSON.stringify(new URL("./test-temp-root.mjs", import.meta.url).href)};
        assert.equal(process.env.TERMAL_TEST_USER_TEMP, ${JSON.stringify(missingExplicitTemp)});
        assert.equal(testTempDirectory(), process.env.TERMAL_TEST_RUN_ROOT);
        writeFileSync(join(process.env.TEMP, ${JSON.stringify(`${label}.txt`)}), ${JSON.stringify(label)});
        const reply = await fetch(${JSON.stringify(`http://127.0.0.1:${port}/join`)}, {
          method: "POST",
          body: JSON.stringify({
            label: ${JSON.stringify(label)},
            userTemp: process.env.TERMAL_TEST_USER_TEMP,
            runRoot: process.env.TERMAL_TEST_RUN_ROOT,
          }),
        });
        assert.equal(reply.status, 200);
      `],
    });

    const firstRunDir = await createRun({ root, input: "commit", stages: [barrierStage("run-a")] }, env);
    const secondRunDir = await createRun({ root, input: "commit", stages: [barrierStage("run-b")] }, env);
    const runWithAbortRelease = (runDir) => executeRun(runDir, env).finally(() => {
      if (arrivals.length < 2) releaseWaiting(500, "peer-exited-before-barrier");
    });
    const [firstResult, secondResult] = await Promise.all([
      runWithAbortRelease(firstRunDir),
      runWithAbortRelease(secondRunDir),
    ]);
    assert.equal(firstResult.state, "passed", firstResult.error);
    assert.equal(secondResult.state, "passed", secondResult.error);
    assert.equal(arrivals.length, 2);
    assert.notEqual(arrivals[0].runRoot, arrivals[1].runRoot);
    assert.equal(bothExistedSimultaneously, true);
    assert.equal(existsSync(arrivals[0].runRoot), false);
    assert.equal(existsSync(arrivals[1].runRoot), false);
  });
});

test("launcher reports one actionable setup failure before any stage runs when temp storage cannot be prepared", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const gitEnv = isolatedGitEnvironment(registrationFixtureEnv);
    const currentIgnore = readFileSync(join(root, ".gitignore"), "utf8");
    writeFileSync(join(root, ".gitignore"), `${currentIgnore}.tmp\n`);
    await execFileAsync("git", ["add", ".gitignore"], { cwd: root, env: gitEnv, windowsHide: true });
    await execFileAsync("git", ["commit", "--quiet", "--no-gpg-sign", "-m", "ignore tmp"], { cwd: root, env: gitEnv, windowsHide: true });

    const scratch = mkdtempSync(join(testTempDirectory(), "launcher-temp-setup-fail-"));
    removeFixtureOnPass(t, scratch);
    const stageWitness = join(scratch, "stage-ran.txt");
    const blockedStage = stage("focused", `require('node:fs').writeFileSync(${JSON.stringify(stageWitness)}, 'ran')`);

    const outside = join(scratch, "outside-link");
    mkdirSync(outside);
    symlinkSync(outside, join(root, ".tmp"), process.platform === "win32" ? "junction" : "dir");
    const linkRunDir = await createRun({ root, stages: [blockedStage] }, clearTempOverrides(registrationFixtureEnv));
    const linkResult = await executeRun(linkRunDir, clearTempOverrides(registrationFixtureEnv));
    assert.equal(linkResult.state, "failed");
    assert.equal(linkResult.exitCode, 1);
    assert.match(linkResult.error, /test temporary storage setup failed:.*not a plain directory/u);
    assert.deepEqual(linkResult.stages.map((entry) => entry.state), ["unrun"]);
    assert.equal(existsSync(stageWitness), false);
    assert.deepEqual(readdirSync(outside), []);
    const linkSummary = await summarize(linkRunDir);
    assert.match(linkSummary, /test temporary storage setup failed:/u);
    assert.match(linkSummary, /focused: unrun/u);

    const fileBlocker = join(scratch, "file-blocker");
    writeFileSync(fileBlocker, "blocker");
    for (const invalidUserTemp of [join(fileBlocker, "child"), "relative/temp"]) {
      const env = {
        ...clearTempOverrides(registrationFixtureEnv),
        TERMAL_TEST_USER_TEMP: invalidUserTemp,
      };
      const runDir = await createRun({ root, stages: [blockedStage] }, env);
      const result = await executeRun(runDir, env);
      assert.equal(result.state, "failed");
      assert.equal(result.exitCode, 1);
      assert.match(result.error, /test temporary storage setup failed:/u);
      assert.deepEqual(result.stages.map((entry) => entry.state), ["unrun"]);
      assert.equal(existsSync(stageWitness), false);
    }
  });
});

test("launcher retains its run root on stage failure and preserves caller-owned TERMAL_TEST_RUN_ROOT", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const scratch = mkdtempSync(join(testTempDirectory(), "launcher-temp-retention-"));
    removeFixtureOnPass(t, scratch);
    const recordedRunRoot = join(scratch, "failed-run-root.txt");
    const env = clearTempOverrides(registrationFixtureEnv);
    const failedRunDir = await createRun({
      root,
      stages: [stage("focused", `
        const fs = require('node:fs');
        const path = require('node:path');
        fs.writeFileSync(path.join(process.env.TEMP, 'failure-evidence.txt'), 'keep');
        fs.writeFileSync(${JSON.stringify(recordedRunRoot)}, process.env.TERMAL_TEST_RUN_ROOT);
        process.exit(1);
      `)],
    }, env);
    const failedResult = await executeRun(failedRunDir, env);
    assert.equal(failedResult.state, "failed");
    const failedRunRoot = readFileSync(recordedRunRoot, "utf8");
    assert.equal(existsSync(join(failedRunRoot, "failure-evidence.txt")), true);

    const callerUserTemp = join(scratch, "caller-temp");
    const callerRunRoot = join(callerUserTemp, "termal", "tests", "run-caller-kept");
    const callerEnv = {
      ...clearTempOverrides(registrationFixtureEnv),
      TERMAL_TEST_USER_TEMP: callerUserTemp,
      TERMAL_TEST_RUN_ROOT: callerRunRoot,
    };
    const callerRunDir = await createRun({
      root,
      stages: [stage("focused", `
        const assert = require('node:assert/strict');
        assert.equal(process.env.TERMAL_TEST_RUN_ROOT, ${JSON.stringify(callerRunRoot)});
        assert.equal(process.env.TEMP, ${JSON.stringify(callerRunRoot)});
      `)],
    }, callerEnv);
    const callerResult = await executeRun(callerRunDir, callerEnv);
    assert.equal(callerResult.state, "passed", callerResult.error);
    assert.equal(existsSync(callerRunRoot), true);
    assert.deepEqual(readdirSync(callerRunRoot), []);
  });
});

test("launcher removes empty owned run root when preflight fails before any stage starts", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const scratch = mkdtempSync(join(testTempDirectory(), "launcher-empty-preflight-"));
    removeFixtureOnPass(t, scratch);
    const userTemp = join(scratch, "temp");
    const env = {
      ...clearTempOverrides(registrationFixtureEnv),
      TERMAL_TEST_USER_TEMP: userTemp,
    };
    const runDir = await createRun({
      root,
      prerequisiteFiles: [join(root, "does-not-exist.txt")],
      stages: [stage("focused", "process.exit(0)")],
    }, env);
    const result = await executeRun(runDir, env);
    assert.equal(result.state, "failed");
    assert.deepEqual(result.stages.map((entry) => entry.state), ["unrun"]);
    assert.deepEqual(readdirSync(join(userTemp, "termal", "tests")), []);
  });
});

test("launcher rejects over-budget Windows Rust temp paths once before any stage starts", {
  skip: process.platform !== "win32",
}, async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const scratch = mkdtempSync(join(testTempDirectory(), "launcher-win-budget-"));
    removeFixtureOnPass(t, scratch);
    const longTemp = join(scratch, "x".repeat(48));
    const witness = join(scratch, "stage-ran.txt");
    const env = {
      ...clearTempOverrides(registrationFixtureEnv),
      TERMAL_TEST_USER_TEMP: longTemp,
    };
    const runDir = await createRun({
      root,
      full: true,
      needsCargo: true,
      stages: [stage("rust-tests", `require('node:fs').writeFileSync(${JSON.stringify(witness)}, 'ran')`)],
    }, env);
    const result = await executeRun(runDir, env);
    assert.equal(result.state, "failed");
    assert.equal(result.exitCode, 1);
    assert.match(result.error, /test temporary storage setup failed:.*Windows Rust fixture directory budget exceeded/u);
    assert.deepEqual(result.stages.map((entry) => entry.state), ["unrun"]);
    assert.equal(existsSync(witness), false);

    // Focused `cargo test` is refused before starting; focused `cargo build`
    // does not run Rust test fixtures and is allowed.
    const cargoStub = join(scratch, "cargo.exe");
    writeNodeStandIn(cargoStub);
    const cargoTestRunDir = await createRun({
      root,
      stages: [{ name: "focused", command: cargoStub, args: ["test", "--bin", "termal"] }],
    }, env);
    const cargoTestResult = await executeRun(cargoTestRunDir, env);
    assert.equal(cargoTestResult.state, "failed");
    assert.match(cargoTestResult.error, /Windows Rust fixture directory budget exceeded/u);
    assert.deepEqual(cargoTestResult.stages.map((entry) => entry.state), ["unrun"]);

    const buildRunDir = await createRun({
      root,
      stages: [{ name: "focused", command: cargoStub, args: ["-e", "process.exit(0)", "build"] }],
    }, env);
    const buildResult = await executeRun(buildRunDir, env);
    assert.equal(buildResult.state, "passed", buildResult.error);
  });
});

test("launcher rejects over-budget WSL Windows Cargo interop temp paths once before any stage starts", {
  skip: process.platform !== "linux",
}, async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const scratch = mkdtempSync(join(testTempDirectory(), "launcher-wsl-budget-"));
    removeFixtureOnPass(t, scratch);
    const shimDir = join(scratch, "shims");
    mkdirSync(shimDir, { recursive: true });
    const capturedEnvFile = join(scratch, "cargo-exe-env.json");
    const envDumpScript = join(scratch, "dump-env.cjs");
    writeFileSync(
      envDumpScript,
      `require("node:fs").writeFileSync(${JSON.stringify(capturedEnvFile)}, JSON.stringify({
        userTemp: process.env.TERMAL_TEST_USER_TEMP,
        runRoot: process.env.TERMAL_TEST_RUN_ROOT,
        temp: process.env.TEMP,
        tmp: process.env.TMP,
        tmpdir: process.env.TMPDIR,
        nodeCache: process.env.NODE_COMPILE_CACHE,
        wslenv: process.env.WSLENV,
      }));\n`,
    );
    for (const [name, body] of [
      ["cargo", 'if [ "$1" = "--version" ]; then echo "cargo 1.85.0"; fi; exit 0'],
      ["cargo.exe", [
        'if [ "$1" = "--version" ]; then echo "cargo 1.85.0"; exit 0; fi',
        `NODE_DISABLE_COMPILE_CACHE=1 exec ${JSON.stringify(process.execPath)} ${JSON.stringify(envDumpScript)}`,
      ].join("\n")],
      ["wslpath", 'if [ "${TERMAL_TEST_FAIL_WSLPATH:-}" = "1" ]; then exit 99; fi\nprintf "%s\\n" "$TERMAL_TEST_FAKE_WIN_PATH"'],
    ]) {
      const shimPath = join(shimDir, name);
      writeFileSync(shimPath, `#!/bin/sh\n${body}\n`);
      chmodSync(shimPath, 0o755);
    }
    const witness = join(scratch, "stage-ran.txt");
    const overBudgetEnv = {
      ...clearTempOverrides(registrationFixtureEnv),
      WSL_INTEROP: "1",
      TERMAL_TEST_CARGO: "cargo.exe",
      TERMAL_TEST_USER_TEMP: join(scratch, "wsl-temp"),
      TERMAL_TEST_FAKE_WIN_PATH: `C:\\${"a".repeat(48)}\\termal\\tests`,
      PATH: `${shimDir}:${registrationFixtureEnv.PATH ?? ""}`,
    };
    const runDir = await createRun({
      root,
      full: true,
      needsCargo: true,
      stages: [stage("rust-tests", `require('node:fs').writeFileSync(${JSON.stringify(witness)}, 'ran')`)],
    }, overBudgetEnv);
    const result = await executeRun(runDir, overBudgetEnv);
    assert.equal(result.state, "failed");
    assert.equal(result.exitCode, 1);
    assert.match(result.error, /test temporary storage setup failed:.*Windows Rust fixture directory budget exceeded/u);
    assert.deepEqual(result.stages.map((entry) => entry.state), ["unrun"]);
    assert.equal(existsSync(witness), false);

    // Focused `cargo.exe test` after a passing preflight receives translated
    // Windows temp paths and matching WSLENV entries.
    const directEnv = {
      ...clearTempOverrides(registrationFixtureEnv),
      WSL_INTEROP: "1",
      WSLENV: "FOO/p:TEMP/u:BAR",
      TERMAL_TEST_USER_TEMP: join(scratch, "wsl-direct-temp"),
      TERMAL_TEST_FAKE_WIN_PATH: "C:\\t\\termal\\tests",
      PATH: `${shimDir}:${registrationFixtureEnv.PATH ?? ""}`,
    };
    const directRunDir = await createRun({
      root,
      stages: [{ name: "focused", command: join(shimDir, "cargo.exe"), args: ["test", "--bin", "termal"] }],
    }, directEnv);
    const directResult = await executeRun(directRunDir, directEnv);
    assert.equal(directResult.state, "passed", directResult.error);
    const captured = JSON.parse(readFileSync(capturedEnvFile, "utf8"));
    assert.equal(captured.userTemp, "C:\\t");
    assert.match(captured.runRoot, /^C:\\t\\termal\\tests\\run-/u);
    assert.equal(captured.temp, captured.runRoot);
    assert.equal(captured.tmp, captured.runRoot);
    assert.equal(captured.tmpdir, captured.runRoot);
    assert.equal(captured.nodeCache, "C:\\t\\termal\\node-compile-cache");
    assert.equal(
      captured.wslenv,
      "FOO/p:BAR:TERMAL_TEST_USER_TEMP:TERMAL_TEST_RUN_ROOT:TEMP:TMP:TMPDIR:NODE_COMPILE_CACHE",
    );

    // When `needsCargo` resolves native Linux `cargo` with TERMAL_TEST_CARGO
    // unset (even when `cargo.exe` is also on PATH), no false Windows budget
    // refusal occurs.
    const nativeCargoEnv = {
      ...clearTempOverrides(registrationFixtureEnv),
      WSL_INTEROP: "1",
      TERMAL_TEST_USER_TEMP: join(scratch, "wsl-native-cargo"),
      TERMAL_TEST_FAIL_WSLPATH: "1",
      PATH: `${shimDir}:${registrationFixtureEnv.PATH ?? ""}`,
    };
    const nativeRunDir = await createRun({
      root,
      needsCargo: true,
      stages: [{ name: "rust-tests", command: "/bin/sh", args: ["-c", "exit 0"] }],
    }, nativeCargoEnv);
    const nativeResult = await executeRun(nativeRunDir, nativeCargoEnv);
    assert.equal(nativeResult.state, "passed", nativeResult.error);
  });
});
});
