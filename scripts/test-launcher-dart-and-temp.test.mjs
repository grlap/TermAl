// Exercises Dart SDK forwarding and repository-local temp isolation for the test launcher.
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
import { withHostedRegistrationFixture } from "./test-launcher-registration-fixtures.mjs";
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

const execFileAsync = promisify(execFile);

function dartSdkFixture(root, env) {
  const windows = process.platform === "win32";
  const sdk = join(root, ".git", "SDK tools");
  mkdirSync(sdk);
  const source = join(sdk, "report fixture.json");
  const script = join(sdk, "runner.cjs");
  const bytes = readFileSync(new URL("../src/tests/fixtures/declared-dart/flutter-pass.jsonl", import.meta.url));
  writeFileSync(source, bytes);
  const runnerSource = [
    "const fs = require('node:fs');",
    "const path = require('node:path');",
    "async function run() {",
    "  const args = process.argv.slice(2);",
    "  if (path.basename(process.argv[1]) === 'test') args.unshift('test');",
    "  const reporterIndex = args.indexOf('--file-reporter');",
    "  const report = reporterIndex === -1 ? undefined : args[reporterIndex + 1];",
    "  const { DART_FIXTURE_RELEASE, DART_FIXTURE_OWNER, DART_FIXTURE_ARGV, DART_FIXTURE_EXIT } = process.env;",
    "  fs.writeFileSync(DART_FIXTURE_ARGV, JSON.stringify(args));",
    "  if (DART_FIXTURE_RELEASE) {",
    "    const owner = Number(DART_FIXTURE_OWNER);",
    "    const ownerAlive = () => { if (!Number.isInteger(owner) || owner <= 0) return true; try { process.kill(owner, 0); return true; } catch (error) { return error.code !== 'ESRCH'; } };",
    "    await new Promise((resolve) => {",
    "      const finish = () => { clearInterval(poll); watcher.close(); resolve(); };",
    "      const check = () => { if (fs.existsSync(DART_FIXTURE_RELEASE) || !ownerAlive()) finish(); };",
    "      const watcher = fs.watch(path.dirname(DART_FIXTURE_RELEASE), check);",
    "      const poll = setInterval(check, 25);",
    "      check();",
    "    });",
    "  } else if (report?.startsWith('json:')) {",
    "    fs.copyFileSync(process.env.DART_FIXTURE_REPORT, report.slice(5));",
    "  }",
    "  process.exitCode = Number(DART_FIXTURE_EXIT ?? 0);",
    "}",
    "run().catch(error => { console.error(error); process.exitCode = 1; });",
  ].join("\n");
  writeFileSync(script, runnerSource);
  for (const runner of ["flutter", "dart"]) {
    const wrapper = join(sdk, windows ? runner + ".bat" : runner);
    writeFileSync(wrapper, windows
      ? '@echo off\r\n"%DART_FIXTURE_NODE%" "%DART_FIXTURE_SCRIPT%" %*\r\nexit /b %errorlevel%\r\n'
      : '#!/bin/sh\nexec "$DART_FIXTURE_NODE" "$DART_FIXTURE_SCRIPT" "$@"\n');
    if (!windows) chmodSync(wrapper, 0o755);
  }
  const pathKey = Object.keys(env).find((key) => key.toLowerCase() === "path") ?? "PATH";
  const childEnv = {
    ...env,
    [pathKey]: sdk + delimiter + (env[pathKey] ?? ""),
    DART_FIXTURE_NODE: process.execPath,
    DART_FIXTURE_SCRIPT: script,
    DART_FIXTURE_REPORT: source,
  };
  return { sdk, childEnv, bytes, runnerSource };
}

