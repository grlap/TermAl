// Exercises repository-local temp isolation for the test launcher.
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
import { testTempDirectory, WINDOWS_FIXTURE_DIRECTORY_BUDGET } from "./test-temp-root.mjs";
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
  repositoryAt,
  shortWindowsFixtureParent,
  shortWindowsRepository,
  sourceMetadataRepository,
  stage,
  untilFileExistsSource,
  workerExit,
  writeDiskCapacityFixture,
  writeNodeStandIn,
} from "./test-launcher-test-fixtures.mjs";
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

function prependWindowsPathEnv(sourceEnv, dir) {
  const env = { ...sourceEnv };
  let inheritedPath = "";
  for (const key of Object.keys(env)) {
    if (key.toUpperCase() === "PATH") {
      if (!inheritedPath && typeof env[key] === "string" && env[key].length > 0) {
        inheritedPath = env[key];
      }
      delete env[key];
    }
  }
  env.PATH = inheritedPath ? `${dir};${inheritedPath}` : dir;
  return env;
}

describe("launcher-dart-and-temp", { concurrency: 4 }, () => {
test("prependWindowsPathEnv preserves mixed-case Path into one PATH key without empty segments", () => {
  const mixed = prependWindowsPathEnv({ Path: "C:\\Windows\\System32;C:\\Git\\bin", OTHER: "1" }, "C:\\repo\\scripts");
  assert.deepEqual(Object.keys(mixed).filter((key) => key.toUpperCase() === "PATH"), ["PATH"]);
  assert.equal(mixed.PATH, "C:\\repo\\scripts;C:\\Windows\\System32;C:\\Git\\bin");
  assert.equal(mixed.OTHER, "1");

  const multi = prependWindowsPathEnv({ path: "", Path: "C:\\Tools", PATH: "" }, "C:\\repo\\scripts");
  assert.deepEqual(Object.keys(multi).filter((key) => key.toUpperCase() === "PATH"), ["PATH"]);
  assert.equal(multi.PATH, "C:\\repo\\scripts;C:\\Tools");

  const empty = prependWindowsPathEnv({ Path: "" }, "C:\\repo\\scripts");
  assert.deepEqual(Object.keys(empty).filter((key) => key.toUpperCase() === "PATH"), ["PATH"]);
  assert.equal(empty.PATH, "C:\\repo\\scripts");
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
  await shortWindowsRepository(t, async (root, registrationFixtureEnv) => {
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
    assert.match(result.error, /test temporary storage setup failed:.*Windows Rust fixture directory budget exceeded \(/u);
    assert.match(result.error, /TERMAL_TEST_USER_TEMP/u);
    assert.doesNotMatch(result.error, /for repository-local fixtures/u);
    assert.deepEqual(result.stages.map((entry) => entry.state), ["unrun"]);
    assert.equal(existsSync(witness), false);

    // Focused `cargo test` is refused before starting; focused `cargo build`
    // does not run Rust test fixtures and is allowed.
    writeFileSync(join(root, "Cargo.toml"), "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n");
    const cargoStub = join(scratch, "cargo.exe");
    writeNodeStandIn(cargoStub);
    const cargoTestRunDir = await createRun({
      root,
      stages: [{ name: "focused", command: cargoStub, args: ["test", "--bin", "termal"] }],
    }, env);
    const cargoTestResult = await executeRun(cargoTestRunDir, env);
    assert.equal(cargoTestResult.state, "failed");
    assert.match(cargoTestResult.error, /Windows Rust fixture directory budget exceeded \(/u);
    assert.match(cargoTestResult.error, /TERMAL_TEST_USER_TEMP/u);
    assert.doesNotMatch(cargoTestResult.error, /for repository-local fixtures/u);
    assert.deepEqual(cargoTestResult.stages.map((entry) => entry.state), ["unrun"]);

    const buildRunDir = await createRun({
      root,
      stages: [{ name: "focused", command: cargoStub, args: ["-e", "process.exit(0)", "build"] }],
    }, env);
    const buildResult = await executeRun(buildRunDir, env);
    assert.equal(buildResult.state, "passed", buildResult.error);
  });
});

test("launcher refuses a native Windows Rust run before any stage starts when checkout .tmp is 68 bytes even with short user temp", {
  skip: process.platform !== "win32",
}, async (t) => {
  const shortParentBase = shortWindowsFixtureParent(Buffer.byteLength("\\bXXXXXX\\ooo\\.tmp", "utf8"));
  const shortParent = mkdtempSync(join(shortParentBase, "b"));
  removeFixtureOnPass(t, shortParent);
  const canonicalParent = fs.realpathSync.native(shortParent).replace(/^\\\\\?\\UNC\\/, "\\\\").replace(/^\\\\\?\\/, "");
  const repoPadBytes =
    WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength("\\.tmp", "utf8") - Buffer.byteLength(canonicalParent, "utf8") - 1;
  const candidateTemps = [
    process.env.TERMAL_TEST_USER_TEMP,
    join(canonicalParent, "t"),
  ].filter(Boolean);
  const shortTemp = candidateTemps.find((dir) => {
    try {
      const base = existsSync(dir)
        ? fs.realpathSync.native(dir).replace(/^\\\\\?\\UNC\\/, "\\\\").replace(/^\\\\\?\\/, "")
        : dir;
      return Buffer.byteLength(join(base, "termal", "tests", "run-XXXXXX"), "utf8") <= WINDOWS_FIXTURE_DIRECTORY_BUDGET;
    } catch {
      return false;
    }
  });
  if (repoPadBytes < 2 || !shortTemp) {
    t.skip(`native Windows 67/68-byte checkout check needs a shorter plain parent or user temp (parent=${canonicalParent})`);
    return;
  }

  const exactRoot = join(canonicalParent, "e".repeat(repoPadBytes));
  const overRoot = join(canonicalParent, "o".repeat(repoPadBytes + 1));
  const shortAlias = join(canonicalParent, "j");
  mkdirSync(exactRoot, { recursive: true });
  mkdirSync(overRoot, { recursive: true });
  const cargoStub = join(shortParent, "cargo.exe");
  writeNodeStandIn(cargoStub);
  const expectedOverBytes = WINDOWS_FIXTURE_DIRECTORY_BUDGET + 1;
  const assertOverRefusal = (result, canonicalExpectedRoot, witnessPath, label) => {
    assert.equal(result.state, "failed", label);
    assert.equal(result.exitCode, 1, label);
    assert.match(result.error, /Windows Rust fixture directory budget exceeded for repository-local fixtures/u, label);
    assert.ok(
      result.error.includes(`${expectedOverBytes} bytes > ${WINDOWS_FIXTURE_DIRECTORY_BUDGET} bytes`),
      `${label}: ${result.error}`,
    );
    assert.ok(result.error.includes(join(canonicalExpectedRoot, ".tmp")), `${label}: ${result.error}`);
    assert.match(result.error, /shallower checkout/u, label);
    assert.deepEqual(result.stages.map((entry) => entry.state), ["unrun"], label);
    assert.equal(existsSync(witnessPath), false, label);
    assert.equal(existsSync(join(canonicalExpectedRoot, ".tmp")), false, label);
  };
  await repositoryAt(t, overRoot, async (root, registrationFixtureEnv) => {
    writeFileSync(join(root, "Cargo.toml"), "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n");
    const overWitness = join(shortParent, "witness-over.txt");
    writeFileSync(join(root, "test"), `require('node:fs').writeFileSync(${JSON.stringify(overWitness)}, 'ran');\n`);
    const env = {
      ...clearTempOverrides(registrationFixtureEnv),
      TERMAL_TEST_USER_TEMP: shortTemp,
    };
    const overRunDir = await createRun({
      root,
      stages: [{ name: "focused", command: cargoStub, args: ["test"] }],
    }, env);
    assertOverRefusal(await executeRun(overRunDir, env), root, overWitness, "direct 68-byte checkout");

    // Short junction alias whose lexical `.tmp` is <= 66 bytes must still fail
    // against its canonical 68-byte target before Cargo starts.
    symlinkSync(root, shortAlias, "junction");
    removeFixtureOnPass(t, shortAlias);
    assert.ok(
      Buffer.byteLength(join(shortAlias, ".tmp"), "utf8") < WINDOWS_FIXTURE_DIRECTORY_BUDGET,
      "short junction alias must be lexically shorter than the 67-byte budget",
    );
    const aliasWitness = join(shortParent, "witness-alias.txt");
    writeFileSync(join(root, "test"), `require('node:fs').writeFileSync(${JSON.stringify(aliasWitness)}, 'ran');\n`);
    const aliasRunDir = await createRun({
      root: shortAlias,
      stages: [{ name: "focused", command: cargoStub, args: ["test"] }],
    }, env);
    assertOverRefusal(await executeRun(aliasRunDir, env), root, aliasWitness, "short junction alias checkout");

    await repositoryAt(t, exactRoot, async (exactCheckout, exactRegistrationEnv) => {
      writeFileSync(join(exactCheckout, "Cargo.toml"), "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n");
      const exactWitness = join(shortParent, "witness-exact.txt");
      writeFileSync(join(exactCheckout, "test"), `require('node:fs').writeFileSync(${JSON.stringify(exactWitness)}, 'ran');\n`);
      const exactEnv = {
        ...clearTempOverrides(exactRegistrationEnv),
        TERMAL_TEST_USER_TEMP: shortTemp,
      };
      const exactRunDir = await createRun({
        root: exactCheckout,
        stages: [{ name: "focused", command: cargoStub, args: ["test"] }],
      }, exactEnv);
      const exactResult = await executeRun(exactRunDir, exactEnv);
      assert.equal(exactResult.state, "passed", exactResult.error);
      assert.equal(existsSync(exactWitness), true);

      // Passing 67-byte checkout targeting the 68-byte checkout via a short
      // junction `--manifest-path` must still be refused before Cargo starts.
      const manifestAliasWitness = join(shortParent, "witness-manifest-alias.txt");
      writeFileSync(join(exactCheckout, "test"), `require('node:fs').writeFileSync(${JSON.stringify(manifestAliasWitness)}, 'ran');\n`);
      const manifestAliasRunDir = await createRun({
        root: exactCheckout,
        stages: [{ name: "focused", command: cargoStub, args: ["test", "--manifest-path", join(shortAlias, "Cargo.toml")] }],
      }, exactEnv);
      assertOverRefusal(
        await executeRun(manifestAliasRunDir, exactEnv),
        root,
        manifestAliasWitness,
        "short junction --manifest-path",
      );

      // Real wrapper entry point (`scripts/test-rust.sh` -> `scripts/test-temp-root.mjs`)
      // validates expanded shell arguments before Cargo starts on Windows even
      // when the outer `-c` command is opaque to launcher preflight.
      const gitBash = [
        process.env.TERMAL_TEST_GIT_BASH,
        process.env.ProgramFiles ? join(process.env.ProgramFiles, "Git", "bin", "bash.exe") : null,
        "C:\\Program Files\\Git\\bin\\bash.exe",
        "C:\\Program Files (x86)\\Git\\bin\\bash.exe",
      ].find((candidate) => candidate && existsSync(candidate));
      assert.ok(gitBash, "Git Bash is required for native Windows wrapper proof");
      const installWrapperFixture = (checkoutDir) => {
        mkdirSync(join(checkoutDir, "scripts"), { recursive: true });
        for (const file of ["test-rust.sh", "test-temp-root.mjs", "windows-fixture-directory-budget.json", "git-environment.mjs"]) {
          copyFileSync(join(projectRoot, "scripts", file), join(checkoutDir, "scripts", file));
        }
      };
      installWrapperFixture(exactCheckout);
      installWrapperFixture(root);

      // Literal single-command
      // `bash.exe --noprofile --norc -o physical -c "MSYS2_ARG_CONV_EXCL=* exec -- cargo.exe test --bin termal"`
      // enters the shared direct Cargo preflight path: refused before Cargo
      // starts at 68 bytes (`unrun`, witness absent) and allowed to start at
      // 67 bytes (witness present).
      const shellCargoOverWitness = join(shortParent, "witness-shell-cargo-over.txt");
      writeFileSync(
        join(root, "test"),
        `require('node:fs').writeFileSync(${JSON.stringify(shellCargoOverWitness)}, 'ran');\n`,
      );
      const shellCargoOverEnv = prependWindowsPathEnv(env, shortParent);
      const shellCargoOverRunDir = await createRun({
        root,
        stages: [{
          name: "focused",
          command: gitBash,
          args: ["--noprofile", "--norc", "-o", "physical", "-c", "MSYS2_ARG_CONV_EXCL=* exec -- cargo.exe test --bin termal"],
        }],
      }, shellCargoOverEnv);
      assertOverRefusal(
        await executeRun(shellCargoOverRunDir, shellCargoOverEnv),
        root,
        shellCargoOverWitness,
        "literal shell --noprofile --norc -o physical MSYS2_ARG_CONV_EXCL=* exec -- cargo.exe 68-byte checkout",
      );

      const shellCargoExactWitness = join(shortParent, "witness-shell-cargo-exact.txt");
      writeFileSync(
        join(exactCheckout, "test"),
        `require('node:fs').writeFileSync(${JSON.stringify(shellCargoExactWitness)}, 'ran');\n`,
      );
      const shellCargoExactEnv = prependWindowsPathEnv(exactEnv, shortParent);
      const shellCargoExactRunDir = await createRun({
        root: exactCheckout,
        stages: [{
          name: "focused",
          command: gitBash,
          args: ["--noprofile", "--norc", "-o", "physical", "-c", "MSYS2_ARG_CONV_EXCL=* exec -- cargo.exe test --bin termal"],
        }],
      }, shellCargoExactEnv);
      const shellCargoExactResult = await executeRun(shellCargoExactRunDir, shellCargoExactEnv);
      assert.equal(shellCargoExactResult.state, "passed", shellCargoExactResult.error);
      assert.equal(existsSync(shellCargoExactWitness), true, "literal shell --noprofile --norc -o physical MSYS2_ARG_CONV_EXCL=* exec -- cargo.exe 67-byte checkout must start Cargo");

      // Renamed TERMAL_TEST_CARGO (`cargo-pinned.exe`) through opaque wrapper
      // shell still enforces the 67-byte repository budget before Cargo starts
      // and writes no Cargo exit receipt on refusal. Pass TERMAL_RUST_EXIT_FILE
      // inside the shell command (after launcher env filtering) and pair it
      // with a non-zero positive control on the exact same command path.
      const pinnedCargoStub = join(shortParent, "cargo-pinned.exe");
      copyFileSync(process.execPath, pinnedCargoStub);
      const pinnedWitness = join(shortParent, "witness-pinned-over.txt");
      const pinnedExitFile = join(shortParent, "pinned-exit-over.txt");
      writeFileSync(join(exactCheckout, "test"), `require('node:fs').writeFileSync(${JSON.stringify(pinnedWitness)}, 'ran');\n`);
      const pinnedOverEnv = {
        ...exactEnv,
        TERMAL_TEST_CARGO: pinnedCargoStub,
        PINNED_EXIT_FILE: pinnedExitFile,
        MANIFEST_ARG: `--manifest-path=${join(root, "Cargo.toml")}`,
      };
      const pinnedOverRunDir = await createRun({
        root: exactCheckout,
        stages: [{ name: "focused", command: gitBash, args: ["-c", 'export TERMAL_RUST_EXIT_FILE="$PINNED_EXIT_FILE"; exec scripts/test-rust.sh "$MANIFEST_ARG"'] }],
      }, pinnedOverEnv);
      const pinnedOverResult = await executeRun(pinnedOverRunDir, pinnedOverEnv);
      assert.equal(pinnedOverResult.state, "failed");
      assert.equal(existsSync(pinnedWitness), false, "renamed Cargo stub must not start on over-budget checkout");
      assert.equal(existsSync(pinnedExitFile), false, "refused wrapper setup must not write Cargo exit receipt");
      const pinnedOverLog = readFileSync(logPath(pinnedOverRunDir, pinnedOverResult.stages[0]), "utf8");
      assert.match(pinnedOverLog, /Windows Rust fixture directory budget exceeded for repository-local fixtures/u);
      assert.ok(pinnedOverLog.includes(`${expectedOverBytes} bytes > ${WINDOWS_FIXTURE_DIRECTORY_BUDGET} bytes`), pinnedOverLog);
      assert.ok(pinnedOverLog.includes(join(root, ".tmp")), pinnedOverLog);
      assert.match(pinnedOverLog, /shallower checkout/u);

      const pinnedControlWitness = join(shortParent, "witness-pinned-control.txt");
      const pinnedControlExitFile = join(shortParent, "pinned-exit-control.txt");
      writeFileSync(
        join(exactCheckout, "test"),
        `require('node:fs').writeFileSync(${JSON.stringify(pinnedControlWitness)}, 'ran'); process.exit(7);\n`,
      );
      const pinnedControlEnv = {
        ...exactEnv,
        TERMAL_TEST_CARGO: pinnedCargoStub,
        PINNED_EXIT_FILE: pinnedControlExitFile,
        MANIFEST_ARG: `--manifest-path=${join(exactCheckout, "Cargo.toml")}`,
      };
      const pinnedControlRunDir = await createRun({
        root: exactCheckout,
        stages: [{ name: "focused", command: gitBash, args: ["-c", 'export TERMAL_RUST_EXIT_FILE="$PINNED_EXIT_FILE"; exec scripts/test-rust.sh "$MANIFEST_ARG"'] }],
      }, pinnedControlEnv);
      const pinnedControlResult = await executeRun(pinnedControlRunDir, pinnedControlEnv);
      assert.equal(pinnedControlResult.state, "failed");
      assert.equal(pinnedControlResult.stages[0].code, 7);
      assert.equal(existsSync(pinnedControlWitness), true, "at-budget control must start renamed Cargo stub");
      assert.equal(
        readFileSync(pinnedControlExitFile, "utf8").trim(),
        "7",
        "non-zero Cargo exit on the same wrapper path must write the exact receipt",
      );

      // The gate's own Rust stage, exactly as a full run requests it
      // (`requiredStages`), is checked from its declared plan: refused before
      // any stage starts at 68 bytes (`unrun`, witness absent) and started at
      // 67 bytes (witness present).
      const declaredEnv = (base) => ({ ...base, TERMAL_TEST_CARGO: cargoStub, TERMAL_TEST_GIT_BASH: gitBash });
      const declaredRustStage = (base) =>
        requiredStages(process.platform, declaredEnv(base)).find(({ name }) => name === "rust-tests");
      const declaredOverWitness = join(shortParent, "witness-declared-over.txt");
      writeFileSync(join(root, "test"), `require('node:fs').writeFileSync(${JSON.stringify(declaredOverWitness)}, 'ran');\n`);
      const declaredOverRunDir = await createRun({ root, stages: [declaredRustStage(env)] }, declaredEnv(env));
      assertOverRefusal(
        await executeRun(declaredOverRunDir, declaredEnv(env)),
        root,
        declaredOverWitness,
        "declared rust-tests stage 68-byte checkout",
      );

      const declaredExactWitness = join(shortParent, "witness-declared-exact.txt");
      writeFileSync(
        join(exactCheckout, "test"),
        `require('node:fs').writeFileSync(${JSON.stringify(declaredExactWitness)}, 'ran');\n`,
      );
      const declaredExactRunDir = await createRun({
        root: exactCheckout,
        stages: [declaredRustStage(exactEnv)],
      }, declaredEnv(exactEnv));
      const declaredExactResult = await executeRun(declaredExactRunDir, declaredEnv(exactEnv));
      assert.equal(declaredExactResult.state, "passed", declaredExactResult.error);
      assert.equal(existsSync(declaredExactWitness), true, "declared rust-tests stage must start Cargo in a 67-byte checkout");

      // Bare `test-rust.sh` invoked via `bash -c 'exec test-rust.sh'` resolves
      // through `PATH`: launching from the 68-byte checkout with the 67-byte
      // checkout's `scripts` first on `PATH` passes (and writes the exact exit
      // receipt when `TERMAL_RUST_EXIT_FILE` is exported inside the stage on a
      // controlled non-zero Cargo exit), whereas launching from the 67-byte
      // checkout with the 68-byte checkout's `scripts` first on `PATH` is
      // refused by `runInTestTemp` before Cargo starts with no exit receipt.
      // Explicitly move the inherited path into mixed-case `Path` on a copy of
      // `exactEnv` so the control exercises Windows mixed-case `Path` folding
      // independently of the host process's environment key casing.
      const exactEnvMixedPath = { ...exactEnv };
      let inheritedExactPath = "";
      for (const key of Object.keys(exactEnvMixedPath)) {
        if (key.toUpperCase() === "PATH") {
          if (!inheritedExactPath && typeof exactEnvMixedPath[key] === "string" && exactEnvMixedPath[key].length > 0) {
            inheritedExactPath = exactEnvMixedPath[key];
          }
          delete exactEnvMixedPath[key];
        }
      }
      exactEnvMixedPath.Path = inheritedExactPath;

      const barePathExactWitness = join(shortParent, "witness-bare-path-exact.txt");
      writeFileSync(
        join(exactCheckout, "test"),
        `require('node:fs').writeFileSync(${JSON.stringify(barePathExactWitness)}, 'ran');\n`,
      );
      const barePathExactEnv = {
        ...prependWindowsPathEnv(exactEnvMixedPath, join(exactCheckout, "scripts")),
        TERMAL_TEST_CARGO: cargoStub,
      };
      assert.deepEqual(Object.keys(barePathExactEnv).filter((key) => key.toUpperCase() === "PATH"), ["PATH"]);
      const barePathExactRunDir = await createRun({
        root,
        stages: [{ name: "focused", command: gitBash, args: ["-c", "exec test-rust.sh"] }],
      }, barePathExactEnv);
      const barePathExactResult = await executeRun(barePathExactRunDir, barePathExactEnv);
      assert.equal(barePathExactResult.state, "passed", barePathExactResult.error);
      assert.equal(existsSync(barePathExactWitness), true);

      const barePathControlWitness = join(shortParent, "witness-bare-path-control.txt");
      const barePathControlExitFile = join(shortParent, "bare-path-control-exit.txt");
      writeFileSync(
        join(exactCheckout, "test"),
        `require('node:fs').writeFileSync(${JSON.stringify(barePathControlWitness)}, 'ran'); process.exit(7);\n`,
      );
      const barePathControlEnv = {
        ...prependWindowsPathEnv(exactEnvMixedPath, join(exactCheckout, "scripts")),
        TERMAL_TEST_CARGO: pinnedCargoStub,
        BARE_EXIT_FILE: barePathControlExitFile,
      };
      const barePathControlRunDir = await createRun({
        root,
        stages: [{ name: "focused", command: gitBash, args: ["-c", 'export TERMAL_RUST_EXIT_FILE="$BARE_EXIT_FILE"; exec test-rust.sh'] }],
      }, barePathControlEnv);
      const barePathControlResult = await executeRun(barePathControlRunDir, barePathControlEnv);
      assert.equal(barePathControlResult.state, "failed");
      assert.equal(barePathControlResult.stages[0].code, 7);
      assert.equal(existsSync(barePathControlWitness), true);
      assert.equal(
        readFileSync(barePathControlExitFile, "utf8").trim(),
        "7",
        "bare PATH-resolved 67-byte wrapper control must write exact non-zero exit receipt",
      );

      const barePathOverWitness = join(shortParent, "witness-bare-path-over.txt");
      const barePathOverExitFile = join(shortParent, "bare-path-over-exit.txt");
      writeFileSync(
        join(root, "test"),
        `require('node:fs').writeFileSync(${JSON.stringify(barePathOverWitness)}, 'ran');\n`,
      );
      const barePathOverEnv = {
        ...prependWindowsPathEnv(exactEnvMixedPath, join(root, "scripts")),
        TERMAL_TEST_CARGO: cargoStub,
        BARE_EXIT_FILE: barePathOverExitFile,
      };
      const barePathOverRunDir = await createRun({
        root: exactCheckout,
        stages: [{ name: "focused", command: gitBash, args: ["-c", 'export TERMAL_RUST_EXIT_FILE="$BARE_EXIT_FILE"; exec test-rust.sh'] }],
      }, barePathOverEnv);
      const barePathOverResult = await executeRun(barePathOverRunDir, barePathOverEnv);
      assert.equal(barePathOverResult.state, "failed");
      assert.equal(existsSync(barePathOverWitness), false);
      assert.equal(existsSync(barePathOverExitFile), false);
      const barePathOverLog = readFileSync(logPath(barePathOverRunDir, barePathOverResult.stages[0]), "utf8");
      assert.match(barePathOverLog, /Windows Rust fixture directory budget exceeded for repository-local fixtures/u);
      assert.ok(barePathOverLog.includes(`${expectedOverBytes} bytes > ${WINDOWS_FIXTURE_DIRECTORY_BUDGET} bytes`), barePathOverLog);
      assert.ok(barePathOverLog.includes(join(root, ".tmp")), barePathOverLog);
      assert.match(barePathOverLog, /shallower checkout/u);

      // Bare script-file operand (`bash.exe test-rust.sh` with no local
      // `test-rust.sh` in the working directory) searches `PATH`: 67-byte
      // `scripts` on `PATH` runs Cargo, while 68-byte `scripts` on `PATH`
      // refuses before Cargo starts with the repository-local budget diagnostic
      // and canonical `.tmp` path.
      const bareScriptExactWitness = join(shortParent, "witness-bare-script-exact.txt");
      writeFileSync(
        join(exactCheckout, "test"),
        `require('node:fs').writeFileSync(${JSON.stringify(bareScriptExactWitness)}, 'ran');\n`,
      );
      const bareScriptExactRunDir = await createRun({
        root,
        stages: [{ name: "focused", command: gitBash, args: ["test-rust.sh"] }],
      }, barePathExactEnv);
      const bareScriptExactResult = await executeRun(bareScriptExactRunDir, barePathExactEnv);
      assert.equal(bareScriptExactResult.state, "passed", bareScriptExactResult.error);
      assert.equal(existsSync(bareScriptExactWitness), true);

      const bareScriptOverWitness = join(shortParent, "witness-bare-script-over.txt");
      writeFileSync(
        join(root, "test"),
        `require('node:fs').writeFileSync(${JSON.stringify(bareScriptOverWitness)}, 'ran');\n`,
      );
      const bareScriptOverRunDir = await createRun({
        root: exactCheckout,
        stages: [{ name: "focused", command: gitBash, args: ["test-rust.sh"] }],
      }, barePathOverEnv);
      const bareScriptOverResult = await executeRun(bareScriptOverRunDir, barePathOverEnv);
      assert.equal(bareScriptOverResult.state, "failed");
      assert.equal(existsSync(bareScriptOverWitness), false);
      const bareScriptOverLog = readFileSync(logPath(bareScriptOverRunDir, bareScriptOverResult.stages[0]), "utf8");
      assert.match(bareScriptOverLog, /Windows Rust fixture directory budget exceeded for repository-local fixtures/u);
      assert.ok(bareScriptOverLog.includes(`${expectedOverBytes} bytes > ${WINDOWS_FIXTURE_DIRECTORY_BUDGET} bytes`), bareScriptOverLog);
      assert.ok(bareScriptOverLog.includes(join(root, ".tmp")), bareScriptOverLog);
      assert.match(bareScriptOverLog, /shallower checkout/u);

      // Compile-only `--no-run` (before `--`, including Bash brace expansion
      // `--{no-run,quiet}`) through opaque wrapper shell bypasses BOTH repository
      // and wrapper temp runtime checks and starts Cargo with the expanded argv,
      // whereas libtest `-- --no-run` is refused with the 67-byte budget diagnostic.
      const noRunWitness = join(shortParent, "witness-opaque-norun.json");
      writeFileSync(
        join(root, "test"),
        `require('node:fs').writeFileSync(${JSON.stringify(noRunWitness)}, JSON.stringify(process.argv.slice(2)));\n`,
      );
      const overWrapperTemp = join(shortParent, "u".repeat(48));
      const noRunOpaqueEnv = {
        ...clearTempOverrides(registrationFixtureEnv),
        TERMAL_TEST_USER_TEMP: overWrapperTemp,
        TERMAL_TEST_CARGO: pinnedCargoStub,
      };
      const noRunOpaqueDir = await createRun({
        root,
        stages: [{ name: "focused", command: gitBash, args: ["-c", "exec scripts/test-rust.sh --{no-run,quiet}"] }],
      }, noRunOpaqueEnv);
      const noRunOpaqueResult = await executeRun(noRunOpaqueDir, noRunOpaqueEnv);
      assert.equal(noRunOpaqueResult.state, "passed", noRunOpaqueResult.error);
      assert.equal(existsSync(noRunWitness), true, "opaque wrapper --no-run must start Cargo stub even with deep checkout and temp");
      assert.deepEqual(
        JSON.parse(readFileSync(noRunWitness, "utf8")),
        ["--no-run", "--quiet"],
        "Bash brace expansion must reach the Cargo stub as expanded argv",
      );

      const libtestWitness = join(shortParent, "witness-libtest-norun.txt");
      writeFileSync(join(root, "test"), `require('node:fs').writeFileSync(${JSON.stringify(libtestWitness)}, 'ran');\n`);
      const libtestNoRunEnv = {
        ...exactEnv,
        TERMAL_TEST_CARGO: pinnedCargoStub,
        EXTRA_FLAG: "--no-run",
      };
      const libtestNoRunDir = await createRun({
        root,
        stages: [{ name: "focused", command: gitBash, args: ["-c", 'exec scripts/test-rust.sh -- "$EXTRA_FLAG"'] }],
      }, libtestNoRunEnv);
      const libtestNoRunResult = await executeRun(libtestNoRunDir, libtestNoRunEnv);
      assert.equal(libtestNoRunResult.state, "failed");
      assert.equal(existsSync(libtestWitness), false, "libtest -- --no-run must be refused before Cargo starts");
      const libtestLog = readFileSync(logPath(libtestNoRunDir, libtestNoRunResult.stages[0]), "utf8");
      assert.match(libtestLog, /Windows Rust fixture directory budget exceeded for repository-local fixtures/u);
      assert.ok(libtestLog.includes(`${expectedOverBytes} bytes > ${WINDOWS_FIXTURE_DIRECTORY_BUDGET} bytes`), libtestLog);
      assert.ok(libtestLog.includes(join(root, ".tmp")), libtestLog);
      assert.match(libtestLog, /shallower checkout/u);
    });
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
      ["wslpath", [
        'if [ "${TERMAL_TEST_FAIL_WSLPATH:-}" = "1" ]; then exit 99; fi',
        'if [ "$2" = "$TERMAL_TEST_CANONICAL_ROOT" ]; then printf "C:\\\\r\\n"; exit 0; fi',
        'if [ "$2" = "$TERMAL_TEST_CANONICAL_ROOT/.tmp" ]; then printf "C:\\\\r\\\\.tmp\\n"; exit 0; fi',
        'printf "%s\\n" "$TERMAL_TEST_FAKE_WIN_PATH"',
      ].join("\n")],
    ]) {
      const shimPath = join(shimDir, name);
      writeFileSync(shimPath, `#!/bin/sh\n${body}\n`);
      chmodSync(shimPath, 0o755);
    }
    const canonicalRoot = fs.realpathSync.native(root);
    const witness = join(scratch, "stage-ran.txt");
    const overBudgetEnv = {
      ...clearTempOverrides(registrationFixtureEnv),
      WSL_INTEROP: "1",
      TERMAL_TEST_CARGO: "cargo.exe",
      TERMAL_TEST_USER_TEMP: join(scratch, "wsl-temp"),
      TERMAL_TEST_CANONICAL_ROOT: canonicalRoot,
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
    assert.match(result.error, /test temporary storage setup failed:.*Windows Rust fixture directory budget exceeded \(/u);
    assert.match(result.error, /TERMAL_TEST_USER_TEMP/u);
    assert.doesNotMatch(result.error, /for repository-local fixtures/u);
    assert.deepEqual(result.stages.map((entry) => entry.state), ["unrun"]);
    assert.equal(existsSync(witness), false);

    // Focused `cargo.exe test` after a passing preflight receives translated
    // Windows temp paths and matching WSLENV entries.
    writeFileSync(join(root, "Cargo.toml"), "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n");
    const gitEnv = isolatedGitEnvironment(registrationFixtureEnv);
    execFileSync("git", ["-C", root, "add", "Cargo.toml"], { env: gitEnv });
    execFileSync("git", ["-C", root, "commit", "--quiet", "--no-gpg-sign", "-m", "manifest"], { env: gitEnv });
    const directEnv = {
      ...clearTempOverrides(registrationFixtureEnv),
      WSL_INTEROP: "1",
      WSLENV: "FOO/p:TEMP/u:BAR",
      TERMAL_TEST_USER_TEMP: join(scratch, "wsl-direct-temp"),
      TERMAL_TEST_CANONICAL_ROOT: canonicalRoot,
      TERMAL_TEST_FAKE_WIN_PATH: "C:\\t\\termal\\tests",
      PATH: `${shimDir}:${registrationFixtureEnv.PATH ?? ""}`,
    };
    delete directEnv.NODE_DISABLE_COMPILE_CACHE;
    const directRunDir = await createRun({
      root,
      stages: [{ name: "focused", command: join(shimDir, "cargo.exe"), args: ["test", "--bin", "termal"] }],
    }, directEnv);
    const directResult = await executeRun(directRunDir, directEnv);
    assert.equal(directResult.state, "passed", directResult.error);
    assert.equal(
      existsSync(join(root, "C:\\t\\termal\\node-compile-cache")),
      false,
      "Linux process-owner wrapper must not write Node compile cache into a literal Windows path under stage CWD",
    );
    assert.equal(
      execFileSync(
        "git",
        ["-C", root, "status", "--porcelain", "--untracked-files=all"],
        { encoding: "utf8", env: isolatedGitEnvironment(registrationFixtureEnv) },
      ).trim(),
      "",
      "WSL-interop focused run must leave the fixture repository working tree clean",
    );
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

test("launcher refuses a Windows WSL-interop run before any stage starts when checkout .tmp is 68 bytes even with short user temp", {
  skip: process.platform !== "linux",
}, async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const scratch = mkdtempSync(join(testTempDirectory(), "launcher-wsl-repo-budget-"));
    removeFixtureOnPass(t, scratch);
    const shimDir = join(scratch, "shims");
    mkdirSync(shimDir, { recursive: true });
    for (const [name, body] of [
      ["cargo", 'if [ "$1" = "--version" ]; then echo "cargo 1.85.0"; fi; exit 0'],
      ["cargo.exe", 'if [ "$1" = "--version" ]; then echo "cargo 1.85.0"; fi; exit 0'],
      ["wslpath", [
        'if [ "$1" = "-u" ]; then',
        '  case "$2" in',
        '    "C:\\jtmp"|"C:/jtmp") printf "%s\\n" "$TERMAL_TEST_LINK_TMP_POSIX" ;;',
        '    "C:\\dangling"|"C:/dangling") printf "%s\\n" "$TERMAL_TEST_DANGLING_POSIX" ;;',
        '    "$TERMAL_TEST_WIN_ROOT\\ui") printf "%s\\n" "$TERMAL_TEST_UI_POSIX" ;;',
        '    "$TERMAL_TEST_WIN_ROOT\\.tmp") printf "%s/.tmp\\n" "$TERMAL_TEST_CANONICAL_ROOT" ;;',
        '    "$TERMAL_TEST_WIN_ROOT\\.tmp\\scratch") printf "%s\\n" "$TERMAL_TEST_NESTED_GIT_POSIX" ;;',
        '    "$TERMAL_TEST_EXACT_WIN_ROOT") printf "%s\\n" "$TERMAL_TEST_CANONICAL_ROOT" ;;',
        '    "$TERMAL_TEST_EXACT_WIN_ROOT\\Cargo.toml") printf "%s/Cargo.toml\\n" "$TERMAL_TEST_CANONICAL_ROOT" ;;',
        '    "$TERMAL_TEST_OVER_WIN_ROOT") printf "%s\\n" "$TERMAL_TEST_DEEP_POSIX" ;;',
        '    *) exit 1 ;;',
        '  esac',
        '  exit 0',
        'fi',
        'if [ "$1" != "-w" ]; then exit 2; fi',
        'case "$2" in',
        '  "$TERMAL_TEST_CANONICAL_ROOT") printf "%s\\n" "$TERMAL_TEST_WIN_ROOT" ;;',
        '  "$TERMAL_TEST_CANONICAL_ROOT"/.tmp) printf "%s\\.tmp\\n" "$TERMAL_TEST_WIN_ROOT" ;;',
        '  "$TERMAL_TEST_DEEP_POSIX") printf "%s\\n" "$TERMAL_TEST_OVER_WIN_ROOT" ;;',
        '  "$TERMAL_TEST_DEEP_POSIX"/.tmp) printf "%s\\.tmp\\n" "$TERMAL_TEST_OVER_WIN_ROOT" ;;',
        '  "$TERMAL_TEST_UI_POSIX") printf "%s\\\\ui\\n" "$TERMAL_TEST_OVER_WIN_ROOT" ;;',
        '  "$TERMAL_TEST_NESTED_GIT_POSIX") printf "%s\\\\scratch\\n" "$TERMAL_TEST_OVER_WIN_ROOT" ;;',
        '  "$TERMAL_TEST_LINK_TMP_POSIX") printf "C:\\\\jtmp\\n" ;;',
        '  *) printf "%s\\n" "$TERMAL_TEST_WIN_TESTS" ;;',
        'esac',
      ].join("\n")],
    ]) {
      const shimPath = join(shimDir, name);
      writeFileSync(shimPath, `#!/bin/sh\n${body}\n`);
      chmodSync(shimPath, 0o755);
    }
    writeFileSync(join(root, "Cargo.toml"), "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n");
    const canonicalRoot = fs.realpathSync.native(root);
    const exactWinRoot = `C:\\${"w".repeat(WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength("C:\\\\.tmp", "utf8"))}`;
    const overWinRoot = `C:\\${"w".repeat(WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength("C:\\\\.tmp", "utf8") + 1)}`;
    assert.equal(Buffer.byteLength(`${exactWinRoot}\\.tmp`, "utf8"), WINDOWS_FIXTURE_DIRECTORY_BUDGET);
    assert.equal(Buffer.byteLength(`${overWinRoot}\\.tmp`, "utf8"), WINDOWS_FIXTURE_DIRECTORY_BUDGET + 1);

    const witness = join(scratch, "stage-ran.txt");
    const rustStage = {
      name: "rust-tests",
      command: "/bin/sh",
      args: ["-c", `printf ran > ${JSON.stringify(witness)}`],
    };
    const deepPosixDir = join(scratch, "deep-worktree");
    mkdirSync(deepPosixDir, { recursive: true });
    writeFileSync(join(deepPosixDir, "Cargo.toml"), "[package]\nname = \"deep\"\nversion = \"0.1.0\"\n");
    const canonicalDeepPosix = fs.realpathSync.native(deepPosixDir);
    const linkTmpCheckout = join(scratch, "link-tmp-checkout");
    const linkTmpTarget = join(scratch, "link-tmp-target");
    mkdirSync(linkTmpCheckout, { recursive: true });
    writeFileSync(join(linkTmpCheckout, "Cargo.toml"), "[package]\nname = \"linktmp\"\nversion = \"0.1.0\"\n");
    mkdirSync(linkTmpTarget, { recursive: true });
    symlinkSync(linkTmpTarget, join(linkTmpCheckout, ".tmp"), "dir");
    const canonicalLinkTmpPosix = fs.realpathSync.native(linkTmpCheckout);
    const danglingPosix = join(scratch, "dangling-link");
    symlinkSync(join(scratch, "missing-target"), danglingPosix, "dir");
    const baseEnv = {
      ...clearTempOverrides(registrationFixtureEnv),
      WSL_INTEROP: "1",
      TERMAL_TEST_CARGO: "cargo.exe",
      TERMAL_TEST_USER_TEMP: join(scratch, "short-temp"),
      TERMAL_TEST_CANONICAL_ROOT: canonicalRoot,
      TERMAL_TEST_DEEP_POSIX: canonicalDeepPosix,
      TERMAL_TEST_LINK_TMP_POSIX: canonicalLinkTmpPosix,
      TERMAL_TEST_DANGLING_POSIX: danglingPosix,
      TERMAL_TEST_EXACT_WIN_ROOT: exactWinRoot,
      TERMAL_TEST_OVER_WIN_ROOT: overWinRoot,
      TERMAL_TEST_WIN_TESTS: "C:\\t\\termal\\tests",
      PATH: `${shimDir}:${registrationFixtureEnv.PATH ?? ""}`,
    };

    // 68-byte checkout .tmp fails before any stage starts even when user temp is short.
    const overEnv = { ...baseEnv, TERMAL_TEST_WIN_ROOT: overWinRoot };
    const overRunDir = await createRun({
      root,
      full: true,
      needsCargo: true,
      stages: [rustStage],
    }, overEnv);
    const overResult = await executeRun(overRunDir, overEnv);
    assert.equal(overResult.state, "failed");
    assert.equal(overResult.exitCode, 1);
    assert.match(overResult.error, /Windows Rust fixture directory budget exceeded/u);
    assert.ok(overResult.error.includes(`${overWinRoot}\\.tmp`), overResult.error);
    assert.match(overResult.error, /shallower checkout/u);
    assert.deepEqual(overResult.stages.map((entry) => entry.state), ["unrun"]);
    assert.equal(existsSync(witness), false);
    assert.equal(existsSync(join(root, ".tmp")), false);

    // 67-byte checkout .tmp passes preflight and runs the stage.
    const exactEnv = { ...baseEnv, TERMAL_TEST_WIN_ROOT: exactWinRoot };
    const exactRunDir = await createRun({
      root,
      full: true,
      needsCargo: true,
      stages: [rustStage],
    }, exactEnv);
    const exactResult = await executeRun(exactRunDir, exactEnv);
    assert.equal(exactResult.state, "passed", exactResult.error);
    assert.equal(existsSync(witness), true);

    // Representative end-to-end launcher refusals before any stage starts for
    // both execution paths: direct Windows Cargo targeting a deeper checkout
    // via `--manifest-path`, and bounded shell wrapper execution (`bash -c`).
    // Equivalent argument spellings (drive-relative, rooted, parent-relative,
    // junction, spaced, other-worktree wrapper, global options, and libtest
    // `-- --no-run`) are verified in-process in `scripts/test-temp-root.test.mjs`.
    const cargoExe = join(shimDir, "cargo.exe");
    const focusedCases = [
      {
        label: "cargo test --manifest-path pointing at deeper Windows worktree",
        stage: { name: "focused", command: cargoExe, args: ["test", "--manifest-path", `${overWinRoot}\\Cargo.toml`] },
        env: exactEnv,
        expectedPath: `${overWinRoot}\\.tmp`,
      },
      {
        label: "bash -c exec scripts/test-rust.sh with args",
        stage: { name: "focused", command: "/bin/sh", args: ["-c", "exec scripts/test-rust.sh --bin termal"] },
        env: overEnv,
        expectedPath: `${overWinRoot}\\.tmp`,
      },
    ];
    for (const testCase of focusedCases) {
      const caseRunDir = await createRun({ root, stages: [testCase.stage] }, testCase.env);
      const caseResult = await executeRun(caseRunDir, testCase.env);
      assert.equal(caseResult.state, "failed", testCase.label);
      assert.match(caseResult.error, /Windows Rust fixture directory budget exceeded for repository-local fixtures/u, testCase.label);
      assert.ok(caseResult.error.includes(testCase.expectedPath), `${testCase.label}: ${caseResult.error}`);
      assert.deepEqual(caseResult.stages.map((entry) => entry.state), ["unrun"], testCase.label);
    }

    // Explicit Windows target with a symlinked .tmp is rejected as non-plain.
    const linkTmpDir = await createRun({
      root,
      stages: [{ name: "focused", command: cargoExe, args: ["test", "--manifest-path", "C:\\jtmp\\Cargo.toml"] }],
    }, exactEnv);
    const linkTmpResult = await executeRun(linkTmpDir, exactEnv);
    assert.equal(linkTmpResult.state, "failed");
    assert.match(linkTmpResult.error, /not a plain directory/u);
    assert.deepEqual(linkTmpResult.stages.map((entry) => entry.state), ["unrun"]);

    // Exact 67-byte --manifest-path passes preflight.
    const exactManifestDir = await createRun({
      root,
      stages: [{ name: "focused", command: cargoExe, args: ["test", "--manifest-path", `${exactWinRoot}\\Cargo.toml`] }],
    }, exactEnv);
    const exactManifestResult = await executeRun(exactManifestDir, exactEnv);
    assert.equal(exactManifestResult.state, "passed", exactManifestResult.error);

    // `-C ui` and nested `.git` without Cargo.toml (`.tmp/scratch`) inside a
    // 62-byte checkout must walk upward to the checkout's Cargo.toml and measure
    // the 67-byte checkout `.tmp` (not the over-budget subdirectory mapping),
    // and must refuse when the enclosing checkout itself is 68 bytes.
    const nestedGitScratch = join(root, ".tmp", "scratch");
    mkdirSync(join(nestedGitScratch, ".git"), { recursive: true });
    const subDirEnv = {
      ...exactEnv,
      TERMAL_TEST_UI_POSIX: fs.realpathSync.native(join(root, "ui")),
      TERMAL_TEST_NESTED_GIT_POSIX: fs.realpathSync.native(nestedGitScratch),
    };
    const subDirRunDir = await createRun({
      root,
      stages: [{ name: "focused", command: cargoExe, args: ["+nightly", "-Z", "unstable-options", "-C", "ui", "test", "--bin", "termal"] }],
    }, subDirEnv);
    const subDirResult = await executeRun(subDirRunDir, subDirEnv);
    assert.equal(subDirResult.state, "passed", subDirResult.error);

    const nestedGitRunDir = await createRun({
      root,
      stages: [{ name: "focused", command: cargoExe, args: ["+nightly", "-Z", "unstable-options", "-C", ".tmp/scratch", "test", "--bin", "termal"] }],
    }, subDirEnv);
    const nestedGitResult = await executeRun(nestedGitRunDir, subDirEnv);
    assert.equal(nestedGitResult.state, "passed", nestedGitResult.error);

    const overSubDirEnv = { ...subDirEnv, TERMAL_TEST_WIN_ROOT: overWinRoot };
    for (const [label, subPath] of [
      ["-C ui in 68-byte checkout", "ui"],
      ["-C .tmp/scratch (nested .git) in 68-byte checkout", ".tmp/scratch"],
    ]) {
      const dir = await createRun({
        root,
        stages: [{ name: "focused", command: cargoExe, args: ["+nightly", "-Z", "unstable-options", "-C", subPath, "test", "--bin", "termal"] }],
      }, overSubDirEnv);
      const res = await executeRun(dir, overSubDirEnv);
      assert.equal(res.state, "failed", label);
      assert.match(res.error, /Windows Rust fixture directory budget exceeded for repository-local fixtures/u, label);
      assert.ok(res.error.includes(`${overWinRoot}\\.tmp`), `${label}: ${res.error}`);
      assert.deepEqual(res.stages.map((entry) => entry.state), ["unrun"], label);
    }
    rmSync(join(root, ".tmp"), { recursive: true, force: true });

    // WSL `cargo.exe` relative backslash `--manifest-path` resolves in Win32
    // dialect against the stage's effective Windows cwd.
    const relBackslashEnv = { ...overEnv, TERMAL_TEST_UI_POSIX: fs.realpathSync.native(join(root, "ui")) };
    const relBackslashDir = await createRun({
      root,
      stages: [{ name: "focused", cwd: "ui", command: cargoExe, args: ["test", "--manifest-path", "..\\Cargo.toml"] }],
    }, relBackslashEnv);
    const relBackslashResult = await executeRun(relBackslashDir, relBackslashEnv);
    assert.equal(relBackslashResult.state, "failed");
    assert.match(relBackslashResult.error, /Windows Rust fixture directory budget exceeded for repository-local fixtures/u);
    assert.ok(relBackslashResult.error.includes(`${overWinRoot}\\.tmp`), relBackslashResult.error);
    assert.deepEqual(relBackslashResult.stages.map((entry) => entry.state), ["unrun"]);

    // An explicit Windows target whose `wslpath -u` fails (unmounted `D:\t`),
    // whose translated path is a dangling alias (`C:\dangling`), a drive-relative
    // path on another drive (`D:sub\Cargo.toml`), or an unmounted `-C` before a
    // short absolute `--manifest-path` must be refused before Cargo starts naming
    // the original target, reason, and remedy. Conversely, an accessible long `-C`
    // before an exact 67-byte absolute `--manifest-path` must pass.
    for (const [label, cargoArgs, expectedTarget, expectedReason] of [
      ["unmounted drive", ["test", "--manifest-path", "D:\\t\\Cargo.toml"], /D:\\t/u, /cannot canonicalize|cannot translate/iu],
      ["dangling translated alias", ["test", "--manifest-path", "C:\\dangling\\Cargo.toml"], /C:\\dangling/u, /cannot canonicalize/iu],
      ["mismatched drive-relative path", ["test", "--manifest-path", "D:sub\\Cargo.toml"], /D:sub/u, /absolute path/iu],
      [
        "unmounted -C before short absolute manifest",
        ["+nightly", "-Z", "unstable-options", "-C", "D:\\work", "test", "--manifest-path", `${exactWinRoot}\\Cargo.toml`],
        /D:\\work/u,
        /cannot canonicalize|cannot translate/iu,
      ],
      [
        "final -C targeting regular Cargo.toml file",
        ["+nightly", "-Z", "unstable-options", "-C", `${exactWinRoot}\\Cargo.toml`, "test"],
        /Cargo\.toml/u,
        /not a directory/iu,
      ],
    ]) {
      const dir = await createRun({
        root,
        stages: [{ name: "focused", command: cargoExe, args: cargoArgs }],
      }, exactEnv);
      const res = await executeRun(dir, exactEnv);
      assert.equal(res.state, "failed", label);
      assert.match(res.error, expectedTarget, `${label}: ${res.error}`);
      assert.match(res.error, expectedReason, `${label}: ${res.error}`);
      assert.deepEqual(res.stages.map((entry) => entry.state), ["unrun"], label);
    }

    const longChdirShortManifestDir = await createRun({
      root,
      stages: [{
        name: "focused",
        command: cargoExe,
        args: ["+nightly", "-Z", "unstable-options", "-C", overWinRoot, "test", "--manifest-path", `${exactWinRoot}\\Cargo.toml`],
      }],
    }, exactEnv);
    const longChdirShortManifestRes = await executeRun(longChdirShortManifestDir, exactEnv);
    assert.equal(longChdirShortManifestRes.state, "passed", longChdirShortManifestRes.error);

    // Two-stage WSL request targeting the same absolute manifest: stage 1 has
    // no `-C`, stage 2 passes a regular file (`Cargo.toml`) to `-C`. Deduplication
    // must NOT drop stage 2's intermediate `-C` check; preflight must refuse before
    // either stage starts (both `unrun`), while a valid accessible `-C` passes.
    const twoStageBadChdirDir = await createRun({
      root,
      stages: [
        { name: "stage-plain", command: cargoExe, args: ["test", "--manifest-path", `${exactWinRoot}\\Cargo.toml`] },
        { name: "stage-file-chdir", command: cargoExe, args: ["+nightly", "-Z", "unstable-options", "-C", `${exactWinRoot}\\Cargo.toml`, "test", "--manifest-path", `${exactWinRoot}\\Cargo.toml`] },
      ],
    }, exactEnv);
    const twoStageBadChdirRes = await executeRun(twoStageBadChdirDir, exactEnv);
    assert.equal(twoStageBadChdirRes.state, "failed");
    assert.match(twoStageBadChdirRes.error, /Cargo\.toml/u);
    assert.match(twoStageBadChdirRes.error, /not a directory/iu);
    assert.deepEqual(twoStageBadChdirRes.stages.map((entry) => entry.state), ["unrun", "unrun"]);

    const twoStageValidChdirDir = await createRun({
      root,
      stages: [
        { name: "stage-plain", command: cargoExe, args: ["test", "--manifest-path", `${exactWinRoot}\\Cargo.toml`] },
        { name: "stage-dir-chdir", command: cargoExe, args: ["+nightly", "-Z", "unstable-options", "-C", overWinRoot, "test", "--manifest-path", `${exactWinRoot}\\Cargo.toml`] },
      ],
    }, exactEnv);
    const twoStageValidChdirRes = await executeRun(twoStageValidChdirDir, exactEnv);
    assert.equal(twoStageValidChdirRes.state, "passed", twoStageValidChdirRes.error);

    // WSL `env -C` resolves symlinks physically in execution order before `..`
    // and before Windows path translation: `link-deep/..` where `link-deep`
    // points into a 68-byte checkout must refuse before Cargo starts, while
    // `link-exact/..` landing at the 67-byte checkout passes, and broken or
    // non-directory `env -C` operands refuse instead of crediting short `root`.
    const deepSubdir = join(deepPosixDir, "sub");
    mkdirSync(deepSubdir, { recursive: true });
    const deepWrapperScript = join(deepPosixDir, "scripts", "test-rust.sh");
    mkdirSync(join(deepPosixDir, "scripts"), { recursive: true });
    writeFileSync(deepWrapperScript, "#!/bin/sh\nexit 0\n");
    chmodSync(deepWrapperScript, 0o755);
    const exactSubdir = join(root, "exact-sub");
    mkdirSync(exactSubdir, { recursive: true });
    const linkToDeepSub = join(root, "link-deep");
    const linkToExactSub = join(root, "link-exact");
    symlinkSync(deepSubdir, linkToDeepSub, "dir");
    symlinkSync(exactSubdir, linkToExactSub, "dir");
    t.after(() => {
      rmSync(linkToDeepSub, { force: true });
      rmSync(linkToExactSub, { force: true });
      rmSync(exactSubdir, { recursive: true, force: true });
    });

    // Attached `-CDIR` must enforce the same physical resolution and refuse
    // before Cargo starts on over-budget checkouts while passing at 67 bytes.
    const attachedWitness = join(scratch, "attached-env-chdir-ran.txt");
    const attachedShimDir = join(scratch, "attached-shims");
    mkdirSync(attachedShimDir, { recursive: true });
    const envAttachedCargo = join(attachedShimDir, "cargo.exe");
    writeFileSync(
      envAttachedCargo,
      `#!/bin/sh\nprintf ran > ${JSON.stringify(attachedWitness)}\nexit 0\n`,
    );
    chmodSync(envAttachedCargo, 0o755);
    const envAttachedOverDir = await createRun({
      root,
      stages: [{ name: "focused", command: "env", args: ["-Clink-deep/..", envAttachedCargo, "test", "--bin", "termal"] }],
    }, exactEnv);
    const envAttachedOverRes = await executeRun(envAttachedOverDir, exactEnv);
    assert.equal(envAttachedOverRes.state, "failed", `expected env -Clink-deep/.. refusal, got: ${JSON.stringify(envAttachedOverRes)}`);
    assert.match(envAttachedOverRes.error, /Windows Rust fixture directory budget exceeded for repository-local fixtures/u);
    assert.ok(envAttachedOverRes.error.includes(`${overWinRoot}\\.tmp`), envAttachedOverRes.error);
    assert.deepEqual(envAttachedOverRes.stages.map((entry) => entry.state), ["unrun"]);
    assert.equal(existsSync(attachedWitness), false, "over-budget attached env -CDIR must not start Cargo");

    const envAttachedExactDir = await createRun({
      root,
      stages: [{ name: "focused", command: "env", args: ["-Clink-exact/..", envAttachedCargo, "test", "--bin", "termal"] }],
    }, exactEnv);
    const envAttachedExactRes = await executeRun(envAttachedExactDir, exactEnv);
    assert.equal(envAttachedExactRes.state, "passed", envAttachedExactRes.error);
    assert.equal(existsSync(attachedWitness), true, "exact-budget attached env -CDIR must start Cargo");

    // A recognized `env -C ... cargo.exe test` stage must receive the exact
    // validated Windows temp paths and `WSLENV`, while plain Linux and shell
    // wrapper stages in the same run keep POSIX temp paths.
    const envWitnessFile = join(scratch, "wsl-env-cargo-witness.json");
    const linuxWitnessFile = join(scratch, "wsl-linux-stage-witness.json");
    const wrapperWitnessFile = join(scratch, "wsl-wrapper-stage-witness.json");
    const witnessShimDir = join(scratch, "witness-shims");
    mkdirSync(witnessShimDir, { recursive: true });
    const envWitnessCargo = join(witnessShimDir, "cargo.exe");
    writeFileSync(
      envWitnessCargo,
      `#!/bin/bash\n` +
        `ORIG_CACHE="$NODE_COMPILE_CACHE" NODE_COMPILE_CACHE="" ${JSON.stringify(process.execPath)} -e 'const fs=require("node:fs"); fs.writeFileSync(process.env.WITNESS_OUT, JSON.stringify({foo:process.env.FOO, appMode:process.env["app.mode"], childPath:process.env.PATH, userTemp:process.env.TERMAL_TEST_USER_TEMP, runRoot:process.env.TERMAL_TEST_RUN_ROOT, compileCache:process.env.ORIG_CACHE, wslenv:process.env.WSLENV}));'\n` +
        `exit 0\n`,
    );
    chmodSync(envWitnessCargo, 0o755);
    const exactWrapperWitness = join(root, "scripts", "test-rust.sh");
    mkdirSync(join(root, "scripts"), { recursive: true });
    writeFileSync(
      exactWrapperWitness,
      `#!/bin/sh\n` +
        `NODE_COMPILE_CACHE="" ${JSON.stringify(process.execPath)} -e 'const fs=require("node:fs"); fs.writeFileSync(${JSON.stringify(wrapperWitnessFile)}, JSON.stringify({userTemp:process.env.TERMAL_TEST_USER_TEMP, runRoot:process.env.TERMAL_TEST_RUN_ROOT, wslenv:process.env.WSLENV}));'\n` +
        `exit 0\n`,
    );
    chmodSync(exactWrapperWitness, 0o755);
    const handoffRunDir = await createRun({
      root,
      stages: [
        { name: "win-env-cargo", command: "env", args: ["-C", "link-exact/..", "FOO=1", "app.mode=local", envWitnessCargo, "test", "--bin", "termal", "--", "--nocapture", "WSLENV=FOO"] },
        {
          name: "plain-linux",
          command: process.execPath,
          args: ["-e", `const fs=require("node:fs"); fs.writeFileSync(${JSON.stringify(linuxWitnessFile)}, JSON.stringify({userTemp:process.env.TERMAL_TEST_USER_TEMP, runRoot:process.env.TERMAL_TEST_RUN_ROOT, wslenv:process.env.WSLENV}));`],
        },
        { name: "shell-wrapper", command: "env", args: ["WSLENV=FOO", "/bin/sh", "scripts/test-rust.sh", "--bin", "termal"] },
      ],
    }, { ...exactEnv, WITNESS_OUT: envWitnessFile });
    const handoffRes = await executeRun(handoffRunDir, { ...exactEnv, WITNESS_OUT: envWitnessFile });
    assert.equal(handoffRes.state, "passed", handoffRes.error);
    const winChildEnv = JSON.parse(readFileSync(envWitnessFile, "utf8"));
    const linuxChildEnv = JSON.parse(readFileSync(linuxWitnessFile, "utf8"));
    const wrapperChildEnv = JSON.parse(readFileSync(wrapperWitnessFile, "utf8"));
    assert.equal(winChildEnv.foo, "1", `expected FOO=1 preserved in child env, got ${JSON.stringify(winChildEnv)}`);
    assert.equal(winChildEnv.appMode, "local", `expected app.mode=local preserved in child env, got ${JSON.stringify(winChildEnv)}`);
    assert.equal(winChildEnv.userTemp, "C:\\t", `expected validated Windows TERMAL_TEST_USER_TEMP, got ${JSON.stringify(winChildEnv)}`);
    assert.match(winChildEnv.runRoot ?? "", /^C:\\t\\termal\\tests\\run-/u, JSON.stringify(winChildEnv));
    assert.ok(String(winChildEnv.wslenv ?? "").split(":").includes("TERMAL_TEST_USER_TEMP"), JSON.stringify(winChildEnv));
    assert.ok(String(winChildEnv.wslenv ?? "").split(":").includes("TERMAL_TEST_RUN_ROOT"), JSON.stringify(winChildEnv));
    assert.equal(linuxChildEnv.userTemp, exactEnv.TERMAL_TEST_USER_TEMP, JSON.stringify(linuxChildEnv));
    assert.ok(!String(linuxChildEnv.runRoot ?? "").startsWith("C:\\"), JSON.stringify(linuxChildEnv));
    assert.equal(wrapperChildEnv.userTemp, exactEnv.TERMAL_TEST_USER_TEMP, JSON.stringify(wrapperChildEnv));
    assert.ok(!String(wrapperChildEnv.runRoot ?? "").startsWith("C:\\"), JSON.stringify(wrapperChildEnv));

    // Non-shell `env` assignment names (such as `app.mode=local`) must still
    // classify the direct WSL Cargo stage for over-budget refusal (positive
    // 67-byte forwarding of `app.mode` is verified in `handoffRunDir` above,
    // and dotted conflict variants are verified in-process).
    const dottedOverWitness = join(scratch, "wsl-dotted-over-ran.txt");
    const dottedOverShimDir = join(scratch, "dotted-over-shims");
    mkdirSync(dottedOverShimDir, { recursive: true });
    const dottedOverCargo = join(dottedOverShimDir, "cargo.exe");
    writeFileSync(dottedOverCargo, `#!/bin/sh\nprintf ran > ${JSON.stringify(dottedOverWitness)}\nexit 0\n`);
    chmodSync(dottedOverCargo, 0o755);
    const dottedOverDir = await createRun({
      root,
      stages: [{ name: "focused", command: "env", args: ["app.mode=local", dottedOverCargo, "test"] }],
    }, overEnv);
    const dottedOverRes = await executeRun(dottedOverDir, overEnv);
    assert.equal(dottedOverRes.state, "failed", `dotted env over-budget must refuse: ${JSON.stringify(dottedOverRes)}`);
    assert.match(dottedOverRes.error, /Windows Rust fixture directory budget exceeded for repository-local fixtures \(68 bytes > 67 bytes/u);
    assert.deepEqual(dottedOverRes.stages.map((entry) => entry.state), ["unrun"]);
    assert.equal(existsSync(dottedOverWitness), false, "dotted env over-budget must not start Cargo");

    // A child `env PATH=/mnt/c/tools` override must not break launcher
    // preflight `wslpath` lookup on a valid 67-byte checkout, and the child
    // must still observe its own `PATH=/mnt/c/tools` alongside managed temp.
    const childPathWitnessFile = join(scratch, "wsl-child-path-witness.json");
    const childPathDir = await createRun({
      root,
      stages: [{ name: "focused", command: "env", args: ["PATH=/mnt/c/tools", envWitnessCargo, "test", "--bin", "termal"] }],
    }, { ...exactEnv, WITNESS_OUT: childPathWitnessFile });
    const childPathRes = await executeRun(childPathDir, { ...exactEnv, WITNESS_OUT: childPathWitnessFile });
    assert.equal(childPathRes.state, "passed", childPathRes.error);
    const childPathEnv = JSON.parse(readFileSync(childPathWitnessFile, "utf8"));
    assert.equal(childPathEnv.childPath, "/mnt/c/tools", `expected child PATH preserved, got ${JSON.stringify(childPathEnv)}`);
    assert.equal(childPathEnv.userTemp, "C:\\t", `expected validated Windows TERMAL_TEST_USER_TEMP, got ${JSON.stringify(childPathEnv)}`);
    assert.match(childPathEnv.runRoot ?? "", /^C:\\t\\termal\\tests\\run-/u, JSON.stringify(childPathEnv));
    assert.ok(String(childPathEnv.wslenv ?? "").split(":").includes("TERMAL_TEST_USER_TEMP"), JSON.stringify(childPathEnv));

    // Under WSL, a recognized direct `cargo.exe test` stage whose `env` prefix
    // clears (`-i`), unsets (`-u`), or assigns `WSLENV` or any managed temp
    // variable must be refused in preflight before Cargo starts, naming the
    // operation and variable (without leaking its value) and the remedy
    // (clear, unset, temp-assign, chained `env`, and dotted variants are
    // verified against the real conflict detector and error formatter in-process).
    const conflictWitness = join(scratch, "wsl-env-conflict-ran.txt");
    const conflictShimDir = join(scratch, "conflict-shims");
    mkdirSync(conflictShimDir, { recursive: true });
    const conflictCargo = join(conflictShimDir, "cargo.exe");
    writeFileSync(conflictCargo, `#!/bin/sh\nprintf ran > ${JSON.stringify(conflictWitness)}\nexit 0\n`);
    chmodSync(conflictCargo, 0o755);
    const conflictDir = await createRun({
      root,
      stages: [{ name: "focused", command: "env", args: ["-C", "link-exact/..", "WSLENV=SECRET_VAL", conflictCargo, "test"] }],
    }, exactEnv);
    const conflictRes = await executeRun(conflictDir, exactEnv);
    assert.equal(conflictRes.state, "failed", `assign WSLENV: expected preflight refusal, got ${JSON.stringify(conflictRes)}`);
    assert.match(conflictRes.error, /assign/u, conflictRes.error);
    assert.match(conflictRes.error, /WSLENV/u, conflictRes.error);
    assert.match(conflictRes.error, /launcher environment/u, conflictRes.error);
    assert.ok(!conflictRes.error.includes("SECRET_VAL"), `error must not echo value SECRET_VAL: ${conflictRes.error}`);
    assert.deepEqual(conflictRes.stages.map((entry) => entry.state), ["unrun"]);
    assert.equal(existsSync(conflictWitness), false, "assign WSLENV: Cargo must not start");

    for (const [label, chdirArgs] of [
      ["missing directory before ..", ["-C", "missing-dir/..", cargoExe, "test"]],
      ["regular file as env -C target", ["-C", "Cargo.toml", cargoExe, "test"]],
    ]) {
      const badDir = await createRun({
        root,
        stages: [{ name: "focused", command: "env", args: chdirArgs }],
      }, exactEnv);
      const badRes = await executeRun(badDir, exactEnv);
      assert.equal(badRes.state, "failed", label);
      assert.match(badRes.error, /cannot canonicalize Windows checkout target/u, `${label}: ${badRes.error}`);
      assert.deepEqual(badRes.stages.map((entry) => entry.state), ["unrun"], label);
    }

    const envChdirWrapperOverDir = await createRun({
      root,
      stages: [{ name: "focused", command: "env", args: ["-C", "link-deep/..", "/bin/sh", "scripts/test-rust.sh", "--bin", "termal"] }],
    }, exactEnv);
    const envChdirWrapperOverRes = await executeRun(envChdirWrapperOverDir, exactEnv);
    assert.equal(envChdirWrapperOverRes.state, "failed", `expected wrapper env -C link-deep/.. refusal, got: ${JSON.stringify(envChdirWrapperOverRes)}`);
    assert.match(envChdirWrapperOverRes.error, /Windows Rust fixture directory budget exceeded for repository-local fixtures/u);
    assert.ok(envChdirWrapperOverRes.error.includes(`${overWinRoot}\\.tmp`), envChdirWrapperOverRes.error);
    assert.deepEqual(envChdirWrapperOverRes.stages.map((entry) => entry.state), ["unrun"]);

    // Trailing `2>&1` preserves launcher wrapper enforcement (paired with the
    // 67-byte pass below; simple `env` / `VAR=` prefixes are verified in-process);
    // heredoc data and proven Linux cargo pass without false refusal; fallback
    // prefixes (`nice`) keep wrapper temp budget.
    const wrapperScript = join(root, "scripts", "test-rust.sh");
    mkdirSync(join(root, "scripts"), { recursive: true });
    writeFileSync(wrapperScript, "#!/bin/sh\nexit 0\n");
    chmodSync(wrapperScript, 0o755);

    const trailingStderrOverDir = await createRun({
      root,
      stages: [{ name: "focused", command: "/bin/sh", args: ["-c", "scripts/test-rust.sh --bin termal 2>&1"] }],
    }, overEnv);
    const trailingStderrOverRes = await executeRun(trailingStderrOverDir, overEnv);
    assert.equal(trailingStderrOverRes.state, "failed", "trailing 2>&1 wrapper in -c");
    assert.match(trailingStderrOverRes.error, /Windows Rust fixture directory budget exceeded for repository-local fixtures/u);
    assert.deepEqual(trailingStderrOverRes.stages.map((entry) => entry.state), ["unrun"]);

    // Trailing `2>&1`, heredoc printing `scripts/test-rust.sh`, and Linux Cargo
    // pin with dynamic PATH all pass without false refusal.
    for (const [label, script, envOverride] of [
      ["trailing 2>&1 on 67-byte checkout", "scripts/test-rust.sh --bin termal 2>&1", exactEnv],
      ["heredoc data containing scripts/test-rust.sh", "cat <<'EOF'\nscripts/test-rust.sh\nEOF", exactEnv],
      ["proven Linux cargo with dynamic PATH", 'TERMAL_TEST_CARGO=cargo PATH="$PATH" scripts/test-rust.sh', overEnv],
    ]) {
      const dir = await createRun({
        root,
        stages: [{ name: "focused", command: "/bin/sh", args: ["-c", script] }],
      }, envOverride);
      const res = await executeRun(dir, envOverride);
      assert.equal(res.state, "passed", `${label}: ${res.error}`);
    }

    // `nice scripts/test-rust.sh` preserves the wrapper temp budget check,
    // whereas `bash -O extglob -c 'echo scripts/test-rust.sh'` is an opaque
    // `-c` echo command and must not be refused.
    const niceOverTempEnv = { ...exactEnv, TERMAL_TEST_WIN_TESTS: `C:\\${"a".repeat(48)}\\termal\\tests` };
    const niceDir = await createRun({
      root,
      stages: [{ name: "focused", command: "nice", args: ["scripts/test-rust.sh"] }],
    }, niceOverTempEnv);
    const niceRes = await executeRun(niceDir, niceOverTempEnv);
    assert.equal(niceRes.state, "failed");
    assert.match(niceRes.error, /Windows Rust fixture directory budget exceeded \(/u);
    assert.match(niceRes.error, /TERMAL_TEST_USER_TEMP/u);
    assert.deepEqual(niceRes.stages.map((entry) => entry.state), ["unrun"]);

    // Unknown shell options before `-c` data (`bash -O extglob -c echo ...`)
    // avoid both checkout and temp-budget false refusal (unquoted `$@` and
    // brace-expansion `mode: false` cases are verified in-process).
    const bashOptEchoDir = await createRun({
      root,
      stages: [{ name: "focused", command: "bash", args: ["-O", "extglob", "-c", "echo scripts/test-rust.sh"] }],
    }, niceOverTempEnv);
    const bashOptEchoRes = await executeRun(bashOptEchoDir, niceOverTempEnv);
    assert.equal(bashOptEchoRes.state, "passed", bashOptEchoRes.error);

    // Stdin-mode Bash (`-s`; combined `-es` and `-O extglob -s` equivalence is
    // verified in-process) treats `scripts/test-rust.sh` as `$1`, not as a
    // wrapper launch, so it passes on a 68-byte checkout with short temp;
    // combined `-sc` still refuses before Cargo starts (real script-file `-e`
    // is verified in-process).
    const bashStdinDir = await createRun({
      root,
      stages: [{ name: "focused", command: "bash", args: ["-s", "--", "scripts/test-rust.sh"] }],
    }, overEnv);
    const bashStdinRes = await executeRun(bashStdinDir, overEnv);
    assert.equal(bashStdinRes.state, "passed", `bash -s stdin mode: ${bashStdinRes.error}`);
    const bashScOverDir = await createRun({
      root,
      stages: [{ name: "focused", command: "bash", args: ["-sc", "exec scripts/test-rust.sh"] }],
    }, overEnv);
    const bashScOverRes = await executeRun(bashScOverDir, overEnv);
    assert.equal(bashScOverRes.state, "failed", "bash -sc command-string wrapper");
    assert.match(bashScOverRes.error, /Windows Rust fixture directory budget exceeded for repository-local fixtures/u);
    assert.deepEqual(bashScOverRes.stages.map((entry) => entry.state), ["unrun"]);

    // Launching a mounted `/mnt/c/.../scripts/test-rust.sh` wrapper from a
    // non-mounted Linux checkout with TERMAL_TEST_CARGO unset evaluates WSL
    // interop from the wrapper's checkout (after its cd), not the caller's root.
    const unsetCargoEnv = { ...exactEnv };
    delete unsetCargoEnv.TERMAL_TEST_CARGO;
    const mountedWrapperDir = await createRun({
      root,
      stages: [{
        name: "focused",
        command: "/bin/sh",
        args: ["/mnt/c/work/scripts/test-rust.sh", "--manifest-path", `${overWinRoot}\\Cargo.toml`],
      }],
    }, unsetCargoEnv);
    const mountedWrapperResult = await executeRun(mountedWrapperDir, unsetCargoEnv);
    assert.equal(mountedWrapperResult.state, "failed");
    assert.match(mountedWrapperResult.error, /Windows Rust fixture directory budget exceeded for repository-local fixtures/u);
    assert.ok(mountedWrapperResult.error.includes(`${overWinRoot}\\.tmp`), mountedWrapperResult.error);
    assert.deepEqual(mountedWrapperResult.stages.map((entry) => entry.state), ["unrun"]);

    // Real wrapper witness invoked through a non-`/mnt` symlink alias to a deep
    // checkout with both `cargo` and `cargo.exe` on `PATH` and no explicit pin
    // selects Linux `cargo` and passes; explicit Windows Cargo selection on the
    // same alias refuses the canonical 68-byte checkout before stage start.
    const aliasRealCheckout = join(scratch, "deep-real-wrapper");
    mkdirSync(join(aliasRealCheckout, "scripts"), { recursive: true });
    writeFileSync(join(aliasRealCheckout, "Cargo.toml"), "[package]\nname = \"deepreal\"\nversion = \"0.1.0\"\n");
    for (const file of ["test-rust.sh", "test-temp-root.mjs", "windows-fixture-directory-budget.json", "git-environment.mjs"]) {
      copyFileSync(join(projectRoot, "scripts", file), join(aliasRealCheckout, "scripts", file));
    }
    const aliasToDeepReal = join(scratch, "alias-to-deep-real");
    symlinkSync(aliasRealCheckout, aliasToDeepReal, "dir");
    const aliasCargoWitness = join(scratch, "alias-cargo-choice.txt");
    const aliasShimDir = join(scratch, "alias-shims");
    mkdirSync(aliasShimDir, { recursive: true });
    for (const [name, body] of [
      ["cargo", `printf linux > ${JSON.stringify(aliasCargoWitness)}; exit 0`],
      ["cargo.exe", `printf win32 > ${JSON.stringify(aliasCargoWitness)}; exit 0`],
      ["wslpath", [
        'if [ "$1" = "-w" ] && [ "$2" = "$TERMAL_TEST_ALIAS_CANONICAL" ]; then printf "%s\\n" "$TERMAL_TEST_OVER_WIN_ROOT"; exit 0; fi',
        'if [ "$1" = "-w" ] && [ "$2" = "$TERMAL_TEST_ALIAS_CANONICAL/.tmp" ]; then printf "%s\\.tmp\\n" "$TERMAL_TEST_OVER_WIN_ROOT"; exit 0; fi',
        `exec ${JSON.stringify(join(shimDir, "wslpath"))} "$@"`,
      ].join("\n")],
    ]) {
      const p = join(aliasShimDir, name);
      writeFileSync(p, `#!/bin/sh\n${body}\n`);
      chmodSync(p, 0o755);
    }
    const aliasWrapperEnv = {
      ...unsetCargoEnv,
      TERMAL_TEST_ALIAS_CANONICAL: fs.realpathSync.native(aliasRealCheckout),
      PATH: `${aliasShimDir}:${registrationFixtureEnv.PATH ?? ""}`,
    };
    const aliasLinuxDir = await createRun({
      root,
      stages: [{
        name: "focused",
        command: "/bin/sh",
        args: [join(aliasToDeepReal, "scripts", "test-rust.sh"), "--bin", "termal"],
      }],
    }, aliasWrapperEnv);
    const aliasLinuxRes = await executeRun(aliasLinuxDir, aliasWrapperEnv);
    assert.equal(aliasLinuxRes.state, "passed", aliasLinuxRes.error);
    assert.equal(readFileSync(aliasCargoWitness, "utf8"), "linux");
    rmSync(aliasCargoWitness, { force: true });

    const aliasWinPinnedEnv = { ...aliasWrapperEnv, TERMAL_TEST_CARGO: "cargo.exe" };
    const aliasWinPinnedDir = await createRun({
      root,
      stages: [{
        name: "focused",
        command: "/bin/sh",
        args: [join(aliasToDeepReal, "scripts", "test-rust.sh"), "--bin", "termal"],
      }],
    }, aliasWinPinnedEnv);
    const aliasWinPinnedRes = await executeRun(aliasWinPinnedDir, aliasWinPinnedEnv);
    assert.equal(aliasWinPinnedRes.state, "failed");
    assert.match(aliasWinPinnedRes.error, /Windows Rust fixture directory budget exceeded for repository-local fixtures/u);
    assert.ok(aliasWinPinnedRes.error.includes(`${overWinRoot}\\.tmp`), aliasWinPinnedRes.error);
    assert.deepEqual(aliasWinPinnedRes.stages.map((entry) => entry.state), ["unrun"]);
    assert.equal(existsSync(aliasCargoWitness), false);

    // Inline `env TERMAL_TEST_CARGO=cargo` overrides outer `cargo.exe` so the
    // wrapper runs native Linux cargo without a false Windows refusal;
    // conversely, a multi-stage run mixing Linux `cargo` on a deep checkout and
    // Windows `cargo.exe` on a 67-byte checkout checks only the Windows stage.
    const overrideLinuxDir = await createRun({
      root,
      stages: [{ name: "focused", command: "env", args: ["TERMAL_TEST_CARGO=cargo", "scripts/test-rust.sh"] }],
    }, overEnv);
    const overrideLinuxResult = await executeRun(overrideLinuxDir, overEnv);
    assert.equal(overrideLinuxResult.state, "passed", overrideLinuxResult.error);

    const mixedStagesDir = await createRun({
      root,
      stages: [
        { name: "linux-cargo", command: join(shimDir, "cargo"), args: ["test", "--manifest-path", join(deepPosixDir, "Cargo.toml")] },
        { name: "win-cargo", command: cargoExe, args: ["test"] },
      ],
    }, exactEnv);
    const mixedStagesResult = await executeRun(mixedStagesDir, exactEnv);
    assert.equal(mixedStagesResult.state, "passed", mixedStagesResult.error);

    // Mixed WSL request combining a Linux-Cargo-pinned `scripts/test-rust.sh`
    // wrapper with a direct `cargo.exe test --help` stage must still enforce
    // the Windows temp-directory budget before either stage starts (both
    // `unrun`), while passing at the 67-byte checkout limit with short temp.
    const mixedWrapperHelpOverTempDir = await createRun({
      root,
      stages: [
        { name: "linux-wrapper", command: "env", args: ["TERMAL_TEST_CARGO=cargo", "scripts/test-rust.sh"] },
        { name: "win-help", command: cargoExe, args: ["test", "--help"] },
      ],
    }, niceOverTempEnv);
    const mixedWrapperHelpOverTempRes = await executeRun(mixedWrapperHelpOverTempDir, niceOverTempEnv);
    assert.equal(mixedWrapperHelpOverTempRes.state, "failed", "mixed Linux wrapper + cargo.exe --help must refuse over-budget Windows temp");
    assert.match(mixedWrapperHelpOverTempRes.error, /Windows Rust fixture directory budget exceeded \(/u, mixedWrapperHelpOverTempRes.error);
    assert.match(mixedWrapperHelpOverTempRes.error, /TERMAL_TEST_USER_TEMP/u, mixedWrapperHelpOverTempRes.error);
    assert.deepEqual(mixedWrapperHelpOverTempRes.stages.map((entry) => entry.state), ["unrun", "unrun"]);

    const mixedWrapperHelpExactDir = await createRun({
      root,
      stages: [
        { name: "linux-wrapper", command: "env", args: ["TERMAL_TEST_CARGO=cargo", "scripts/test-rust.sh"] },
        { name: "win-help", command: cargoExe, args: ["test", "--help"] },
      ],
    }, exactEnv);
    const mixedWrapperHelpExactRes = await executeRun(mixedWrapperHelpExactDir, exactEnv);
    assert.equal(mixedWrapperHelpExactRes.state, "passed", mixedWrapperHelpExactRes.error);

    // A stage named `rust-tests` whose direct command is `cargo.exe test
    // --manifest-path <over-budget>` must classify the direct Windows Cargo
    // target instead of falling back to Linux wrapper detection on a short
    // non-`/mnt` checkout root, refusing before the stage starts.
    const namedDirectWitness = join(scratch, "named-direct-ran.txt");
    const namedDirectBin = join(scratch, "named-direct-bin");
    mkdirSync(namedDirectBin, { recursive: true });
    const namedDirectCargo = join(namedDirectBin, "cargo.exe");
    writeFileSync(namedDirectCargo, `#!/bin/sh\nprintf ran > ${JSON.stringify(namedDirectWitness)}\nexit 0\n`);
    chmodSync(namedDirectCargo, 0o755);
    const namedDirectOverDir = await createRun({
      root,
      stages: [{
        name: "rust-tests",
        command: namedDirectCargo,
        args: ["test", "--manifest-path", `${overWinRoot}\\Cargo.toml`],
      }],
    }, unsetCargoEnv);
    const namedDirectOverRes = await executeRun(namedDirectOverDir, unsetCargoEnv);
    assert.equal(namedDirectOverRes.state, "failed", "named rust-tests stage with direct cargo.exe manifest must refuse over-budget target");
    assert.match(namedDirectOverRes.error, /Windows Rust fixture directory budget exceeded for repository-local fixtures/u, namedDirectOverRes.error);
    assert.ok(namedDirectOverRes.error.includes(`${overWinRoot}\\.tmp`), namedDirectOverRes.error);
    assert.deepEqual(namedDirectOverRes.stages.map((entry) => entry.state), ["unrun"]);
    assert.equal(existsSync(namedDirectWitness), false);

    // Simulated WSL shell-handoff coverage for bare `test-rust.sh` invoked via
    // `bash -c 'exec test-rust.sh'` from an over-budget caller directory: when
    // `PATH` selects a 67-byte checkout's wrapper, preflight must not reject
    // based on the caller's parent directory, whereas a 68-byte checkout
    // resolved via `PATH` is refused before Cargo starts with the repository
    // budget diagnostic in the stage log and no exit receipt. Production
    // Windows `node.exe` receipt delivery is verified separately in the native
    // Windows test above.
    const bareCallerDir = join(root, "nested-caller");
    mkdirSync(bareCallerDir, { recursive: true });
    const barePathExactCheckout = join(scratch, "bare-path-exact");
    const barePathOverCheckout = join(scratch, "bare-path-over");
    for (const checkoutDir of [barePathExactCheckout, barePathOverCheckout]) {
      mkdirSync(join(checkoutDir, "scripts"), { recursive: true });
      writeFileSync(join(checkoutDir, "Cargo.toml"), "[package]\nname = \"bare\"\nversion = \"0.1.0\"\n");
      for (const file of ["test-rust.sh", "test-temp-root.mjs", "windows-fixture-directory-budget.json", "git-environment.mjs"]) {
        copyFileSync(join(projectRoot, "scripts", file), join(checkoutDir, "scripts", file));
      }
      chmodSync(join(checkoutDir, "scripts", "test-rust.sh"), 0o755);
    }
    const bareExactCanonical = fs.realpathSync.native(barePathExactCheckout);
    const bareOverCanonical = fs.realpathSync.native(barePathOverCheckout);
    const bareCargoWitness = join(scratch, "bare-cargo-ran.txt");
    const bareControlExitFile = join(scratch, "bare-control-exit-receipt.txt");
    const bareOverExitFile = join(scratch, "bare-over-exit-receipt.txt");
    const bareShimDir = join(scratch, "bare-shims");
    mkdirSync(bareShimDir, { recursive: true });
    for (const [name, body] of [
      ["cargo.exe", `printf ran > ${JSON.stringify(bareCargoWitness)}; exit "${"${TERMAL_TEST_BARE_CARGO_EXIT:-0}"}"`],
      ["wslpath", [
        'if [ "$1" = "-w" ]; then',
        '  case "$2" in',
        '    "$TERMAL_TEST_BARE_EXACT_CANONICAL") printf "%s\\n" "$TERMAL_TEST_EXACT_WIN_ROOT"; exit 0 ;;',
        '    "$TERMAL_TEST_BARE_EXACT_CANONICAL/scripts/test-temp-root.mjs") printf "%s\\n" "$2"; exit 0 ;;',
        '    "$TERMAL_TEST_BARE_OVER_CANONICAL") printf "%s\\n" "$TERMAL_TEST_OVER_WIN_ROOT"; exit 0 ;;',
        '    "$TERMAL_TEST_BARE_OVER_CANONICAL/scripts/test-temp-root.mjs") printf "%s\\n" "$2"; exit 0 ;;',
        '    *"/cargo.exe") printf "%s\\n" "$2"; exit 0 ;;',
        '  esac',
        'fi',
        `exec ${JSON.stringify(join(shimDir, "wslpath"))} "$@"`,
      ].join("\n")],
      ["node.exe", [
        `NODE_DISABLE_COMPILE_CACHE=1 exec ${JSON.stringify(process.execPath)} --input-type=module -e '`,
        'import { pathToFileURL } from "node:url";',
        'import { spawnSync } from "node:child_process";',
        'import { writeFileSync } from "node:fs";',
        'const scriptPath = process.argv[2];',
        'const args = process.argv.slice(3);',
        'if (args[0] !== "--termal-cargo-test") { console.error("missing --termal-cargo-test marker"); process.exit(2); }',
        'const cmdArgs = args.slice(1);',
        'if (cmdArgs.length < 2 || !/cargo\\.exe$/iu.test(cmdArgs[0]) || cmdArgs[1] !== "test") { console.error("unexpected wrapped cargo command"); process.exit(2); }',
        'const mod = await import(pathToFileURL(scriptPath).href);',
        'const cwdWin = process.cwd() === process.env.TERMAL_TEST_BARE_OVER_CANONICAL',
        '  ? process.env.TERMAL_TEST_OVER_WIN_ROOT : process.env.TERMAL_TEST_EXACT_WIN_ROOT;',
        'mod.checkWindowsRepositoryFixtureDirectoryBudget(process.cwd(), { canonicalRootOverride: cwdWin });',
        'const r = spawnSync(cmdArgs[0], cmdArgs.slice(1), { stdio: "inherit" });',
        'if (r.error || typeof r.status !== "number") { process.exit(1); }',
        'const status = r.status;',
        'const hasLinuxToWinPathForwarding = (wslenv) => String(wslenv ?? "").split(":").some((entry) => {',
        '  const slash = entry.indexOf("/");',
        '  if (slash < 0 || entry.slice(0, slash) !== "TERMAL_RUST_EXIT_FILE") return false;',
        '  const flags = entry.slice(slash + 1);',
        '  return /^[pluw]+$/u.test(flags) && flags.includes("p") && !flags.includes("u");',
        '});',
        'if (process.env.TERMAL_RUST_EXIT_FILE && hasLinuxToWinPathForwarding(process.env.WSLENV) && status !== 0) {',
        '  writeFileSync(process.env.TERMAL_RUST_EXIT_FILE, String(status), { flag: "wx" });',
        '}',
        'process.exit(status);',
        `' bare-shim "$@"`,
      ].join("\n")],
    ]) {
      const p = join(bareShimDir, name);
      writeFileSync(p, `#!/bin/sh\n${body}\n`);
      chmodSync(p, 0o755);
    }
    const bareBaseEnv = {
      ...overEnv,
      TERMAL_TEST_BARE_EXACT_CANONICAL: bareExactCanonical,
      TERMAL_TEST_BARE_OVER_CANONICAL: bareOverCanonical,
    };
    const bareStageCmd = 'export TERMAL_RUST_EXIT_FILE="$BARE_EXIT_FILE"; export WSLENV="${WSLENV:+$WSLENV:}TERMAL_RUST_EXIT_FILE/p"; exec test-rust.sh --bin termal';
    const bareExactPathEnv = {
      ...bareBaseEnv,
      PATH: `${join(barePathExactCheckout, "scripts")}:${bareShimDir}:${registrationFixtureEnv.PATH ?? ""}`,
    };
    const bareExactDir = await createRun({
      root,
      stages: [{ name: "focused", cwd: bareCallerDir, command: "bash", args: ["-c", "exec test-rust.sh --bin termal"] }],
    }, bareExactPathEnv);
    const bareExactRes = await executeRun(bareExactDir, bareExactPathEnv);
    assert.equal(bareExactRes.state, "passed", bareExactRes.error);
    assert.equal(existsSync(bareCargoWitness), true);
    rmSync(bareCargoWitness, { force: true });

    const bareControlPathEnv = {
      ...bareBaseEnv,
      BARE_EXIT_FILE: bareControlExitFile,
      TERMAL_TEST_BARE_CARGO_EXIT: "7",
      PATH: `${join(barePathExactCheckout, "scripts")}:${bareShimDir}:${registrationFixtureEnv.PATH ?? ""}`,
    };
    const bareControlDir = await createRun({
      root,
      stages: [{ name: "focused", cwd: bareCallerDir, command: "bash", args: ["-c", bareStageCmd] }],
    }, bareControlPathEnv);
    const bareControlRes = await executeRun(bareControlDir, bareControlPathEnv);
    assert.equal(bareControlRes.state, "failed");
    assert.equal(bareControlRes.stages[0].code, 7);
    assert.equal(existsSync(bareCargoWitness), true);
    assert.equal(readFileSync(bareControlExitFile, "utf8").trim(), "7");
    rmSync(bareCargoWitness, { force: true });

    const bareOverPathEnv = {
      ...bareBaseEnv,
      BARE_EXIT_FILE: bareOverExitFile,
      PATH: `${join(barePathOverCheckout, "scripts")}:${bareShimDir}:${registrationFixtureEnv.PATH ?? ""}`,
    };
    const bareOverDir = await createRun({
      root,
      stages: [{ name: "focused", cwd: bareCallerDir, command: "bash", args: ["-c", bareStageCmd] }],
    }, bareOverPathEnv);
    const bareOverRes = await executeRun(bareOverDir, bareOverPathEnv);
    assert.equal(bareOverRes.state, "failed");
    assert.equal(existsSync(bareCargoWitness), false);
    assert.equal(existsSync(bareOverExitFile), false);
    const bareOverLog = readFileSync(logPath(bareOverDir, bareOverRes.stages[0]), "utf8");
    assert.match(bareOverLog, /Windows Rust fixture directory budget exceeded for repository-local fixtures/u);
    assert.ok(bareOverLog.includes(`68 bytes > ${WINDOWS_FIXTURE_DIRECTORY_BUDGET} bytes`), bareOverLog);
    assert.ok(bareOverLog.includes(`${overWinRoot}\\.tmp`), bareOverLog);
    assert.match(bareOverLog, /shallower checkout/u);

    // Simulated WSL handoff witness for bare `test-rust.sh` resolving to a
    // non-mounted Linux checkout with both `cargo` and `cargo.exe` on `PATH`
    // and an over-67-byte translated Windows temp: without a Cargo pin,
    // preflight must not infer Windows interop from a `/mnt/c` caller and
    // native Linux `cargo` executes on the non-mounted wrapper; with an
    // explicit `TERMAL_TEST_CARGO=cargo.exe` pin, preflight refuses before the
    // stage starts.
    const wslBothCargoDir = join(scratch, "wsl-both-cargo");
    mkdirSync(wslBothCargoDir, { recursive: true });
    const wslLinuxWitness = join(scratch, "wsl-bare-linux-witness.txt");
    writeFileSync(
      join(wslBothCargoDir, "cargo"),
      `#!/bin/sh\nprintf linux > ${JSON.stringify(wslLinuxWitness)}\nexit 0\n`,
    );
    writeFileSync(
      join(wslBothCargoDir, "cargo.exe"),
      `#!/bin/sh\nprintf win > ${JSON.stringify(wslLinuxWitness)}\nexit 0\n`,
    );
    chmodSync(join(wslBothCargoDir, "cargo"), 0o755);
    chmodSync(join(wslBothCargoDir, "cargo.exe"), 0o755);
    const wslOverTempEnv = {
      ...unsetCargoEnv,
      TERMAL_TEST_WIN_TESTS: `C:\\${"a".repeat(48)}\\termal\\tests`,
      PATH: `${join(barePathExactCheckout, "scripts")}:${wslBothCargoDir}:${shimDir}:${registrationFixtureEnv.PATH ?? ""}`,
    };
    const wslNonMountedDir = await createRun({
      root,
      stages: [{ name: "focused", cwd: bareCallerDir, command: "bash", args: ["-c", "exec test-rust.sh --bin termal"] }],
    }, wslOverTempEnv);
    const wslNonMountedRes = await executeRun(wslNonMountedDir, wslOverTempEnv);
    assert.equal(wslNonMountedRes.state, "passed", wslNonMountedRes.error);
    assert.equal(readFileSync(wslLinuxWitness, "utf8"), "linux");
    rmSync(wslLinuxWitness, { force: true });

    const wslNonMountedPinnedEnv = { ...wslOverTempEnv, TERMAL_TEST_CARGO: "cargo.exe" };
    const wslNonMountedPinnedDir = await createRun({
      root,
      stages: [{ name: "focused", cwd: bareCallerDir, command: "bash", args: ["-c", "exec test-rust.sh --bin termal"] }],
    }, wslNonMountedPinnedEnv);
    const wslNonMountedPinnedRes = await executeRun(wslNonMountedPinnedDir, wslNonMountedPinnedEnv);
    assert.equal(wslNonMountedPinnedRes.state, "failed");
    assert.match(wslNonMountedPinnedRes.error, /Windows Rust fixture directory budget exceeded/u);
    assert.deepEqual(wslNonMountedPinnedRes.stages.map((entry) => entry.state), ["unrun"]);
    assert.equal(existsSync(wslLinuxWitness), false);

    // With an `env -C /mnt/c/work` caller path and pinned `TERMAL_TEST_CARGO=cargo.exe`,
    // preflight refuses before the stage starts (the unpinned mounted-caller
    // control is verified in-process without touching host `/mnt/c/work`).
    const wslMountedPinnedDir = await createRun({
      root,
      stages: [{ name: "focused", command: "env", args: ["-C", "/mnt/c/work", "bash", "-c", "exec test-rust.sh --bin termal"] }],
    }, wslNonMountedPinnedEnv);
    const wslMountedPinnedRes = await executeRun(wslMountedPinnedDir, wslNonMountedPinnedEnv);
    assert.equal(wslMountedPinnedRes.state, "failed");
    assert.match(wslMountedPinnedRes.error, /Windows Rust fixture directory budget exceeded|cannot canonicalize Windows checkout target/u);
    assert.deepEqual(wslMountedPinnedRes.stages.map((entry) => entry.state), ["unrun"]);
    assert.equal(existsSync(wslLinuxWitness), false);

    // Pinning Windows `cargo.exe` with `needsCargo` still refuses before the
    // stage starts even if stage `PATH` removes `cargo.exe` (the opposite
    // Linux-Cargo pin + `PATH` override control is verified in-process without
    // executing host `/mnt/c/work`).
    const linuxOnlyDir = join(scratch, "needs-cargo-linux-only");
    mkdirSync(linuxOnlyDir, { recursive: true });
    const linuxOnlyCargo = join(linuxOnlyDir, "cargo");
    writeFileSync(linuxOnlyCargo, '#!/bin/sh\nif [ "$1" = "--version" ]; then echo "cargo 1.85.0"; fi\nexit 0\n');
    chmodSync(linuxOnlyCargo, 0o755);

    const needsCargoWinEnv = {
      ...exactEnv,
      TERMAL_TEST_CARGO: cargoExe,
    };
    const needsCargoWinDir = await createRun({
      root,
      needsCargo: true,
      stages: [{
        name: "focused",
        command: "env",
        args: [`PATH=${linuxOnlyDir}`, "/bin/sh", "/mnt/c/work/scripts/test-rust.sh", "--manifest-path", `${overWinRoot}\\Cargo.toml`],
      }],
    }, needsCargoWinEnv);
    const needsCargoWinRes = await executeRun(needsCargoWinDir, needsCargoWinEnv);
    assert.equal(needsCargoWinRes.state, "failed");
    assert.match(needsCargoWinRes.error, /Windows Rust fixture directory budget exceeded for repository-local fixtures/u);
    assert.ok(needsCargoWinRes.error.includes(`${overWinRoot}\\.tmp`), needsCargoWinRes.error);
    assert.deepEqual(needsCargoWinRes.stages.map((entry) => entry.state), ["unrun"]);

    // Compile-only `cargo test --no-run`, standalone Cargo `--help` before `--`,
    // `sh scripts/test-rust.sh --no-run`/`--help`, dynamic wrapper with literal
    // `--no-run`, and compound syntax-check `sh -n -c` do not fail the checkout
    // repository-local budget (short `-h`, simple `sh -n`, compound `--no-run`,
    // non-test `echo`, and option-value `--bin -h` are verified in-process),
    // whereas `cargo test -- --help` still refuses on 68 B.
    for (const [label, cargoArgs] of [
      ["cargo.exe test --no-run", ["test", "--no-run"]],
      ["cargo.exe test --help", ["test", "--help"]],
    ]) {
      const dir = await createRun({
        root,
        stages: [{ name: "focused", command: cargoExe, args: cargoArgs }],
      }, overEnv);
      const res = await executeRun(dir, overEnv);
      assert.equal(res.state, "passed", `${label}: ${res.error}`);
    }
    const directHelpOverTempDir = await createRun({
      root,
      stages: [{ name: "focused", command: cargoExe, args: ["test", "--help"] }],
    }, niceOverTempEnv);
    const directHelpOverTempRes = await executeRun(directHelpOverTempDir, niceOverTempEnv);
    assert.equal(directHelpOverTempRes.state, "failed", "direct cargo.exe test --help still enforces temp budget: expected over-budget temp refusal");
    assert.match(directHelpOverTempRes.error, /Windows Rust fixture directory budget exceeded \(/u, directHelpOverTempRes.error);
    assert.match(directHelpOverTempRes.error, /TERMAL_TEST_USER_TEMP/u, directHelpOverTempRes.error);
    assert.deepEqual(directHelpOverTempRes.stages.map((entry) => entry.state), ["unrun"]);
    const libtestHelpOverDir = await createRun({
      root,
      stages: [{ name: "focused", command: cargoExe, args: ["test", "--", "--help"] }],
    }, overEnv);
    const libtestHelpOverRes = await executeRun(libtestHelpOverDir, overEnv);
    assert.equal(libtestHelpOverRes.state, "failed", "cargo.exe test -- --help: expected 68 B refusal");
    assert.match(libtestHelpOverRes.error, /Windows Rust fixture directory budget exceeded for repository-local fixtures/u, libtestHelpOverRes.error);
    assert.deepEqual(libtestHelpOverRes.stages.map((entry) => entry.state), ["unrun"]);

    for (const [label, args] of [
      ["sh -n compound syntax check", ["-n", "-c", "cd ui && ../scripts/test-rust.sh"]],
      ["sh scripts/test-rust.sh --no-run", ["scripts/test-rust.sh", "--no-run"]],
      ["sh scripts/test-rust.sh --help", ["scripts/test-rust.sh", "--help"]],
      ["sh dynamic script --no-run", ["-c", `exec "$TERMAL_TEST_CANONICAL_ROOT/scripts/test-rust.sh" --no-run`]],
    ]) {
      const dir = await createRun({
        root,
        stages: [{ name: "focused", command: "/bin/sh", args }],
      }, overEnv);
      const res = await executeRun(dir, overEnv);
      assert.equal(res.state, "passed", `${label}: ${res.error}`);
    }
  });
});

test("shortWindowsFixtureParent prefers cleanup-covered directories when they fit within budget", (t) => {
  const scratch = mkdtempSync(join(testTempDirectory(), "short-parent-"));
  removeFixtureOnPass(t, scratch);
  const productDir = join(scratch, "termal");
  const testsDir = join(productDir, "tests");
  const runDir = join(testsDir, "run-123456");
  const commonTmp = join(scratch, "c");
  mkdirSync(runDir, { recursive: true });
  mkdirSync(commonTmp, { recursive: true });

  const runBytes = Buffer.byteLength(fs.realpathSync.native(runDir), "utf8");
  const testsBytes = Buffer.byteLength(fs.realpathSync.native(testsDir), "utf8");
  const commonBytes = Buffer.byteLength(fs.realpathSync.native(commonTmp), "utf8");
  const budgetFittingRun = runBytes + 14;
  const budgetFittingTestsOnly = testsBytes + 14;
  const budgetFittingFallbackOnly = commonBytes + 14;
  assert.ok(budgetFittingFallbackOnly < budgetFittingTestsOnly && budgetFittingTestsOnly < budgetFittingRun);

  assert.equal(
    shortWindowsFixtureParent(14, { testTemp: runDir, commonRepoTmp: commonTmp, budget: budgetFittingRun }),
    runDir,
    "must prefer active run-* directory over shorter product/common parents when it fits",
  );
  assert.equal(
    shortWindowsFixtureParent(14, { testTemp: runDir, commonRepoTmp: commonTmp, budget: budgetFittingTestsOnly }),
    testsDir,
    "must prefer swept tests directory over shorter unswept parents when run-* does not fit",
  );
  assert.equal(
    shortWindowsFixtureParent(14, { testTemp: runDir, commonRepoTmp: commonTmp, budget: budgetFittingFallbackOnly }),
    commonTmp,
    "must fall back to shortest fitting plain directory when neither run-* nor tests fits",
  );

  // Git fallback discovery must prefer a fitting validated product parent
  // before running Git or creating `.tmp`, require a real checkout with
  // Git-ignored `.tmp/`, and never create `.tmp` beside a separate Git dir.
  const gitEnv = isolatedGitEnvironment(fixtureEnv);
  const canonicalPath = (p) => {
    const raw = fs.realpathSync.native(p);
    if (raw.startsWith("\\\\?\\UNC\\")) return `\\\\${raw.slice(8)}`;
    return raw.startsWith("\\\\?\\") ? raw.slice(4) : raw;
  };
  const deepProductDir = join(scratch, "long-user-temp-parent-padding", "termal");
  const deepTestsDir = join(deepProductDir, "tests");
  const deepRunDir = join(deepTestsDir, "run-123456");
  mkdirSync(deepRunDir, { recursive: true });
  const deepProductBytes = Buffer.byteLength(canonicalPath(deepProductDir), "utf8");

  const shortRepo = join(scratch, "r");
  mkdirSync(shortRepo, { recursive: true });
  execFileSync("git", ["init", "-q"], { cwd: shortRepo, env: gitEnv, windowsHide: true });
  const shortRepoTmp = join(shortRepo, ".tmp");
  const shortRepoTmpBytes = Buffer.byteLength(join(canonicalPath(shortRepo), ".tmp"), "utf8");
  assert.ok(shortRepoTmpBytes < deepProductBytes, "short checkout .tmp must be shorter than padded product parent");

  const xdgConfigHome = join(scratch, "xdg");
  mkdirSync(join(xdgConfigHome, "git"), { recursive: true });
  writeFileSync(join(xdgConfigHome, "git", "ignore"), ".tmp/\n");
  const childXdgEnv = { ...fixtureEnv };
  for (const key of Object.keys(childXdgEnv)) {
    if (key.toUpperCase() === "XDG_CONFIG_HOME") delete childXdgEnv[key];
  }
  childXdgEnv.XDG_CONFIG_HOME = xdgConfigHome;

  assert.equal(
    shortWindowsFixtureParent(14, {
      testTemp: deepRunDir,
      repoDir: shortRepo,
      budget: shortRepoTmpBytes + 14,
      env: childXdgEnv,
    }),
    deepProductDir,
    "must not create or select unignored checkout .tmp even when personal XDG git ignore lists .tmp/",
  );
  assert.equal(existsSync(shortRepoTmp), false, "unignored checkout .tmp must not be created");

  writeFileSync(join(shortRepo, ".gitignore"), ".tmp/\n");
  assert.equal(
    shortWindowsFixtureParent(14, {
      testTemp: deepRunDir,
      repoDir: shortRepo,
      budget: deepProductBytes + 14,
      env: childXdgEnv,
    }),
    deepProductDir,
    "must return fitting validated product parent without creating shorter checkout .tmp",
  );
  assert.equal(existsSync(shortRepoTmp), false, "checkout .tmp must not be created when product parent fits");

  const selectedRepoTmp = shortWindowsFixtureParent(14, {
    testTemp: deepRunDir,
    repoDir: shortRepo,
    budget: shortRepoTmpBytes + 14,
    env: childXdgEnv,
  });
  assert.equal(existsSync(shortRepoTmp), true, "verified Git-ignored checkout .tmp must be created when needed");
  assert.equal(
    realpathSync.native(selectedRepoTmp),
    realpathSync.native(shortRepoTmp),
    "must create and select verified Git-ignored checkout .tmp when product parent exceeds budget",
  );

  // A real linked worktree (`--git-dir !== --git-common-dir`) must still
  // resolve the common checkout's verified Git-ignored `.tmp` via its tracked
  // `.gitignore` rule (even when the worktree sits outside `<repoRoot>/.tmp`).
  execFileSync("git", ["add", ".gitignore"], {
    cwd: shortRepo,
    env: gitEnv,
    windowsHide: true,
  });
  execFileSync("git", ["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-qm", "init"], {
    cwd: shortRepo,
    env: gitEnv,
    windowsHide: true,
  });
  const linkedWorktree = join(scratch, "linked-worktree");
  execFileSync("git", ["worktree", "add", "-q", linkedWorktree], {
    cwd: shortRepo,
    env: gitEnv,
    windowsHide: true,
  });
  rmSync(shortRepoTmp, { recursive: true, force: true });
  const selectedFromWorktree = shortWindowsFixtureParent(14, {
    testTemp: deepRunDir,
    repoDir: linkedWorktree,
    budget: shortRepoTmpBytes + 14,
    env: childXdgEnv,
  });
  assert.equal(existsSync(shortRepoTmp), true, "linked worktree must create verified common checkout .tmp when needed");
  assert.equal(
    realpathSync.native(selectedFromWorktree),
    realpathSync.native(shortRepoTmp),
    "linked worktree must still select common checkout .tmp",
  );

  const separateMetaDir = join(scratch, "m");
  const separateGitDir = join(separateMetaDir, ".git");
  const separateCheckout = join(scratch, "sep-work");
  mkdirSync(separateMetaDir, { recursive: true });
  mkdirSync(separateCheckout, { recursive: true });
  execFileSync("git", ["init", "-q", "--separate-git-dir", separateGitDir], {
    cwd: separateCheckout,
    env: gitEnv,
    windowsHide: true,
  });
  mkdirSync(join(separateGitDir, "info"), { recursive: true });
  writeFileSync(join(separateGitDir, "info", "exclude"), ".tmp/\n");
  writeFileSync(join(separateCheckout, ".gitignore"), ".tmp/\n");
  execFileSync("git", ["add", ".gitignore"], {
    cwd: separateCheckout,
    env: gitEnv,
    windowsHide: true,
  });
  execFileSync("git", ["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-qm", "init"], {
    cwd: separateCheckout,
    env: gitEnv,
    windowsHide: true,
  });
  const separateLinkedWorktree = join(scratch, "sep-linked-wt");
  execFileSync("git", ["worktree", "add", "-q", separateLinkedWorktree], {
    cwd: separateCheckout,
    env: gitEnv,
    windowsHide: true,
  });
  const separateMetaTmp = join(separateMetaDir, ".tmp");
  const separateMetaTmpBytes = Buffer.byteLength(join(canonicalPath(separateMetaDir), ".tmp"), "utf8");
  assert.ok(separateMetaTmpBytes < deepProductBytes, "separate metadata parent .tmp must be shorter than padded product parent");

  for (const [label, dir] of [
    ["main checkout with separate .git metadata dir", separateCheckout],
    ["linked worktree outside meta with separate .git metadata dir and info/exclude", separateLinkedWorktree],
  ]) {
    assert.equal(
      shortWindowsFixtureParent(14, {
        testTemp: deepRunDir,
        repoDir: dir,
        budget: separateMetaTmpBytes + 14,
        env: childXdgEnv,
      }),
      deepProductDir,
      `${label}: must not create or select .tmp beside separate .git metadata directory`,
    );
    assert.equal(existsSync(separateMetaTmp), false, `${label}: separate Git metadata parent .tmp must never be created`);
  }
});
});