async function sdkRun(root, command, env, args) {
  return createRun({
    root,
    input: "commit",
    stages: [{ name: "focused", command, args: ["test", ...args] }],
  }, env);
}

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
test("focused Dart SDK forwards native argv and retains its own reporter", async (t) => {
  await repository(t, async (root, env) => {
    const { sdk, childEnv, bytes, runnerSource } = dartSdkFixture(root, env);
    const argvFile = join(sdk, "native-argv.json");
    const windows = process.platform === "win32";
    const options = ["--plain-name", windows ? "sample widget\\" : "sample widget/",
      "--tags", "integration smoke"];
    const runners = windows ? ["flutter", "dart", "dart.exe"] : ["flutter", "dart"];
    for (const runner of runners) {
      let expected = join(sdk, windows ? runner + ".bat" : runner);
      if (runner === "dart.exe") {
        expected = join(sdk, "dart.exe");
        writeNodeStandIn(expected);
        mkdirSync(join(root, ".git", "info"), { recursive: true });
        writeFileSync(join(root, ".git", "info", "exclude"), "/test\n");
        writeFileSync(join(root, "test"), runnerSource);
      }
      const runEnv = { ...childEnv, DART_FIXTURE_ARGV: argvFile };
      // With both installed, the bare Dart command must choose dart.exe.
      const command = runner === "flutter" ? relative(root, join(sdk, "flutter"))
        : runner === "dart" && windows ? join(sdk, "dart") : "dart";
      const runDir = await sdkRun(root, command, runEnv, options);
      const result = await executeRun(runDir, runEnv);
      const [entry] = result.stages;
      const owned = join(realpathSync.native(runDir), "focused.dart.json");
      assert.equal(result.state, "passed", entry.error ?? result.error);
      assert.equal(entry.command[0], expected);
      assert.deepEqual(json(argvFile), ["test", ...options, "--file-reporter", "json:" + owned]);
      assert.deepEqual(entry.command.slice(1), json(argvFile));
      assert.deepEqual(readFileSync(owned), bytes);
      assert.equal(entry.dartReportDigest, "sha256:" + createHash("sha256").update(bytes).digest("hex"));
      assert.equal(entry.tests, undefined);
      assert.ok((await summarize(runDir)).includes(`Dart JSON reporter: ${owned}`));
      assert.deepEqual(json(join(runDir, "request.json")).stages[0].args, ["test", ...options]);
    }
  });
});

test("focused Dart SDK overlapping runs cannot adopt another run's reporter", async (t) => {
  await repository(t, async (root, env) => {
    const { sdk, childEnv, bytes } = dartSdkFixture(root, env);
    const release = join(sdk, "release-first");
    const firstEnv = {
      ...childEnv,
      DART_FIXTURE_ARGV: join(sdk, "first.json"),
      DART_FIXTURE_RELEASE: release,
      DART_FIXTURE_OWNER: String(process.pid),
    };
    const nextEnv = { ...childEnv, DART_FIXTURE_ARGV: join(sdk, "next.json") };
    const firstDir = await sdkRun(root, "flutter", firstEnv, ["--plain-name", "first"]);
    const nextDir = await sdkRun(root, "flutter", nextEnv, ["--plain-name", "second"]);
    let markStarted;
    const started = new Promise((resolve) => { markStarted = resolve; });
    const firstController = new AbortController();
    let firstSettled = false;
    const firstResult = executeRun(firstDir, firstEnv, {
      signal: firstController.signal,
      progress: { onWatching: markStarted },
    }).finally(() => { firstSettled = true; });
    let releaseAttempted = false;
    const releaseFirst = () => {
      if (releaseAttempted) return;
      releaseAttempted = true;
      try {
        writeFileSync(release, "");
      } catch (error) {
        firstController.abort("fixture release write failed");
        throw error;
      }
    };
    t.after(async () => {
      let releaseError;
      try {
        releaseFirst();
      } catch (error) {
        releaseError = error;
      }
      if (!firstSettled) {
        if (t.signal.aborted) firstController.abort("test cancelled");
        await firstResult.catch(() => {});
      }
      if (releaseError) throw releaseError;
    });
    let threw = true;
    try {
      await Promise.race([
        started,
        firstResult.then((result) => { throw new Error(result.error ?? "first runner finished before the overlap"); }),
      ]);
      const next = await executeRun(nextDir, nextEnv);
      assert.equal(next.state, "passed", next.stages[0].error ?? next.error);
      assert.ok(next.stages[0].dartReportDigest);
      assert.deepEqual(readFileSync(join(nextDir, "focused.dart.json")), bytes);
      threw = false;
    } finally {
      let releaseError;
      try {
        releaseFirst();
      } catch (error) {
        releaseError = error;
      }
      if (threw || releaseError) {
        if (threw && !releaseError) firstController.abort("fixture overlap failed");
        await firstResult.catch(() => {});
      }
      if (releaseError && !threw) throw releaseError;
    }
    const first = await firstResult;
    assert.equal(first.state, "passed", first.stages[0].error ?? first.error);
    assert.equal(first.stages[0].dartReportDigest, undefined);
    assert.equal(existsSync(join(firstDir, "focused.dart.json")), false);
    assert.match(await summarize(firstDir), /Dart JSON reporter: unavailable/u);
  });
});

test("focused Dart SDK keeps the nonzero exit and its own reporter", async (t) => {
  await repository(t, async (root, env) => {
    const { sdk, childEnv, bytes } = dartSdkFixture(root, env);
    const runEnv = { ...childEnv, DART_FIXTURE_ARGV: join(sdk, "native-argv.json"), DART_FIXTURE_EXIT: "7" };
    const runDir = await sdkRun(root, "dart", runEnv, []);
    const result = await executeRun(runDir, runEnv);
    assert.equal(result.state, "failed");
    assert.equal(result.exitCode, 7);
    assert.deepEqual(readFileSync(join(runDir, "focused.dart.json")), bytes);
  });
});

test("focused Dart SDK names the supported form for uncredited commands", async (t) => {
  await repository(t, async (root, env) => {
    const { sdk, childEnv, bytes } = dartSdkFixture(root, env);
    const runEnv = { ...childEnv, DART_FIXTURE_ARGV: join(sdk, "native-argv.json") };
    const output = join("ui", "node_modules", "caller report.json");
    mkdirSync(join(root, dirname(output)), { recursive: true });
    for (const extra of [["--file-reporter", "json:" + output], ["--watch"], ["--unlisted"],
      ["test/widgets"], ["--plain-name", "widget", "test/widget_test.dart"]]) {
      const runDir = await sdkRun(root, "dart", runEnv, extra);
      const result = await executeRun(runDir, runEnv);
      assert.equal(result.state, "passed", result.stages[0].error ?? result.error);
      assert.deepEqual(json(runEnv.DART_FIXTURE_ARGV), ["test", ...extra]);
      assert.equal(result.stages[0].dartReportDigest, undefined);
      assert.equal(existsSync(join(runDir, "focused.dart.json")), false);
      assert.match(await summarize(runDir), /Dart Test credit unavailable\..*flutter test.*omit --file-reporter/u);
    }
    assert.deepEqual(readFileSync(join(root, output)), bytes);

    const windows = process.platform === "win32";
    const wrapper = windows
      ? join(process.env.SystemRoot, "System32", "WindowsPowerShell", "v1.0", "powershell.exe")
      : "sh";
    const wrapperArgs = windows
      ? ["-NoProfile", "-NonInteractive", "-Command", "Write-Output 'dart test'"]
      : ["-c", "echo dart test"];
    const runDir = await createRun({
      root,
      input: "commit",
      stages: [{ name: "focused", command: wrapper, args: wrapperArgs }],
    }, runEnv);
    const result = await executeRun(runDir, runEnv);
    assert.equal(result.state, "passed", result.stages[0].error ?? result.error);
    assert.equal(result.stages[0].dartReportDigest, undefined);
    assert.match(await summarize(runDir), /Dart Test credit unavailable\..*flutter test.*omit --file-reporter/u);
  });
});

test("focused Dart SDK refuses renamed Unix executables", {
  skip: process.platform === "win32",
}, async (t) => {
  await repository(t, async (root, env) => {
    const { sdk, childEnv } = dartSdkFixture(root, env);
    const runEnv = { ...childEnv, DART_FIXTURE_ARGV: join(sdk, "native-argv.json") };
    for (const name of ["renamed\\dart", "DART"]) {
      const runner = join(sdk, name);
      writeFileSync(runner, readFileSync(join(sdk, "dart")), { mode: 0o755 });
      const runDir = await sdkRun(root, runner, runEnv, []);
      const result = await executeRun(runDir, runEnv);
      assert.equal(result.state, "passed", result.stages[0].error ?? result.error);
      assert.deepEqual(json(runEnv.DART_FIXTURE_ARGV), ["test"]);
      assert.equal(result.stages[0].dartReportDigest, undefined);
      assert.equal(existsSync(join(runDir, "focused.dart.json")), false);
    }
  });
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
