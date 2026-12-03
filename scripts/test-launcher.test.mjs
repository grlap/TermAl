// Exercises the shared test-launcher contract without running product gates.
import assert from "node:assert/strict";
import childProcess, { execFileSync, spawn } from "node:child_process";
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
import test, { after } from "node:test";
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
import { registerLauncherRegistrationTests, withHostedRegistrationFixture } from "./test-launcher-registration-fixtures.mjs";
import { registerLauncherLifecycleTests } from "./test-launcher-lifecycle-tests.mjs";
import { writeUiBootstrapFixture } from "./test-ui-bootstrap-fixtures.mjs";
import * as launcherSourceMetadata from "./test-launcher.mjs";

const fixtureEnv = {
  ...process.env,
  // A missed fixture override must fail locally, never reach the live host.
  TERMAL_BASE_URL: "http://127.0.0.1:0",
  TERMAL_SESSION_ID: "fixture-owner",
  TERMAL_CLI: process.execPath,
};
// Writes a fixture-owned stand-in for a toolchain executable that runs this
// Node. Windows gets a copy of node.exe, which is self-contained. Elsewhere a
// copied binary may not start: Homebrew's macOS node loads libnode through an
// @rpath relative to its own location, which a copy elsewhere cannot find. A
// one-line exec script stays fixture-owned and never links or modifies the
// installed Node binary.
function writeNodeStandIn(path) {
  if (process.platform === "win32") {
    copyFileSync(process.execPath, path);
    return;
  }
  writeFileSync(path, `#!/bin/sh\nexec '${process.execPath.replaceAll("'", "'\\''")}' "$@"\n`);
  chmodSync(path, 0o755);
}
const launcherScript = fileURLToPath(new URL("./test-launcher.mjs", import.meta.url));
const projectRoot = fileURLToPath(new URL("../", import.meta.url));
// Private launcher copies must include its complete runtime dependency
// closure, including the native helpers selected only when a stage executes.
const copiedLauncherFiles = Object.freeze([
  "test-launcher.mjs", "test-launcher-source.mjs", "test-launcher-input.mjs", "test-launcher-dart-report.mjs",
  "test-launcher-helper-plan.json",
  "test-run-registration.mjs", "test-ui-bootstrap.mjs",
  "source-id-budget.mjs", "source-id-budget-ms.json", "engram-call-budget-ms.json",
  "git-environment.mjs",
  "test-temp-root.mjs", "test-durations.mjs", "node-test-duration-reporter.mjs",
  "test-categories-plan.mjs", "test-counts.mjs", "test-process-owner.mjs",
  "test-command-progress.mjs", "test-run-cancellation.mjs", "test-process-owner-posix.mjs",
  "test-process-owner-windows.mjs",
  "test-process-owner-windows.ps1", "test-process-owner-windows.cs",
]);
const stage = (name, source = "") => ({
  name,
  command: process.execPath,
  args: ["-e", source],
});
const json = (path) => JSON.parse(readFileSync(path, "utf8"));
const logPath = (runDir, entry) => isAbsolute(entry.log) ? entry.log : join(runDir, entry.log);
const GiB = 1024n ** 3n;
const capacity = (bytes) => ({ bavail: bytes, bsize: 1n });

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
    "  const { DART_FIXTURE_RELEASE, DART_FIXTURE_ARGV, DART_FIXTURE_EXIT } = process.env;",
    "  fs.writeFileSync(DART_FIXTURE_ARGV, JSON.stringify(args));",
    "  if (DART_FIXTURE_RELEASE) {",
    "    await new Promise((resolve, reject) => {",
    "      const timer = setTimeout(() => { watcher.close(); reject(new Error('fixture release timed out')); }, 20000);",
    "      const check = () => {",
    "        if (!fs.existsSync(DART_FIXTURE_RELEASE)) return;",
    "        clearTimeout(timer); watcher.close(); resolve();",
    "      };",
    "      const watcher = fs.watch(path.dirname(DART_FIXTURE_RELEASE), check);",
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
    const firstEnv = { ...childEnv, DART_FIXTURE_ARGV: join(sdk, "first.json"), DART_FIXTURE_RELEASE: release };
    const nextEnv = { ...childEnv, DART_FIXTURE_ARGV: join(sdk, "next.json") };
    const firstDir = await sdkRun(root, "flutter", firstEnv, ["--plain-name", "first"]);
    const nextDir = await sdkRun(root, "flutter", nextEnv, ["--plain-name", "second"]);
    let markStarted;
    const started = new Promise((resolve) => { markStarted = resolve; });
    const firstResult = executeRun(firstDir, firstEnv, { progress: { onWatching: markStarted } });
    try {
      await Promise.race([
        started,
        firstResult.then((result) => { throw new Error(result.error ?? "first runner finished before the overlap"); }),
      ]);
      const next = await executeRun(nextDir, nextEnv);
      assert.equal(next.state, "passed", next.stages[0].error ?? next.error);
      assert.ok(next.stages[0].dartReportDigest);
      assert.deepEqual(readFileSync(join(nextDir, "focused.dart.json")), bytes);
    } finally {
      writeFileSync(release, "");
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
// The native capacity reader, captured before any fixture mocks it, so the
// native smoke test can tell a leaked fixture mock from a real measurement.
const nativeStatfsSync = fs.statfsSync;
// Test contexts whose fixture capacity mock repository() already installed.
const statfsMockedContexts = new WeakSet();

// Only isolated fixture processes get this filesystem observation. The outer
// maintained gate reads real capacity; there is no supported override flag.
function writeDiskCapacityFixture(root, bytes = 200n * GiB) {
  const path = join(root, ".git", "disk-capacity-fixture.mjs");
  writeFileSync(path, [
    "import fs from 'node:fs';",
    bytes === null ? "fs.statfsSync = () => { throw new Error('fixture unavailable'); };"
      : `fs.statfsSync = () => ({ bavail: ${bytes}n, bsize: 1n });`,
  ].join("\n"));
  return pathToFileURL(path).href;
}

// The tests wait for their processes by events (exit, close, readiness, a
// barrier file), never by a deadline: a slow host makes them slower, not
// failed. A hang is the runner's to report (HELPER_TEST_HANG_GUARD_MS), and
// the runner then exits the test process (--test-force-exit).
// Fixture processes that wait on a barrier stop once their owner, this test
// process, is gone, so a timed-out or interrupted run leaves none behind; that
// is their only exit besides the barrier. The liveness rule (only ESRCH means
// gone) is processMayBeAlive's in scripts/test-temp-root.mjs; keep the two in
// step. `owner` is a JavaScript expression evaluated in the fixture process.
const ownerAliveSource = (owner = String(process.pid)) => [
  `const owner = ${owner};`,
  "const ownerAlive = () => { try { process.kill(owner, 0); return true; } catch (error) { return error.code !== 'ESRCH'; } };",
];
const untilFileExistsSource = (path, owner) => [
  "const fs = require('node:fs');",
  ...ownerAliveSource(owner),
  `while (!fs.existsSync(${JSON.stringify(path)})) {`,
  "  if (!ownerAlive()) process.exit(4);",
  "  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 10);",
  "}",
].join("\n");
const processGone = (pid) => {
  try {
    process.kill(pid, 0);
    return false;
  } catch (error) {
    return error.code === "ESRCH";
  }
};
// startDetachedRun unreferences its worker, as the product must, so a test
// awaiting that worker's exit holds the event loop open itself meanwhile.
// The interval does nothing and decides nothing.
async function workerExit(detached) {
  const open = setInterval(() => {}, 60_000);
  try {
    return await detached.completion;
  } finally {
    clearInterval(open);
  }
}

// The seed is never handed to a test. Only its committed files and independent
// Git storage are copied; each test creates its own runtime metadata below.
let repositorySeed;
let repositorySeedError;
after(() => {
  if (repositorySeed) removeFixture(repositorySeed);
});

function repositorySeedRoot() {
  if (repositorySeedError) throw repositorySeedError;
  if (repositorySeed) return repositorySeed;
  const directory = join(projectRoot, ".tmp");
  mkdirSync(directory, { recursive: true });
  repositorySeed = mkdtempSync(join(directory, "launcher-repository-seed-"));
  try {
    initializeRepositorySeed(repositorySeed);
  } catch (error) {
    repositorySeedError = error;
    throw error;
  }
  return repositorySeed;
}

function initializeRepositorySeed(root, sourceEnv = fixtureEnv) {
  const env = isolatedGitEnvironment(sourceEnv);
  const nullDevice = process.platform === "win32" ? "NUL" : "/dev/null";
  execFileSync("git", ["init", "--quiet", "--template="], { cwd: root, env });
  for (const [name, value] of [
    ["user.email", "termal-test@example.invalid"],
    ["user.name", "TermAl Test"],
    ["core.autocrlf", "false"],
    ["core.hooksPath", nullDevice],
  ]) {
    execFileSync("git", ["config", name, value], { cwd: root, env });
  }
  writeFileSync(join(root, "tracked.txt"), "baseline\n");
  Object.assign(env, writeUiBootstrapFixture(root, join(root, ".git")));
  execFileSync("git", ["add", "--", "tracked.txt", ".gitignore", "ui/package.json", "ui/package-lock.json"], { cwd: root, env });
  execFileSync("git", ["commit", "--quiet", "--no-gpg-sign", "-m", "baseline"], {
    cwd: root,
    env,
  });
}

async function repository(t, callback, sourceEnv = fixtureEnv, directory = testTempDirectory()) {
  const root = mkdtempSync(join(directory, "launcher-fixture-"));
  removeFixtureOnPass(t, root);
  if (sourceEnv !== fixtureEnv) {
    // The hostile-environment witness must still exercise Git construction,
    // including its hook-capable commit, under the isolated caller environment.
    initializeRepositorySeed(root, sourceEnv);
  } else {
    copyRepositorySeed(root);
  }
  const env = isolatedGitEnvironment(sourceEnv);
  Object.assign(env, writeUiBootstrapFixture(root, join(root, ".git")));
  // Mock once per test context: MockTracker restores in creation order, so a
  // second mock in the same context would restore to the first mock and leak
  // it into every later test of this file.
  if (!statfsMockedContexts.has(t)) {
    statfsMockedContexts.add(t);
    t.mock.method(fs, "statfsSync", () => capacity(200n * GiB));
  }
  env.NODE_OPTIONS = `${env.NODE_OPTIONS ?? ""} --import=${writeDiskCapacityFixture(root)}`.trim();
  await withHostedRegistrationFixture(root, env, (hostedEnv) => callback(root, hostedEnv));
}

function copyRepositorySeed(root) {
  const seed = repositorySeedRoot();
  // No clone, links, alternates, reflogs or seed-owned npm/run state. Index,
  // config, refs and object files belong to this copy even when tests mutate
  // them or add a linked worktree.
  for (const name of ["tracked.txt", ".gitignore", "ui", ".git/HEAD", ".git/config",
    ".git/index", ".git/objects", ".git/refs"]) {
    cpSync(join(seed, name), join(root, name), {
      recursive: true,
      force: false,
      errorOnExist: true,
      filter(path) {
        const entry = lstatSync(path);
        if (!entry.isFile() && !entry.isDirectory()) {
          throw new Error(`Repository seed contains a non-regular entry: ${path}`);
        }
        return true;
      },
    });
  }
}

async function sourceMetadataRepository(t, callback) {
  await repository(t, async (root, env) => {
    mkdirSync(join(root, "scripts"));
    copyFileSync(launcherScript, join(root, "scripts", "test-launcher.mjs"));
    for (const args of [["add", "scripts/test-launcher.mjs"],
      ["commit", "--quiet", "--no-gpg-sign", "-m", "launcher source fixture"]]) {
      execFileSync("git", args, { cwd: root, env, windowsHide: true });
    }
    await callback(root, env);
  });
}

const sourceMetadataPlatform = {
  os: { win32: "windows", darwin: "macos", linux: "linux" }[process.platform],
  arch: { x64: "x86_64", arm64: "aarch64", ia32: "x86" }[process.arch] ?? process.arch,
};

// Source identity is asserted from real, disposable Git repositories. A linked
// worktree's .git is a file; its source must still be the checked-out HEAD tree.
for (const linked of [false, true]) {
  test(`launcher source metadata: exact clean ${linked ? "linked" : "main"} worktree`, async (t) => {
    await sourceMetadataRepository(t, async (main, env) => {
      const root = linked ? join(dirname(main), `${basename(main)}-linked`) : main;
      if (linked) {
        execFileSync("git", ["worktree", "add", "--quiet", "--detach", root, "HEAD"],
          { cwd: main, env, windowsHide: true });
        removeFixtureOnPass(t, root);
        assert.equal(statSync(join(root, ".git")).isFile(), true);
      }
      const git = (args) => execFileSync("git", args,
        { cwd: root, env, encoding: "utf8", windowsHide: true }).trim();
      const expected = { commit: git(["rev-parse", "HEAD"]), tree: git(["rev-parse", "HEAD^{tree}"]),
        launcherVersion: git(["rev-parse", "HEAD:scripts/test-launcher.mjs"]) };
      const runDir = await createRun({ root, stages: [stage("source-witness")] }, env);
      const source = json(join(runDir, "results.json")).source;
      assert.ok(source, "initial persisted results must identify their clean-start source");
      assert.equal(source.commit, expected.commit);
      assert.equal(source.tree, expected.tree);
      assert.equal(source.clean, true);
      assert.equal(source.sourceSchema, 1);
      assert.deepEqual(source.platform, sourceMetadataPlatform);
      assert.equal(source.launcherVersion, expected.launcherVersion);
      assert.match(source.launcherVersion, /^[a-f0-9]{40}$/u);
      assert.match(source.measuredAt, /^\d{4}-\d\d-\d\dT.*Z$/u);
      assert.ok(Number.isFinite(Date.parse(source.measuredAt)));
      assert.equal(source.toolchain, null, "this run reached no Rust preflight");
      assert.equal(source.unknownReason ?? null, null);
      const result = await executeRun(runDir, env);
      assert.equal(result.state, "passed", result.error);
      assert.deepEqual(result.source, source, "execution must retain the start identity");
    });
  });
}

test("launcher source metadata: dirty start cannot assert a clean checkout", async (t) => {
  await sourceMetadataRepository(t, async (root, env) => {
    const commit = execFileSync("git", ["rev-parse", "HEAD"],
      { cwd: root, env, encoding: "utf8" }).trim();
    const tree = execFileSync("git", ["rev-parse", "HEAD^{tree}"],
      { cwd: root, env, encoding: "utf8" }).trim();
    writeFileSync(join(root, "tracked.txt"), "dirty tracked input\n");
    writeFileSync(join(root, "untracked-source.txt"), "untracked input\n");
    const runDir = await createRun({ root, stages: [stage("source-witness")] }, env);
    const source = json(join(runDir, "results.json")).source;
    assert.ok(source, "a dirty run still needs explicit source metadata");
    assert.deepEqual({ commit: source.commit, tree: source.tree, clean: source.clean },
      { commit, tree, clean: false });
    assert.deepEqual(source.platform, sourceMetadataPlatform);
  });
});

test("launcher source metadata: unavailable Git is explicitly unknown, never clean", async (t) => {
  await sourceMetadataRepository(t, async (root, originalEnv) => {
    const env = { ...originalEnv };
    for (const key of Object.keys(env)) if (key.toLowerCase() === "path") delete env[key];
    env.PATH = join(root, ".git", "empty-bin");
    mkdirSync(env.PATH);
    // Allocation still refuses without Git. Exercise only the read-only source
    // capture seam here, so the test cannot manufacture an unregistered run.
    assert.equal(typeof launcherSourceMetadata.captureSourceMetadata, "function",
      "source capture must represent unavailable Git without inventing a checkout identity");
    const source = await launcherSourceMetadata.captureSourceMetadata(root, env);
    assert.equal(source.commit, null);
    assert.equal(source.tree, null);
    assert.equal(source.clean, null);
    assert.equal(source.unknownReason, "git_unavailable");
    assert.equal(source.sourceSchema, 1);
    assert.deepEqual(source.platform, sourceMetadataPlatform);
    assert.equal(source.launcherVersion, null);
    assert.equal(source.toolchain, null);
    assert.ok(Number.isFinite(Date.parse(source.measuredAt)));
    await assert.rejects(createRun({ root, stages: [stage("must-not-run")] }, env),
      /cannot locate Git run directory/u);
    assert.equal(existsSync(join(root, ".git", "review-runs")), false);
  });
});

for (const explicit of [false, true]) {
  for (const [reason, rustupOverride] of [
    ["default", "absent"],
    ["env", "absent"],
    ["directory override", "present"],
    ["toolchain file", "present"],
  ]) {
    test(`launcher source metadata: own preflight ${explicit ? "explicit Cargo" : "PATH Cargo"}, rustup ${reason}`, async (t) => {
      await sourceMetadataRepository(t, async (root, originalEnv) => {
        const bin = join(root, ".git", "source-toolchain-bin");
        mkdirSync(bin);
        const suffix = process.platform === "win32" ? ".exe" : "";
        const cargo = join(bin, `cargo${suffix}`);
        const rustc = join(bin, `rustc${suffix}`);
        const rustup = join(bin, `rustup${suffix}`);
        // Real isolated children fake only toolchain preflight output. They
        // never invoke Rust or write the caller's rustup settings.
        writeNodeStandIn(cargo);
        // Link only the fixture-owned copy, never the installed Node binary.
        linkSync(cargo, rustc);
        linkSync(cargo, rustup);
        const active = {
          default: "fixture-x86_64-pc-windows-msvc (default)",
          env: "fixture-x86_64-pc-windows-msvc (overridden by environment variable RUSTUP_TOOLCHAIN)",
          "directory override": `fixture-x86_64-pc-windows-msvc (directory override for '${root}')`,
          "toolchain file": `fixture-x86_64-pc-windows-msvc (overridden by '${join(root, "rust-toolchain.toml")}')`,
        }[reason];
        const spawnPreflight = childProcess.spawn;
        t.mock.method(childProcess, "spawn", (command, args, options) => {
          const tool = basename(command).replace(/\.exe$/iu, "");
          const output = tool === "rustup" && args.join(" ") === "show active-toolchain" ? active
            : args.includes("--version") && (tool === "rustc" || tool === "cargo" && args[0] === "rustc")
              ? "rustc 1.98.1 (fixture)"
              : tool === "cargo" && args.includes("--version") ? "cargo 1.98.1 (fixture)" : undefined;
          // Only the fixture's preflight process is substituted; its stdout
          // still crosses the real child pipe and is saved by runCommand.
          return output === undefined ? spawnPreflight(command, args, options)
            : spawnPreflight(process.execPath, ["-e", `console.log(${JSON.stringify(output)})`], options);
        });
        syncBuiltinESMExports();
        t.after(() => { t.mock.restoreAll(); syncBuiltinESMExports(); });
        const env = { ...originalEnv };
        const callerPath = Object.entries(env).find(([key]) => key.toLowerCase() === "path")?.[1] ?? "";
        for (const key of Object.keys(env)) if (key.toLowerCase() === "path") delete env[key];
        env.PATH = `${bin}${process.platform === "win32" ? ";" : ":"}${callerPath}`;
        delete env.TERMAL_TEST_CARGO;
        delete env.RUSTUP_TOOLCHAIN;
        delete env.RUSTC;
        delete env.CARGO_BUILD_RUSTC;
        for (const name of ["RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER",
          "CARGO_BUILD_RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER"]) delete env[name];
        // No Cargo home configuration of this host may select the compiler.
        env.CARGO_HOME = join(root, ".git", "fixture-cargo-home");
        // Nor any ancestor of the fixture, such as a user profile's config.
        env.TERMAL_TEST_CARGO_CONFIG_CEILING = root;
        if (explicit) env.TERMAL_TEST_CARGO = cargo;
        if (reason === "env") env.RUSTUP_TOOLCHAIN = "fixture-x86_64-pc-windows-msvc";
        const runDir = await createRun({ root, needsCargo: true,
          stages: [{ name: "cargo-check", command: "cargo", args: ["-e", "process.exit(0)"] }],
        }, env);
        const result = await executeRun(runDir, env);
        assert.equal(result.state, "passed", result.error);
        assert.ok(result.source?.toolchain, "persist the toolchain from the actual preflight");
        assert.deepEqual(result.source.toolchain, {
          cargoVersion: "cargo 1.98.1 (fixture)",
          rustcVersion: "rustc 1.98.1 (fixture)",
          cargoExecutable: result.source.toolchain.cargoExecutable,
          source: explicit ? "TERMAL_TEST_CARGO" : "PATH",
          rustupOverride,
          resolvedToolchain: "fixture-x86_64-pc-windows-msvc",
          rustupReason: reason,
        });
        assert.ok(isAbsolute(result.source.toolchain.cargoExecutable));
        assert.equal(realpathSync.native(result.source.toolchain.cargoExecutable), realpathSync.native(cargo));
        assert.ok(result.source.toolchain.cargoExecutable.length <= 4096);
        // Cargo's own probe gates the run; rustc and rustup are provenance
        // only, recorded apart where no failure reader takes them for the
        // run's failure.
        assert.deepEqual(result.preflight.map(({ name }) => name), ["cargo"]);
        for (const [name, probes] of [["cargo", result.preflight], ["rustc", result.toolchainProbes]]) {
          const probe = probes.find((entry) => entry.name === name);
          assert.ok(probe, `${name} provenance needs a recorded preflight`);
          assert.equal(probe.code, 0);
          assert.equal(readFileSync(probe.log, "utf8").trim(), `${name} 1.98.1 (fixture)`);
          assert.ok(probe.command.includes("--version"));
        }
        const rustupProbe = result.toolchainProbes.find((entry) => entry.name === "rustup");
        assert.ok(rustupProbe, "resolved override evidence comes from this run root's preflight");
        assert.equal(rustupProbe.cwd, root);
        assert.equal(rustupProbe.code, 0);
        assert.deepEqual(rustupProbe.command.slice(1), ["show", "active-toolchain"]);
        assert.equal(readFileSync(rustupProbe.log, "utf8").trim(), active);
        assert.deepEqual(json(join(runDir, "results.json")).source, result.source);
      });
    });
  }
}

test("launcher source metadata: failed Rust preflight cannot claim a known toolchain", async (t) => {
  await sourceMetadataRepository(t, async (root, originalEnv) => {
    const env = { ...originalEnv, TERMAL_TEST_CARGO: process.execPath };
    const spawnPreflight = childProcess.spawn;
    const preflight = t.mock.method(childProcess, "spawn", (command, args, options) => (
      command === process.execPath && args.join(" ") === "--version"
        ? spawnPreflight(command, ["-e", "process.exit(7)"], options)
        : spawnPreflight(command, args, options)
    ));
    syncBuiltinESMExports();
    t.after(() => { preflight.mock.restore(); syncBuiltinESMExports(); });
    const runDir = await createRun({ root, needsCargo: true,
      stages: [{ name: "cargo-check", command: "cargo", args: ["-e", "process.exit(0)"] }],
    }, env);
    const result = await executeRun(runDir, env);
    assert.equal(result.state, "failed");
    assert.deepEqual(result.stages.map((entry) => entry.state), ["unrun"]);
    assert.ok(result.source?.toolchain, "failed preflight needs explicit provenance failure");
    assert.equal(result.source.toolchain.unknownReason, "preflight_failed");
    assert.equal(result.source.toolchain.source, "TERMAL_TEST_CARGO");
    assert.equal(result.source.toolchain.cargoVersion, null);
    assert.equal(result.source.toolchain.rustcVersion, null);
    assert.equal(realpathSync.native(result.source.toolchain.cargoExecutable), realpathSync.native(process.execPath));
  });
});

// The compiler named in the record is the one Cargo uses. RUSTC selects it;
// a Cargo configuration's build.rustc is not resolved, and neither is a
// default rustc beside Cargo that differs from the one on PATH: the version
// stays unknown. A Cargo with no rustup beside it is not described by
// whatever rustup is elsewhere. Every tool is a fixture-owned copy in a
// fixture directory, and only the probes' output is substituted.
// `failing` names tools whose provenance probe exits nonzero.
async function compilerSelectionFixture(t, root, originalEnv, { failing = [] } = {}) {
  const bin = join(root, ".git", "compiler-fixture-bin");
  const other = join(root, ".git", "compiler-fixture-other");
  mkdirSync(bin);
  mkdirSync(other);
  const suffix = process.platform === "win32" ? ".exe" : "";
  const cargo = join(bin, `cargo${suffix}`);
  writeNodeStandIn(cargo);
  const sibling = join(bin, `rustc${suffix}`);
  const override = join(other, `rustc-override${suffix}`);
  const onPath = join(other, `rustc${suffix}`);
  const spawnProbe = childProcess.spawn;
  t.mock.method(childProcess, "spawn", (command, args, options) => {
    const tool = basename(command).replace(/\.exe$/iu, "");
    const probe = args.includes("--version") || args.join(" ") === "show active-toolchain";
    if (probe && failing.includes(tool)) {
      return spawnProbe(process.execPath, ["-e", "process.exit(3)"], options);
    }
    const output = args.includes("--version") ? {
      cargo: "cargo 1.98.1 (fixture)",
      rustc: `rustc 1.98.1 (${dirname(command) === bin ? "sibling" : "path"})`,
      "rustc-override": "rustc 1.97.0 (override)",
    }[tool] : undefined;
    return output === undefined ? spawnProbe(command, args, options)
      : spawnProbe(process.execPath, ["-e", `console.log(${JSON.stringify(output)})`], options);
  });
  syncBuiltinESMExports();
  t.after(() => { t.mock.restoreAll(); syncBuiltinESMExports(); });
  const env = { ...originalEnv, TERMAL_TEST_CARGO: cargo,
    CARGO_HOME: join(root, ".git", "fixture-cargo-home"),
    // No ancestor of the fixture, such as a user profile's config, may count.
    TERMAL_TEST_CARGO_CONFIG_CEILING: root };
  delete env.RUSTC;
  delete env.CARGO_BUILD_RUSTC;
  // A host's compiler wrapper would leave every compiler unknown.
  for (const name of ["RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER",
    "CARGO_BUILD_RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER"]) delete env[name];
  const pathKey = Object.keys(env).find((key) => key.toLowerCase() === "path") ?? "PATH";
  return { env, pathKey, bin, other, cargo, sibling, override, onPath };
}

async function runCompilerSelection(root, env) {
  const runDir = await createRun({ root, needsCargo: true,
    stages: [{ name: "cargo-check", command: "cargo", args: ["-e", "process.exit(0)"] }],
  }, env);
  const result = await executeRun(runDir, env);
  assert.equal(result.state, "passed", result.error);
  assert.deepEqual(result.preflight.map(({ name }) => name), ["cargo"]);
  const { toolchain } = result.source;
  assert.equal(toolchain.cargoVersion, "cargo 1.98.1 (fixture)");
  assert.equal(toolchain.rustupReason, "rustup_not_beside_cargo");
  assert.equal(toolchain.rustupOverride, "unknown");
  assert.equal(toolchain.resolvedToolchain, null);
  return result;
}

test("launcher source metadata: RUSTC names the compiler probed", async (t) => {
  await sourceMetadataRepository(t, async (root, originalEnv) => {
    const fixture = await compilerSelectionFixture(t, root, originalEnv);
    linkSync(fixture.cargo, fixture.override);
    linkSync(fixture.cargo, fixture.sibling);
    const result = await runCompilerSelection(root, { ...fixture.env, RUSTC: fixture.override });
    assert.equal(result.source.toolchain.rustcVersion, "rustc 1.97.0 (override)");
    assert.equal(result.source.toolchain.unknownReason ?? null, null);
    const rustc = result.toolchainProbes.find(({ name }) => name === "rustc");
    assert.equal(realpathSync.native(rustc.command[0]), realpathSync.native(fixture.override));
  });
});

test("launcher source metadata: a Cargo configuration's build.rustc leaves the compiler unknown", async (t) => {
  await sourceMetadataRepository(t, async (root, originalEnv) => {
    const fixture = await compilerSelectionFixture(t, root, originalEnv);
    linkSync(fixture.cargo, fixture.sibling);
    mkdirSync(join(root, ".cargo"));
    writeFileSync(join(root, ".cargo", "config.toml"), "[build]\nrustc = \"fixture-rustc\"\n");
    const result = await runCompilerSelection(root, fixture.env);
    assert.equal(result.source.toolchain.rustcVersion, null);
    assert.equal(result.source.toolchain.unknownReason, "rustc_selection_unsupported");
    assert.equal(result.toolchainProbes.some(({ name }) => name === "rustc"), false);
  });
});

test("launcher source metadata: RUSTC and CARGO_BUILD_RUSTC naming different compilers leave it unknown", async (t) => {
  await sourceMetadataRepository(t, async (root, originalEnv) => {
    const fixture = await compilerSelectionFixture(t, root, originalEnv);
    linkSync(fixture.cargo, fixture.override);
    linkSync(fixture.cargo, fixture.onPath);
    const conflicting = await runCompilerSelection(root,
      { ...fixture.env, RUSTC: fixture.override, CARGO_BUILD_RUSTC: fixture.onPath });
    assert.equal(conflicting.source.toolchain.rustcVersion, null);
    assert.equal(conflicting.source.toolchain.unknownReason, "rustc_resolution_ambiguous");
    assert.equal(conflicting.toolchainProbes.some(({ name }) => name === "rustc"), false);
    // Both naming the same compiler is no conflict.
    const agreeing = await runCompilerSelection(root,
      { ...fixture.env, RUSTC: fixture.override, CARGO_BUILD_RUSTC: fixture.override });
    assert.equal(agreeing.source.toolchain.rustcVersion, "rustc 1.97.0 (override)");
  });
});

test("launcher source metadata: a compiler wrapper leaves even RUSTC's compiler unknown", async (t) => {
  await sourceMetadataRepository(t, async (root, originalEnv) => {
    const fixture = await compilerSelectionFixture(t, root, originalEnv);
    linkSync(fixture.cargo, fixture.override);
    const result = await runCompilerSelection(root,
      { ...fixture.env, RUSTC: fixture.override, RUSTC_WRAPPER: "fixture-wrapper" });
    assert.equal(result.source.toolchain.rustcVersion, null);
    assert.equal(result.source.toolchain.unknownReason, "rustc_selection_unsupported");
    assert.equal(result.toolchainProbes.some(({ name }) => name === "rustc"), false);
  });
});

test("launcher source metadata: failing rustc and rustup probes leave provenance unknown and the gate passing", async (t) => {
  await sourceMetadataRepository(t, async (root, originalEnv) => {
    const fixture = await compilerSelectionFixture(t, root, originalEnv, { failing: ["rustc", "rustup"] });
    const suffix = process.platform === "win32" ? ".exe" : "";
    linkSync(fixture.cargo, fixture.sibling);
    linkSync(fixture.cargo, join(fixture.bin, `rustup${suffix}`));
    const env = { ...fixture.env };
    env[fixture.pathKey] = `${fixture.bin}${delimiter}${env[fixture.pathKey] ?? ""}`;
    const runDir = await createRun({ root, needsCargo: true,
      stages: [{ name: "cargo-check", command: "cargo", args: ["-e", "process.exit(0)"] }],
    }, env);
    const result = await executeRun(runDir, env);
    assert.equal(result.state, "passed", result.error);
    // Only Cargo's own probe gates the run; the failed provenance probes are
    // recorded apart, never as the run's failure.
    assert.deepEqual(result.preflight.map(({ name, code }) => ({ name, code })), [{ name: "cargo", code: 0 }]);
    assert.deepEqual(result.toolchainProbes.map(({ name, code }) => ({ name, code })),
      [{ name: "rustc", code: 3 }, { name: "rustup", code: 3 }]);
    const { toolchain } = result.source;
    assert.equal(toolchain.cargoVersion, "cargo 1.98.1 (fixture)");
    assert.equal(toolchain.rustcVersion, null);
    assert.equal(toolchain.unknownReason, "rustc_failed");
    assert.equal(toolchain.rustupReason, "rustup_failed");
    assert.equal(toolchain.rustupOverride, "unknown");
    assert.equal(toolchain.resolvedToolchain, null);
  });
});

test("launcher source metadata: a sibling rustc that differs from PATH's is never attributed", async (t) => {
  await sourceMetadataRepository(t, async (root, originalEnv) => {
    const fixture = await compilerSelectionFixture(t, root, originalEnv);
    linkSync(fixture.cargo, fixture.sibling);
    writeNodeStandIn(fixture.onPath);
    const env = { ...fixture.env };
    env[fixture.pathKey] = `${fixture.other}${delimiter}${env[fixture.pathKey] ?? ""}`;
    const ambiguous = await runCompilerSelection(root, env);
    assert.equal(ambiguous.source.toolchain.rustcVersion, null);
    assert.equal(ambiguous.source.toolchain.unknownReason, "rustc_resolution_ambiguous");
    // The same file beside Cargo and first on PATH is unambiguous.
    env[fixture.pathKey] = `${fixture.bin}${delimiter}${fixture.env[fixture.pathKey] ?? ""}`;
    const resolved = await runCompilerSelection(root, env);
    assert.equal(resolved.source.toolchain.rustcVersion, "rustc 1.98.1 (sibling)");
  });
});

test("launcher source metadata: a worker startup failure keeps the measured source", async (t) => {
  await sourceMetadataRepository(t, async (root, env) => {
    const runDir = await createRun({ root, stages: [stage("source-witness")] }, env);
    const measured = json(join(runDir, "results.json")).source;
    // An invalid request fails the worker before it reads results itself.
    const request = json(join(runDir, "request.json"));
    writeFileSync(join(runDir, "request.json"), JSON.stringify({ ...request, stages: [] }));
    const failed = await executeRun(runDir, env);
    assert.equal(failed.state, "failed");
    assert.match(failed.error, /worker startup failed/u);
    assert.deepEqual(failed.source, measured);
    assert.deepEqual(json(join(runDir, "results.json")).source, measured);
  });
});

test("launcher source metadata: an unreadable startup record says the source is unrecoverable", async (t) => {
  await sourceMetadataRepository(t, async (root, env) => {
    const runDir = await createRun({ root, stages: [stage("source-witness")] }, env);
    const request = json(join(runDir, "request.json"));
    writeFileSync(join(runDir, "request.json"), JSON.stringify({ ...request, stages: [] }));
    writeFileSync(join(runDir, "results.json"), "not json");
    const failed = await executeRun(runDir, env);
    assert.equal(failed.state, "failed");
    assert.equal(failed.source.unknownReason, "source_unrecoverable");
    assert.equal(failed.source.clean, null);
    assert.equal(failed.source.commit, null);
  });
});

// A reader rebuilds every recorded stage command from the request's stages
// and the run's recorded host bindings alone (scripts/test-launcher-plan.test.mjs
// covers the full gate's plan on other platforms).
test("recorded stage entries equal those rebuilt from the run's host bindings", async (t) => {
  await repository(t, async (root, env) => {
    mkdirSync(join(root, "ui"), { recursive: true });
    const stages = [
      // The reporter flags the launcher appends follow `--`, so Node passes
      // them to the script instead of reading them as its own options.
      { name: "reported", command: process.execPath, args: ["-e", "process.exit(0)", "--"],
        durationReport: "vitest-json", cwd: "ui" },
      stage("plain", "process.exit(0)"),
      // Every accepted stage name is its own binding, `__proto__` included.
      stage("__proto__", "process.exit(0)"),
    ];
    const runDir = await createRun({ root, stages }, env);
    const result = await executeRun(runDir, env);
    assert.equal(result.state, "passed", result.error);
    const request = json(join(runDir, "request.json"));
    const bound = { reported: process.execPath, plain: process.execPath };
    Object.defineProperty(bound, "__proto__", { value: process.execPath, enumerable: true });
    assert.deepEqual({ ...json(join(runDir, "results.json")).hostBindings.executables }, bound);
    assert.equal(Object.hasOwn(result.hostBindings.executables, "__proto__"), true);
    const expected = expectedStageEntries(request.stages, {
      platform: process.platform,
      root: request.root,
      runDir,
      reporterUrl: result.hostBindings.durationReporterUrl,
      executables: result.hostBindings.executables,
    });
    assert.deepEqual(result.stages.map(({ name, command, cwd }) => ({ name, command, cwd })), expected);
    // One changed argument is a different gate.
    const altered = structuredClone(request.stages);
    altered[1].args[1] = "process.exit(1)";
    assert.notDeepEqual(result.stages.map(({ name, command, cwd }) => ({ name, command, cwd })),
      expectedStageEntries(altered, { platform: process.platform, root: request.root, runDir,
        reporterUrl: result.hostBindings.durationReporterUrl, executables: result.hostBindings.executables }));
  });
});

async function isolatedDetachedRepository(t, callback) {
  await repository(t, async (root, env) => {
    const notificationMarker = join(root, ".git", "notifications.jsonl");
    writeFileSync(join(root, "mailbox"), [
      "const fs = require('node:fs');",
      "const path = require('node:path');",
      "const marker = process.env.FIXTURE_NOTIFICATION_MARKER;",
      "const expected = Number(process.env.FIXTURE_NOTIFICATION_BARRIER || '1');",
      "fs.writeFileSync(path.join(path.dirname(marker), `notify-ready-${process.pid}`), 'ready');",
      ...ownerAliveSource(),
      "while (fs.readdirSync(path.dirname(marker)).filter((name) => name.startsWith('notify-ready-')).length < expected) {",
      "  if (!ownerAlive()) throw new Error('notification fixture barrier: its test process is gone');",
      "  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 10);",
      "}",
      "const args = process.argv.slice(2);",
      "const messageFile = args[args.indexOf('--message-file') + 1];",
      "fs.appendFileSync(marker, `${JSON.stringify({ args, body: fs.readFileSync(messageFile, 'utf8') })}\\n`);",
    ].join("\n"));
    await callback(
      root,
      { ...env, FIXTURE_NOTIFICATION_MARKER: notificationMarker },
      notificationMarker,
    );
  });
}

registerLauncherRegistrationTests({ repository, isolatedDetachedRepository, stage, workerExit, copiedLauncherFiles });
registerLauncherLifecycleTests({ repository, stage, json, isolatedDetachedRepository, copiedLauncherFiles });

test("disk space native filesystem smoke reports capacity without imposing a threshold", () => {
  assert.equal(fs.statfsSync, nativeStatfsSync, "a fixture statfs mock leaked into the native smoke test");
  const root = realpathSync(projectRoot);
  const result = diskSpacePreflight({ root, full: false },
    join(root, ".tmp", "disk-capacity-smoke", "not-created"), {});
  for (const entry of result.locations) {
    assert.notEqual(entry.state, "unknown", JSON.stringify(entry));
    assert.match(entry.availableBytes, /^\d+$/u);
    assert.ok(existsSync(entry.measuredPath));
  }
  assert.equal(result.error, undefined, "even zero available bytes is only a warning for this smoke test");
});

for (const platform of ["win32", "linux"]) {
  for (const name of ["cargo_target_dir", "cArGo_BuIlD_tArGeT_dIr"]) {
    test(`disk space Cargo environment casing: ${platform} ${name}`, () => {
      const root = realpathSync(projectRoot);
      const alternate = join(root, "alternate-output-volume");
      const paths = [];
      const report = diskSpacePreflight({ root, full: true, needsCargo: true }, root,
        { [name]: alternate }, {
          platform,
          statfs: (path) => {
            paths.push(path);
            return capacity((path === alternate ? 49n : 200n) * GiB);
          },
        });
      assert.equal(paths.includes(alternate), platform === "win32");
      assert.equal(Boolean(report.error), platform === "win32");
      if (platform === "win32") {
        assert.equal(report.locations.find(({ path }) => path === alternate).state, "low");
      }
    });
  }
}

test("disk space uses the Windows child-process winner for duplicate Cargo environment keys", () => {
  const root = realpathSync(projectRoot);
  const selected = join(root, "selected-output-volume");
  const discarded = join(root, "discarded-output-volume");
  const report = diskSpacePreflight({ root, full: true, needsCargo: true }, root,
    { cargo_target_dir: discarded, CARGO_TARGET_DIR: selected }, {
      platform: "win32",
      statfs: (path) => capacity((path === selected ? 49n : 200n) * GiB),
    });
  assert.match(report.error, /full gate refused/u);
  assert.ok(report.locations.some(({ path, state }) => path === selected && state === "low"));
  assert.equal(report.locations.some(({ path }) => path === discarded), false);
});

for (const [label, bytes, expected] of [
  ["below floor", 50n * GiB - 1n, "low"],
  ["exact floor", 50n * GiB, "warning"],
  ["below warning", 100n * GiB - 1n, "warning"],
  ["exact warning", 100n * GiB, "ok"],
  ["above safe integer range", 2n ** 60n, "ok"],
]) {
  test(`disk space preflight boundaries: ${label}`, () => {
    const root = projectRoot;
    const result = diskSpacePreflight({ root, full: true }, root, {}, {
      statfs: (path, options) => {
        assert.equal(path, root);
        assert.deepEqual(options, { bigint: true });
        // bfree is deliberately ample: only caller-available blocks count.
        return { bsize: 1n, bavail: bytes, bfree: 1000n * GiB };
      },
    });
    assert.equal(result.locations[0].state, expected);
    assert.equal(result.locations[0].availableBytes, String(bytes));
    assert.equal(Boolean(result.error), expected === "low");
    assert.equal(result.warnings.length, expected === "ok" ? 0 : 1);
    assert.equal(result.warningThresholdBytes, String(DISK_SPACE_WARNING_BYTES));
    assert.equal(result.fullGateFloorBytes, String(FULL_GATE_DISK_FLOOR_BYTES));
    assert.doesNotThrow(() => JSON.stringify(result));
  });
}

test("disk space preflight measures missing Cargo paths at their existing ancestor and checks metadata separately", () => {
  const root = realpathSync(projectRoot);
  const missing = join(root, "new-output", "target");
  const metadata = join(root, ".git");
  const calls = [];
  const result = diskSpacePreflight({ root, full: true, needsCargo: true }, metadata,
    { CARGO_TARGET_DIR: missing, CARGO_BUILD_TARGET_DIR: "build-output" }, {
      statfs: (path) => {
        calls.push(path);
        if ([missing, dirname(missing), join(root, "build-output")].includes(path)) {
          throw Object.assign(new Error("not created"), { code: "ENOENT" });
        }
        return { bavail: path === metadata ? 49n * GiB / 4096n : 200n * GiB / 4096n, bsize: 4096n };
      },
    });
  assert.deepEqual(result.locations.map(({ measuredPath }) => measuredPath), [root, metadata, root, root]);
  assert.equal(result.locations[1].state, "low");
  assert.equal(result.locations[1].availableBytes, String(49n * GiB));
  assert.match(result.error, /full gate refused/u);
  assert.ok(calls.includes(missing));
});

for (const [label, statfs] of [
  ["unavailable", () => { throw Object.assign(new Error("PRIVATE details"), { code: "EACCES" }); }],
  ["negative blocks", () => ({ bavail: -1n, bsize: 4096n })],
  ["zero block size", () => ({ bavail: 1n, bsize: 0n })],
  ["non-BigInt blocks", () => ({ bavail: Number.NaN, bsize: 4096n })],
]) {
  test(`disk space preflight refuses unknown full-gate capacity: ${label}`, () => {
    const result = diskSpacePreflight({ root: projectRoot, full: true }, projectRoot, {}, { statfs });
    assert.equal(result.locations[0].state, "unknown");
    assert.equal(result.locations[0].reason, label === "unavailable" ? "EACCES" : "invalid-capacity");
    assert.match(result.error, /unknown capacity/u);
    assert.match(result.warnings[0], /could not be established/u);
    assert.doesNotMatch(result.warnings[0], /clean inactive/u);
    assert.doesNotMatch(JSON.stringify(result), /PRIVATE/u);
  });
}

for (const [full, observationFails] of [[true, false], [true, true], [false, false], [false, true]]) test(
  `cancellation posted at the end of a ${observationFails ? "failed" : "successful"} source observation prevents readiness (${full ? "full" : "focused"})`,
  async (t) => {
    await isolatedDetachedRepository(t, async (root, env) => {
      const runDir = await createRun({ root, full, detached: true,
        stages: [stage("must-not-run")], notifyTo: "fixture-coordinator",
      }, env);
      const key = "d".repeat(64);
      let ready = false;
      let posted = false;
      t.mock.timers.enable({ apis: ["setInterval"] });
      const result = await executeRun(runDir, env, {
        cancellationController: new AbortController(), cancellationKey: key,
        diskSpace: { statfs: () => capacity(200n * GiB) },
        onReady: () => { ready = true; },
        observeSource: async (...args) => {
          const observed = observationFails ? undefined : await captureCommitInputStatus(...args);
          requestRunCancellation(runDir, json(join(runDir, "request.json")),
            json(join(runDir, "results.json")), key, false);
          posted = true;
          if (observationFails) throw new Error("fixture source observation timeout");
          return observed;
        },
      });
      assert.equal(posted, true, result.error);
      assert.equal(ready, false);
      assert.equal(result.cancelled, true);
      assert.equal(result.stages[0].state, "unrun");
    });
  },
);

test("detached setup failure closes before readiness and sends one named terminal failure", async (t) => {
  await isolatedDetachedRepository(t, async (root, sourceEnv, notificationMarker) => {
    const env = { ...sourceEnv, FIXTURE_UI_MODE: "fail" };
    const marker = join(root, ".git", "must-not-run");
    const runDir = await createRun({ root, full: true, detached: true,
      stages: [stage("typescript", `require('node:fs').writeFileSync(${JSON.stringify(marker)}, 'ran')`)],
      notifyTo: "fixture-coordinator",
    }, env);
    writeDiskCapacityFixture(root, 200n * GiB);
    await assert.rejects(startDetachedRun(runDir, env), /closed before readiness.*UI dependency setup failed/su);
    const saved = json(join(runDir, "results.json"));
    assert.equal(saved.setupFailure.phase, "npm-ci");
    assert.equal(saved.preflight.find(({ name }) => name === "ui-dependencies").code, 23);
    assert.deepEqual(saved.stages.map(({ state }) => state), ["unrun"]);
    const notifications = readFileSync(notificationMarker, "utf8").trim().split("\n").map(JSON.parse);
    assert.equal(notifications.length, 1);
    assert.match(notifications[0].body, /^FAIL /u);
    assert.match(notifications[0].body, /UI dependency setup failed \(npm-ci\)/u);
    assert.match(readFileSync(join(runDir, "launcher.log"), "utf8"), /UI dependency setup failed/u);
    assert.equal(existsSync(marker), false);
  });
});

for (const probeOutcome of ["interrupted", "unresolved", "reaped launch error"]) test(
  `an owned compiler probe with ${probeOutcome} ${probeOutcome === "reaped launch error" ? "stays advisory" : "prevents full-run readiness"}`,
  async (t) => {
  await isolatedDetachedRepository(t, async (root, sourceEnv) => {
    const env = { ...sourceEnv, TERMAL_TEST_CARGO: process.execPath, RUSTC: process.execPath,
      TERMAL_TEST_CARGO_CONFIG_CEILING: root };
    for (const name of ["CARGO_BUILD_RUSTC", "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER",
      "CARGO_BUILD_RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER"]) delete env[name];
    const runDir = await createRun({ root, full: true, detached: true, needsCargo: true,
      stages: [stage("unused")], notifyTo: "fixture-coordinator",
    }, env);
    const controller = new AbortController();
    const reaped = probeOutcome === "reaped launch error";
    const interrupted = probeOutcome === "interrupted";
    let probeStarted = false;
    let ready = false;
    const result = await executeRun(runDir, env, {
      cancellationController: controller, cancellationKey: "c".repeat(64),
      diskSpace: { statfs: () => capacity(200n * GiB) },
      onReady: () => { ready = true; },
      ownedCommand: (command, args, settings) => {
        if (!settings.log.endsWith("preflight-rustc.log")) return runOwnedCommand(command, args, settings);
        if (interrupted) {
          return runOwnedCommand(command, ["-e", "setInterval(() => {}, 1000)"], settings);
        }
        probeStarted = true;
        writeFileSync(settings.log, reaped ? "fixture executable refused to start" : "fixture probe cleanup was unconfirmed");
        settings.onOwner({ pid: 4242, nonce: "fixture-probe", ledger: `${settings.log}.owner-result.json` });
        return { code: 1, signal: null, ...(reaped ? { error: "fixture executable refused to start" } : {}),
          cleanup: { state: reaped ? "reaped" : "unresolved", trigger: "fixture", pids: [] } };
      },
      progress: { onWatching(_pid, name) {
        if (name === "rustc") {
          probeStarted = true;
          controller.abort("fixture interrupted active compiler probe");
        }
      } },
    });
    assert.equal(probeStarted, true, result.error);
    assert.equal(ready, reaped);
    assert.equal(Boolean(result.interrupted), interrupted);
    assert.equal(result.toolchainProbes[0].state, "failed");
    assert.equal(result.stages[0].state, reaped ? "passed" : "unrun");
    assert.equal(result.state, reaped ? "passed" : "failed");
    if (probeOutcome === "unresolved") {
      assert.match(result.error, /preflight cleanup could not be confirmed/u);
      assert.match(await summarize(runDir), /toolchain probe rustc: [^\n]+\ncleanup=unresolved/u);
    }
  });
});

for (const detached of [false, true]) {
  for (const unavailable of [false, true]) {
    test(`disk space refusal leaves ${detached ? "detached" : "foreground"} full gate unrun: ${unavailable ? "unknown" : "below floor"}`, async (t) => {
      await isolatedDetachedRepository(t, async (root, env, notificationMarker) => {
        const marker = join(root, ".git", "must-not-run");
        const runDir = await createRun({ root, full: true, detached, needsCargo: true,
          stages: [stage("rust-tests", `require('node:fs').writeFileSync(${JSON.stringify(marker)}, 'ran')`)],
          ...(detached ? { notifyTo: "fixture-coordinator" } : {}),
        }, env);
        const statfs = () => {
          if (unavailable) throw new Error("unavailable");
          return capacity(49n * GiB);
        };
        if (detached) {
          // The real detached worker gets a native-fs fixture, not an env bypass.
          writeDiskCapacityFixture(root, unavailable ? null : 49n * GiB);
          await assert.rejects(startDetachedRun(runDir, env), /closed before readiness/u);
          const notifications = readFileSync(notificationMarker, "utf8").trim().split("\n").map((line) => JSON.parse(line));
          assert.equal(notifications.length, 1);
          assert.match(notifications[0].body, /^FAIL /u);
          assert.match(notifications[0].body, /disk-space preflight/u);
          assert.match(readFileSync(join(runDir, "launcher.log"), "utf8"), /Disk space:/u);
        } else {
          t.mock.method(console, "error", () => {});
          await executeRun(runDir, env, { diskSpace: { statfs } });
        }
        const result = json(join(runDir, "results.json"));
        assert.equal(result.state, "failed");
        assert.equal(result.exitCode, 1);
        assert.ok(result.ended);
        assert.equal(result.failureInvestigation.status, "required");
        assert.match(result.error, /disk-space preflight/u);
        assert.ok(result.diskSpace.locations.every(({ state }) => state === (unavailable ? "unknown" : "low")));
        assert.equal(json(join(runDir, "request.json")).registration.state, "registered");
        assert.deepEqual(result.preflight, [], "no Cargo executable probe may run");
        assert.deepEqual(result.stages.map(({ state }) => state), ["unrun"]);
        assert.equal(existsSync(join(root, "target")), false);
        assert.equal(existsSync(marker), false);
        assert.match(await summarize(runDir), /Disk space:/u);
      });
    });
  }
}

test("disk space warning permits the exact full-gate floor and does not block a focused run", async (t) => {
  await repository(t, async (root, env) => {
    const warnings = [];
    t.mock.method(console, "error", (message) => warnings.push(message));
    for (const [full, bytes] of [[true, 50n * GiB], [false, 1n]]) {
      const runDir = await createRun({ root, full, stages: [stage("fixture")] }, env);
      const result = await executeRun(runDir, env, { diskSpace: { statfs: () => capacity(bytes) } });
      assert.equal(result.state, "passed");
      assert.equal(result.diskSpace.error, undefined);
      assert.ok(result.diskSpace.warnings.length > 0);
      assert.match(await summarize(runDir), /warning below 100 GiB/u);
    }
    assert.ok(warnings.length > 0);
  });
});

test("required stages preserve the TermAl six-gate order and direct JavaScript entrypoints", () => {
  for (const platform of ["win32", "linux"]) {
    const stages = requiredStages(platform, { ...process.env, ProgramFiles: "C:\\Program Files" });
    assert.deepEqual(stages.map(({ name }) => name), [
      "fmt",
      "cargo-check",
      "typescript",
      "node-helper-tests",
      "rust-tests",
      "vitest",
    ]);
    assert.deepEqual([stages[0].command, ...stages[0].args], ["cargo", "fmt", "--check"]);
    assert.deepEqual([stages[1].command, ...stages[1].args], ["cargo", "check"]);
    assert.deepEqual(stages[2].args, ["node_modules/typescript/bin/tsc", "--noEmit"]);
    assert.equal(stages[2].cwd, "ui");
    assert.deepEqual(stages[3].args, [
      "--test",
      "--test-force-exit",
      `--test-timeout=${HELPER_TEST_HANG_GUARD_MS}`,
      ...helperTestFiles,
    ]);
    assert.match([stages[4].command, ...stages[4].args].join(" "), platform === "win32"
      ? /Git[\\/]bin[\\/]bash\.exe.*-c.*scripts\/test-rust\.sh/u
      : /^sh scripts\/test-rust\.sh$/u);
    assert.deepEqual(stages[5].args, ["node_modules/vitest/vitest.mjs", "run"]);
    assert.equal(stages[5].cwd, "ui");
    assert.deepEqual(stages.map(({ durationReport }) => durationReport), [
      undefined,
      undefined,
      undefined,
      "node-test-events",
      "unavailable",
      "vitest-json",
    ]);
    assert.match([liveStage(platform, { ...process.env, ProgramFiles: "C:\\Program Files" }).command,
      ...liveStage(platform, { ...process.env, ProgramFiles: "C:\\Program Files" }).args].join(" "),
    /test-rust\.sh.*root_recovery_live.*--ignored.*--test-threads=1/u);
  }
});

for (const formatted of [false, true]) {
  test(`full gate Rust prefix: ${formatted ? "formatted source reaches cargo-check" : "unformatted source fails fmt without rewriting"}`, async (t) => {
    const directory = join(projectRoot, ".tmp", "launcher-format");
    mkdirSync(directory, { recursive: true });
    await repository(t, async (root, env) => {
      writeFileSync(join(root, "Cargo.toml"),
        '[package]\nname = "format-fixture"\nversion = "0.1.0"\nedition = "2024"\n');
      fs.appendFileSync(join(root, ".gitignore"), "/target/\n");
      mkdirSync(join(root, "src"));
      const source = formatted ? "pub fn answer() -> u32 {\n    42\n}\n" : "pub fn answer()->u32{42}\n";
      const path = join(root, "src", "lib.rs");
      writeFileSync(path, source);
      const before = readFileSync(path);
      // Prepare Cargo's own lockfile before source admission. Only build
      // output is ignored; the lockfile and Rust source remain measured.
      execFileSync(env.TERMAL_TEST_CARGO?.trim() || "cargo", ["generate-lockfile", "--offline"],
        { cwd: root, env, windowsHide: true });
      // Run the maintained prefix against a real dependency-free Rust crate.
      // The positive control distinguishes formatting failure from setup failure.
      const runDir = await createRun({ root, full: true, needsCargo: true,
        stages: requiredStages(process.platform, env).slice(0, 2) }, env);
      const result = await executeRun(runDir, env);
      assert.deepEqual(result.stages.map(({ name, state }) => ({ name, state })), [
        { name: "fmt", state: formatted ? "passed" : "failed" },
        { name: "cargo-check", state: formatted ? "passed" : "unrun" },
      ], result.error);
      assert.equal(result.state, formatted ? "passed" : "failed", result.error);
      assert.deepEqual(readFileSync(path), before, "the format stage must never rewrite Rust");
    }, fixtureEnv, directory);
  });
}

test("full plan prerequisites cover every maintained helper and direct UI entrypoint", () => {
  const files = new Set(requiredFiles(projectRoot));
  for (const path of [...helperTestFiles,
    "scripts/node-test-duration-reporter.mjs",
    "scripts/git-environment.mjs",
    "scripts/test-counts.mjs",
    "scripts/test-durations.mjs",
    "scripts/test-fixture-cleanup.mjs",
    "scripts/test-launcher.mjs",
    "scripts/test-temp-root.mjs",
    "scripts/vitest-resource-preflight.mjs",
    "scripts/test-rust.sh"]) {
    assert(files.has(join(projectRoot, path)), `missing prerequisite ${path}`);
  }
  for (const stage of requiredStages()) {
    if (stage.command === process.execPath && stage.args[0]?.startsWith("node_modules/")) {
      assert(files.has(join(projectRoot, stage.cwd, stage.args[0])));
    }
  }
});

test("a stage's duration report is recorded beside its log and summarized without deciding its state", async (t) => {
  await repository(t, async (root, env) => {
    const registrationFixtureEnv = env;
    writeFileSync(join(root, "fixture.test.mjs"), [
      "import test from 'node:test';",
      "test('fast fixture', () => {});",
      "test('failing fixture', () => { throw new Error('expected failure'); });",
      "",
    ].join("\n"));
    execFileSync("git", ["add", "fixture.test.mjs"], { cwd: root, env });
    // The stage's runner must not inherit this runner's child-protocol marker,
    // or it streams events to a parent that is not listening.
    const { NODE_TEST_CONTEXT: _parentRunner, ...runEnv } = registrationFixtureEnv;
    const runDir = await createRun({
      root,
      stages: [{
        name: "helpers",
        command: process.execPath,
        args: ["--test", "fixture.test.mjs"],
        durationReport: "node-test-events",
      }],
    }, runEnv);
    const result = await executeRun(runDir, runEnv);
    const [entry] = result.stages;
    assert.equal(entry.state, "failed", "the failing fixture still fails the stage");
    assert.ok(entry.command.includes("--test-reporter=spec"));
    assert.ok(entry.command.includes(`--test-reporter-destination=${join(runDir, "helpers-durations.jsonl")}`));
    assert.match(readFileSync(logPath(runDir, entry), "utf8"), /✖ failing fixture/u);
    assert.equal(entry.durations.status, "measured");
    assert.equal(entry.durations.tests, 2);
    assert.equal(entry.durations.budgetMs, 2000);
    assert.deepEqual(json(join(runDir, "results.json")).stages[0].durations, entry.durations);
    const summary = await summarize(runDir);
    assert.match(summary, /^helpers: failed exit=1/mu);
    assert.match(summary, /^durations: a test's time is its runner's figure, which includes its own per-test hooks/mu);
    assert.match(summary, /^helpers: \d+ of 2 tests >= 2000 ms/mu);
  });
});

test("a passing stage stays passed whatever its duration artifact holds", async (t) => {
  await repository(t, async (root, env) => {
    const registrationFixtureEnv = env;
    // A stage script that receives the report arguments and writes whatever
    // the case asks into the artifact path it is given, then exits 0.
    writeFileSync(join(root, "stage.mjs"), [
      "import { writeFileSync } from 'node:fs';",
      "const target = process.argv.find((arg) => arg.startsWith('--outputFile.json='));",
      "if (process.env.STAGE_ARTIFACT && target) {",
      "  writeFileSync(target.slice('--outputFile.json='.length), process.env.STAGE_ARTIFACT);",
      "}",
      "",
    ].join("\n"));
    execFileSync("git", ["add", "stage.mjs"], { cwd: root, env });
    for (const [label, artifact, status] of [
      ["no artifact", "", "missing"],
      ["malformed artifact", "{not json", "unreadable"],
      ["wrong shape", JSON.stringify({ results: [] }), "unreadable"],
    ]) {
      const runEnv = { ...registrationFixtureEnv, STAGE_ARTIFACT: artifact };
      const runDir = await createRun({
        root,
        stages: [{ name: "ui", command: process.execPath, args: ["stage.mjs"], durationReport: "vitest-json" }],
      }, runEnv);
      const result = await executeRun(runDir, runEnv);
      assert.equal(result.state, "passed", label);
      assert.equal(result.exitCode, 0, label);
      assert.equal(result.stages[0].state, "passed", label);
      assert.equal(result.stages[0].durations.status, status, label);
      assert.match(await summarize(runDir), /^PASS /u, label);
    }
  });
});

test("the full gate accounts every UI project, and a category runs one under the same configuration", () => {
  const vitest = requiredStages().find(({ name }) => name === "vitest");
  assert.equal(vitest.uiProjects, "all");
  assert.equal(vitest.durationReport, "vitest-json");
  const heavy = { name: "heavy", groupOrder: 3 };
  const category = categoryStage(heavy);
  assert.equal(category.name, "ui-heavy");
  assert.equal(category.cwd, vitest.cwd);
  assert.equal(category.command, vitest.command);
  // Only the project selector differs: the same vite.config.ts applies.
  assert.deepEqual(category.args, [...vitest.args, "--project", "heavy"]);
  assert.deepEqual(category.uiProjects, ["heavy"]);
  assert.equal(category.durationReport, "vitest-json");
  for (const path of ["scripts/test-categories-plan.mjs", "ui/test-categories.ts", "ui/node_modules/vitest/vitest.mjs"]) {
    assert.ok(categoryRequiredFiles(projectRoot).includes(join(projectRoot, path)), path);
  }
  assert.ok(requiredFiles(projectRoot).includes(join(projectRoot, "ui", "test-categories.ts")));
});

// A repository with a two-project UI manifest and a stage that writes a
// Vitest JSON report naming whichever files STAGE_FILES lists.
async function uiProjectRepository(t, callback) {
  await repository(t, async (root, env) => {
    mkdirSync(join(root, "ui", "src"), { recursive: true });
    writeFileSync(join(root, "ui", "test-categories.ts"), [
      "export type CategoryProject = { readonly name: string; readonly include: readonly string[]; readonly exclude: readonly string[]; readonly groupOrder: number };",
      "export const CATEGORY_PROJECTS: readonly CategoryProject[] = [",
      "  { name: \"unit\", include: [\"src/a.test.ts\"], exclude: [], groupOrder: 1 },",
      "  { name: \"heavy\", include: [\"src/c.test.tsx\"], exclude: [], groupOrder: 2 },",
      "];",
      "export function projectSelects(project: CategoryProject, file: string): boolean {",
      "  return project.include.includes(file) && !project.exclude.includes(file);",
      "}",
      "",
    ].join("\n"));
    writeFileSync(join(root, "ui", "src", "a.test.ts"), "");
    writeFileSync(join(root, "ui", "src", "c.test.tsx"), "");
    writeFileSync(join(root, "ui", "stage.mjs"), [
      "import { writeFileSync } from 'node:fs';",
      "import { resolve } from 'node:path';",
      "const target = process.argv.find((arg) => arg.startsWith('--outputFile.json='));",
      "const files = (process.env.STAGE_FILES ?? '').split(',').filter(Boolean);",
      "if (target && process.env.STAGE_NO_REPORT !== '1') {",
      "  let clock = 1000;",
      "  writeFileSync(target.slice('--outputFile.json='.length), JSON.stringify({ testResults: files.map((file) => {",
      "    const startTime = clock; clock += 10;",
      "    return { name: resolve(file).replaceAll(String.fromCharCode(92), '/'), status: 'passed', startTime,",
      "      endTime: startTime + 10, assertionResults: [{ fullName: file, status: 'passed' }] };",
      "  }) }));",
      "}",
      "",
    ].join("\n"));
    execFileSync("git", ["add", "ui"], { cwd: root, env });
    await callback(root, env);
  });
}

const uiStage = (overrides = {}) => ({
  name: "vitest",
  command: process.execPath,
  args: ["stage.mjs"],
  cwd: "ui",
  durationReport: "vitest-json",
  uiProjects: "all",
  ...overrides,
});

test("a Vitest stage that exits 0 still fails when a UI project did not run or cannot be accounted", async (t) => {
  await uiProjectRepository(t, async (root, registrationFixtureEnv) => {
    for (const [label, env, status, accounting, row] of [
      ["every project ran", { STAGE_FILES: "src/a.test.ts,src/c.test.tsx" }, "passed", "complete", "ui-heavy [serialized lane]: passed: 1/1 files"],
      ["the heavy project ran nothing", { STAGE_FILES: "src/a.test.ts" }, "failed", "incomplete", "ui-heavy [serialized lane]: empty"],
      ["no report was written", { STAGE_NO_REPORT: "1" }, "failed", "unknown", "ui-heavy [serialized lane]: unknown"],
    ]) {
      const runEnv = { ...registrationFixtureEnv, ...env };
      const runDir = await createRun({ root, stages: [uiStage()] }, runEnv);
      const result = await executeRun(runDir, runEnv);
      const [entry] = result.stages;
      assert.equal(entry.code, 0, `${label}: the runner itself exited 0`);
      assert.equal(entry.state, status, label);
      assert.equal(result.state, status, label);
      assert.equal(result.exitCode, status === "passed" ? 0 : 1, label);
      assert.equal(entry.accounting.status, accounting, label);
      assert.deepEqual(entry.accounting.projects.map((child) => [child.kind, child.category]), [
        ["test", "ui-unit"],
        ["test", "ui-heavy"],
      ], label);
      assert.deepEqual(json(join(runDir, "results.json")).stages[0].accounting, entry.accounting, label);
      const summary = await summarize(runDir);
      assert.match(summary, status === "passed" ? /^PASS /u : /^FAIL /u, label);
      assert.match(summary, new RegExp(`^vitest projects: ${accounting}`, "mu"), label);
      assert.ok(summary.includes(`  ${row}`), `${label}: ${summary}`);
      if (status === "failed") assert.match(entry.error, /UI project accounting/u, label);
    }
  });
});

test("a category run is a partial check in its request, results and summary", async (t) => {
  await uiProjectRepository(t, async (root, registrationFixtureEnv) => {
    const runEnv = { ...registrationFixtureEnv, STAGE_FILES: "src/c.test.tsx" };
    const scope = { kind: "category", category: "ui-heavy", project: "heavy", label: "partial check, not the full gate" };
    const runDir = await createRun({
      root,
      stages: [uiStage({ name: "ui-heavy", uiProjects: ["heavy"] })],
      scope,
    }, runEnv);
    const request = json(join(runDir, "request.json"));
    assert.equal(request.full, false, "a category is never the full gate");
    assert.deepEqual(request.scope, scope);
    const result = await executeRun(runDir, runEnv);
    assert.equal(result.state, "passed");
    assert.deepEqual(result.scope, scope);
    assert.deepEqual(result.stages[0].accounting.projects.map((child) => child.category), ["ui-heavy"]);
    const summary = await summarize(runDir);
    assert.match(summary, /^scope: category ui-heavy \(Vitest project heavy\): partial check, not the full gate$/mu);
    assert.ok(summary.indexOf("scope:") < summary.indexOf("ui-heavy projects:"), "the scope comes first");
  });
});

test("live refuses the retired executable checksum option", () => {
  assert.throws(() => execFileSync(process.execPath, [launcherScript, "live", "--engram-sha256", "old"], {
    env: fixtureEnv, encoding: "utf8", stdio: "pipe",
  }), error => error.status === 1 && error.stderr.includes("--engram-sha256 was removed"));
});

test("the category command refuses a missing or unknown name before any run exists", () => {
  for (const [args, message] of [
    [["category"], /category requires a NAME/u],
    [["category", "ui-bogus"], /unknown category: ui-bogus; known categories: ui-unit, ui-component, ui-heavy, ui-app/u],
    [["category", "--detach"], /category requires a NAME/u],
    [["category", "ui-heavy", "--", "echo"], /category takes only NAME, --notify and --detach/u],
  ]) {
    let failure;
    try {
      execFileSync(process.execPath, [launcherScript, ...args], { env: fixtureEnv, encoding: "utf8", stdio: "pipe" });
    } catch (error) {
      failure = error;
    }
    assert.ok(failure, `${args.join(" ")} must fail`);
    assert.match(`${failure.stdout}${failure.stderr}`, message, args.join(" "));
    assert.doesNotMatch(`${failure.stdout}${failure.stderr}`, /^(?:RUN|STARTED) /mu, `${args.join(" ")}: no run`);
  }
});

test("a request naming an unknown duration report kind is rejected before any stage runs", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const runDir = await createRun({
      root,
      stages: [{ ...stage("guess", "process.exit(0)"), durationReport: "guess" }],
    }, registrationFixtureEnv);
    const result = await executeRun(runDir, registrationFixtureEnv);
    assert.equal(result.state, "failed");
    assert.match(result.error, /invalid stage/u);
    assert.deepEqual(result.stages.map(({ state }) => state), ["unrun"]);
  });
});

test("configured shell preflight executes a portable command instead of requesting --version", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const shell = requiredStages(process.platform, registrationFixtureEnv)
      .find(({ name }) => name === "rust-tests").command;
    const runDir = await createRun({
      root,
      stages: [{ name: "rust-tests", command: shell, args: ["-c", "exit 0"] }],
      needsCargo: true,
    }, registrationFixtureEnv);
    const result = await executeRun(runDir, registrationFixtureEnv);
    assert.equal(result.state, "passed");
    assert.deepEqual(result.preflight.map(({ name }) => name), ["cargo", "test-shell"]);
    assert.deepEqual(result.preflight[1].command.slice(1), ["-c", "exit 0"]);
    assert.equal(result.preflight[1].code, 0);
  });
});

test("explicit Cargo and Rust toolchain selections are preserved and recorded", async (t) => {
  await repository(t, async (root, gitEnv) => {
    const env = {
      ...gitEnv,
      TERMAL_TEST_CARGO: process.execPath,
      RUSTUP_TOOLCHAIN: "nightly-fixture",
    };
    const assertion = [
      "const assert = require('node:assert/strict');",
      `assert.equal(process.env.TERMAL_TEST_CARGO, ${JSON.stringify(process.execPath.replaceAll("\\", "/"))});`,
      "assert.equal(process.env.RUSTUP_TOOLCHAIN, 'nightly-fixture');",
    ].join("");
    const runDir = await createRun({
      root,
      stages: ["fmt", "cargo-check"].map((name) => ({ name, command: "cargo", args: ["-e", assertion] })),
      needsCargo: true,
    }, env);
    const result = await executeRun(runDir, env);
    assert.equal(result.state, "passed");
    assert.deepEqual(result.cargo, {
      path: process.execPath,
      source: "TERMAL_TEST_CARGO",
    });
    assert.equal(result.stages[0].command[0], process.execPath);
    assert.equal(result.stages[1].command[0], process.execPath);
  });
});

test("a fresh worktree gets its ignored Cargo build directory before any stage", async (t) => {
  await repository(t, async (root, gitEnv) => {
    const env = { ...gitEnv, TERMAL_TEST_CARGO: process.execPath };
    delete env.CARGO_TARGET_DIR;
    delete env.CARGO_BUILD_TARGET_DIR;
    // What the first Cargo stage finds: the tagged directory or none, and
    // never a sibling left for Cargo to make and rename.
    const finds = (tagged) => [
      "const assert = require('node:assert/strict');",
      "const fs = require('node:fs');",
      `assert.equal(fs.existsSync('target/CACHEDIR.TAG'), ${tagged});`,
      "assert.deepEqual(fs.readdirSync('.').filter((name) => /^target.+/u.test(name)), []);",
    ].join("");
    const run = async (tagged, runEnv = env) => {
      const runDir = await createRun({
        root,
        stages: [{ name: "cargo-check", command: "cargo", args: ["-e", finds(tagged)] }],
        needsCargo: true,
      }, runEnv);
      return executeRun(runDir, runEnv);
    };
    // Git does not ignore it here: making it would change the frozen input.
    assert.equal((await run(false)).state, "passed");
    assert.equal(existsSync(join(root, "target")), false);

    writeFileSync(join(root, ".gitignore"), "/target\n");
    execFileSync("git", ["add", ".gitignore"], { cwd: root, env: gitEnv });
    execFileSync("git", ["commit", "--quiet", "--no-gpg-sign", "-m", "ignore target"], {
      cwd: root,
      env: gitEnv,
    });
    // A build directory set elsewhere is Cargo's to make.
    const elsewhere = { ...env, CARGO_TARGET_DIR: join(root, "elsewhere") };
    assert.equal((await run(false, elsewhere)).state, "passed");
    assert.equal(existsSync(join(root, "target")), false);

    // Ignored, as in a Rust repository: made and tagged before the first
    // stage, and the frozen input still matches before and after.
    const result = await run(true);
    assert.equal(result.state, "passed");
    assert.equal(sourceIdsEqual(result.sourceIdBefore, result.sourceIdAfter), true);
    assert.ok(result.sourceIdBefore.commit);
    assert.match(
      readFileSync(join(root, "target", "CACHEDIR.TAG"), "utf8"),
      /^Signature: 8a477f597d28d172789f06886806bc55\n/u,
    );

    // An existing one is left as it is.
    writeFileSync(join(root, "target", "CACHEDIR.TAG"), "kept\n");
    assert.equal(ensureCargoTargetDirectory(root, env), false);
    assert.equal(readFileSync(join(root, "target", "CACHEDIR.TAG"), "utf8"), "kept\n");
  });
});

test("focused runs neither inject a Rust toolchain nor require ambient Cargo", async (t) => {
  await repository(t, async (root, gitEnv) => {
    const env = { ...gitEnv };
    delete env.RUSTUP_TOOLCHAIN;
    const runDir = await createRun({
      root,
      stages: [stage(
        "toolchain-unset",
        "require('node:assert/strict').equal(process.env.RUSTUP_TOOLCHAIN, undefined)",
      )],
    }, env);
    assert.equal((await executeRun(runDir, env)).state, "passed");

    const missingCargoRun = await createRun({
      root,
      stages: [stage("cargo-check")],
      needsCargo: true,
    }, env);
    const withoutCargo = { ...env };
    for (const key of Object.keys(withoutCargo)) {
      if (key.toLowerCase() === "path") delete withoutCargo[key];
    }
    withoutCargo.PATH = dirname(process.execPath);
    delete withoutCargo.TERMAL_TEST_CARGO;
    const missing = await executeRun(missingCargoRun, withoutCargo);
    assert.equal(missing.state, "failed");
    assert.match(missing.error, /executable not found: cargo/u);
    assert.deepEqual(missing.stages.map(({ state }) => state), ["unrun"]);
  });
});

test("live execution receives explicit Cargo and binary without running live tests", async (t) => {
  await repository(t, async (root, gitEnv) => {
    const env = { ...gitEnv, TERMAL_TEST_CARGO: process.execPath };
    const assertion = [
      "const assert = require('node:assert/strict');",
      `assert.equal(process.env.TERMAL_TEST_CARGO, ${JSON.stringify(process.execPath.replaceAll("\\", "/"))});`,
      `assert.equal(process.env.TERMAL_TEST_LIVE_ENGRAM_BINARY, ${JSON.stringify(process.execPath)});`,
      "assert.equal(process.env.TERMAL_TEST_LIVE_ENGRAM_SHA256, undefined);",
    ].join("");
    const runDir = await createRun({
      root,
      stages: [{ name: "engram-live", command: process.execPath, args: ["-e", assertion] }],
      needsCargo: true,
      liveEngram: { path: process.execPath },
    }, env);
    const result = await executeRun(runDir, env);
    assert.equal(result.state, "passed");
    assert.deepEqual(result.liveEngram, { path: process.execPath });
    assert.equal(result.stages[0].command[0], process.execPath);
  });
});

// The suite's tests sit in nested modules; the witness is named by its full
// path, exactly as `cargo test -- --list` prints it.
const liveWitness = "tests::engram_host_adapter::root_recovery_live::named_root_completion_live::" +
  "recovered_claim_check_in_a_newly_named_root_completes_without_an_edit";
const liveSibling = "tests::engram_host_adapter::root_recovery_live::live_root_real_policy_refusal_never_begins_or_delivers";
const libtestOutput = (ran, filteredOut = 12) => [
  `running ${ran.length} test${ran.length === 1 ? "" : "s"}`,
  ...ran.map((name) => `test ${name} ... ok`),
  "",
  `test result: ok. ${ran.length} passed; 0 failed; 0 ignored; 0 measured; ${filteredOut} filtered out; finished in 0.10s`,
].join("\n");
const liveRun = (names, ran) => ({
  name: "engram-live",
  command: process.execPath,
  args: ["-e", `process.stdout.write(${JSON.stringify(libtestOutput(ran))})`],
  liveTests: names,
});

test("whole-suite and named live retain passing diagnostics and exact test selection", () => {
  for (const platform of ["linux", "win32"]) {
    const env = { ...process.env, ProgramFiles: "C:\\Program Files" };
    const whole = liveStage(platform, env);
    const named = liveStage(platform, env, [liveWitness, liveSibling]);
    const wholeArgs = ["--bin", "termal", "root_recovery_live", "--", "--ignored", "--test-threads=1", "--nocapture"];
    const namedArgs = ["--bin", "termal", "--", "--ignored", "--exact", "--test-threads=1", "--nocapture", liveWitness, liveSibling];
    assert.equal(whole.name, "engram-live");
    assert.equal(named.name, "engram-live");
    assert.equal(named.command, whole.command);
    assert.equal("liveTests" in whole, false);
    assert.deepEqual(named.liveTests, [liveWitness, liveSibling]);
    if (platform === "win32") {
      assert.deepEqual(whole.args, ["-c", 'exec scripts/test-rust.sh "$@"', "termal-live", ...wholeArgs]);
      assert.deepEqual(named.args, ["-c", 'exec scripts/test-rust.sh "$@"', "termal-live", ...namedArgs]);
    } else {
      assert.deepEqual(whole.args, ["scripts/test-rust.sh", ...wholeArgs]);
      assert.deepEqual(named.args, ["scripts/test-rust.sh", ...namedArgs]);
    }
  }
});

test("live stage delivers every long filter through its real shell and native process", async (t) => {
  const root = mkdtempSync(join(testTempDirectory(), "launcher-live-argv-"));
  removeFixtureOnPass(t, root);
  mkdirSync(join(root, "scripts"));
  const node = process.execPath.replaceAll("\\", "/").replaceAll("'", "'\\''");
  writeFileSync(join(root, "scripts", "test-rust.sh"),
    `#!/bin/sh\nexec '${node}' ./argv.mjs "$@"\n`);
  writeFileSync(join(root, "argv.mjs"), "console.log(JSON.stringify(process.argv.slice(2)));\n");
  const names = Array.from({ length: 50 }, (_, index) =>
    `tests::root_recovery_live::${"long_filter_component_".repeat(8)}case_${index}`);
  assert.ok(names.join(" ").length > 9000);
  const stage = liveStage(process.platform, process.env, names);
  const log = join(root, "argv.log");
  const outcome = await runCommand(stage.command, stage.args, { cwd: root, env: process.env, log });
  assert.equal(outcome.code, 0, readFileSync(log, "utf8"));
  assert.deepEqual(JSON.parse(readFileSync(log, "utf8")),
    ["--bin", "termal", "--", "--ignored", "--exact", "--test-threads=1", "--nocapture", ...names]);
});

test("live test names are full paths inside the suite, each named once", () => {
  assert.deepEqual(liveTestNames([]), []);
  assert.deepEqual(liveTestNames([liveWitness, liveSibling]), [liveWitness, liveSibling]);
  for (const [name, reason] of [
    ["recovered_claim_check_in_a_newly_named_root_completes_without_an_edit", /full libtest path/u],
    ["tests::engram_root_recovery_live", /outside the root_recovery_live suite/u],
    ["tests::engram_host_adapter::root_recovery_live", /outside the root_recovery_live suite/u],
    ["tests::engram_host_adapter::turn_checks::a_check", /outside the root_recovery_live suite/u],
    ["Tests::root_recovery_live::a_check", /full libtest path/u],
    ["--list", /full libtest path/u],
    ["tests::root_recovery_live::a;rm", /full libtest path/u],
    ["tests::root_recovery_live::", /full libtest path/u],
  ]) {
    assert.throws(() => liveTestNames([name]), reason, name);
  }
  assert.throws(() => liveTestNames([liveWitness, liveWitness]), /given twice/u);
});

test("a named live test with no result line, or a count that does not cover the names, is missing", () => {
  assert.deepEqual(missingLiveTests([liveWitness], libtestOutput([liveWitness])), []);
  assert.deepEqual(missingLiveTests([liveWitness], `\u001b[0m${libtestOutput([liveWitness])}`), []);
  assert.deepEqual(missingLiveTests([liveWitness], libtestOutput([])), [liveWitness]);
  assert.deepEqual(missingLiveTests([liveWitness, liveSibling], libtestOutput([liveSibling])), [liveWitness]);
  // A result line without libtest's own count does not prove the run.
  assert.deepEqual(missingLiveTests([liveWitness], `test ${liveWitness} ... ok\n`), [liveWitness]);
  assert.deepEqual(missingLiveTests([liveWitness], ""), [liveWitness]);
});

// A test's own diagnostics, written outside libtest's capture, can split
// `test NAME ... ` from its status, as in the pinned live run that recorded
// `test NAME ... engram> …` and then a standalone `ok`.
const splitResult = (name, status, diagnostics = ["engram> session=session-1 [TermAl] Check credit: not recorded"]) => [
  `test ${name} ... ${diagnostics[0] ?? ""}`.trimEnd(),
  ...diagnostics.slice(1),
  status,
];
const libtestLog = (lines, passed, failed) => [
  `running ${passed + failed} tests`,
  ...lines,
  "",
  `test result: ${failed ? "FAILED" : "ok"}. ${passed} passed; ${failed} failed; 0 ignored; 0 measured; 12 filtered out; finished in 0.10s`,
].join("\n");

test("a named live test's status split from its name by diagnostics still counts once", () => {
  const names = [liveWitness, liveSibling];
  // The status on a line of its own, after one diagnostic or several, passed or failed.
  assert.deepEqual(missingLiveTests(names, libtestLog([
    ...splitResult(liveWitness, "ok"),
    `test ${liveSibling} ... ok`,
  ], 2, 0)), []);
  assert.deepEqual(missingLiveTests(names, libtestLog([
    ...splitResult(liveWitness, "FAILED", ["engram> first", "engram> second", "  indented detail"]),
    ...splitResult(liveSibling, "ok", []),
  ], 1, 1)), []);
  assert.deepEqual(missingLiveTests(names, `\u001b[0m${libtestLog([
    ...splitResult(liveWitness, "\u001b[32mok\u001b[0m"),
    `test ${liveSibling} ... ok`,
  ], 2, 0)}`), []);

  // A started test whose status never comes stays missing: the next test's
  // start, the terminal count, or the end of the log ends the wait.
  assert.deepEqual(missingLiveTests(names, libtestLog([
    `test ${liveWitness} ... engram> no status follows`,
    `test ${liveSibling} ... ok`,
    "ok",
  ], 2, 0)), [liveWitness]);
  assert.deepEqual(missingLiveTests(names, libtestLog([
    `test ${liveSibling} ... ok`,
    `test ${liveWitness} ... engram> no status follows`,
  ], 2, 0)), [liveWitness]);
  // The terminal count ends the wait, so output after it (a wrapper's own
  // `ok`, say) cannot complete a test started before it.
  assert.deepEqual(missingLiveTests(names, `${libtestLog([
    `test ${liveSibling} ... ok`,
    `test ${liveWitness} ... engram> no status follows`,
  ], 2, 0)}\nok\n`), [liveWitness]);
  // A cut log reports the started test, whose status never came.
  assert.deepEqual(missingLiveTests(names, [
    "running 2 tests",
    `test ${liveSibling} ... ok`,
    `test ${liveWitness} ... engram> the log is cut here`,
  ].join("\n")), [liveWitness]);

  // Only a line that is exactly the status pairs: a diagnostic ending in
  // `ok`, a stray `ok` with nothing started, and an ignored test do not.
  assert.deepEqual(missingLiveTests(names, libtestLog([
    `test ${liveWitness} ... engram> looks ok`,
    "engram> still ok",
    `test ${liveSibling} ... ok`,
  ], 2, 0)), [liveWitness]);
  assert.deepEqual(missingLiveTests(names, libtestLog([
    "ok",
    `test ${liveSibling} ... ok`,
  ], 2, 0)), [liveWitness]);
  assert.deepEqual(missingLiveTests(names, libtestLog([
    `test ${liveWitness} ... ignored`,
    "ok",
    `test ${liveSibling} ... ok`,
  ], 2, 0)), [liveWitness]);

  // A split status of an unrelated test does not stand in for a named one.
  const unrelated = "tests::engram_host_adapter::root_recovery_live::an_unrelated_test";
  assert.deepEqual(missingLiveTests(names, libtestLog([
    ...splitResult(unrelated, "ok"),
    `test ${liveSibling} ... ok`,
  ], 2, 0)), [liveWitness]);

  // The counts must still cover exactly the named tests: a duplicate result
  // or a count that disagrees reports every name.
  assert.deepEqual(missingLiveTests(names, libtestLog([
    ...splitResult(liveWitness, "ok"),
    `test ${liveWitness} ... ok`,
    `test ${liveSibling} ... ok`,
  ], 3, 0)), names);
  assert.deepEqual(missingLiveTests(names, libtestLog([
    ...splitResult(liveWitness, "ok"),
    `test ${liveSibling} ... ok`,
  ], 3, 0)), names);
  assert.deepEqual(missingLiveTests(names, [
    ...splitResult(liveWitness, "ok"),
    `test ${liveSibling} ... ok`,
  ].join("\n")), names);
});

test("a filtered live run whose status a diagnostic split passes, and the child exit still decides", async (t) => {
  await repository(t, async (root, env) => {
    const names = [liveWitness, liveSibling];
    const childStage = (output, exitCode) => ({
      name: "engram-live",
      command: process.execPath,
      args: ["-e", `process.stdout.write(${JSON.stringify(output)}); process.exitCode = ${exitCode};`],
      liveTests: names,
    });

    // The shape of the pinned run that read as FAIL although libtest passed
    // and the child exited 0.
    const splitPass = await createRun({
      root,
      stages: [childStage(libtestLog([
        ...splitResult(liveWitness, "ok"),
        `test ${liveSibling} ... ok`,
      ], 2, 0), 0)],
    }, env);
    const passed = await executeRun(splitPass, env);
    assert.equal(passed.state, "passed");
    assert.equal(passed.exitCode, 0);
    assert.equal(passed.stages[0].error ?? null, null);
    assert.deepEqual(passed.stages[0].tests, { runner: "cargo-libtest", passed: 2, failed: 0, ignored: 0 });
    assert.match(await summarize(splitPass), /^PASS /mu);

    // A split FAILED is a result, so nothing is missing; the child's
    // nonzero exit still fails the run.
    const splitFail = await createRun({
      root,
      stages: [childStage(libtestLog([
        ...splitResult(liveWitness, "FAILED"),
        `test ${liveSibling} ... ok`,
      ], 1, 1), 101)],
    }, env);
    const failed = await executeRun(splitFail, env);
    assert.equal(failed.state, "failed");
    assert.equal(failed.exitCode, 101);
    assert.equal(failed.stages[0].code, 101);
    assert.equal(failed.stages[0].error?.includes("named live tests did not run") ?? false, false);
    assert.deepEqual(failed.stages[0].tests, { runner: "cargo-libtest", passed: 1, failed: 1, ignored: 0 });

    // A split start with no status and a child that exits 0 still fails as
    // missing, naming the test.
    const noStatus = await createRun({
      root,
      stages: [childStage(libtestLog([
        `test ${liveWitness} ... engram> no status follows`,
        `test ${liveSibling} ... ok`,
      ], 2, 0), 0)],
    }, env);
    const missing = await executeRun(noStatus, env);
    assert.equal(missing.state, "failed");
    assert.equal(missing.stages[0].code, 0);
    assert.equal(missing.stages[0].error, `named live tests did not run: ${liveWitness}`);
  });
});

test("a filtered live run passes only when every named test ran, and records the names", async (t) => {
  await repository(t, async (root, env) => {
    const names = [liveWitness, liveSibling];
    const allRan = await createRun({ root, stages: [liveRun(names, names)] }, env);
    assert.deepEqual(json(join(allRan, "request.json")).stages[0].liveTests, names);
    assert.deepEqual(json(join(allRan, "results.json")).stages[0].liveTests, names);
    const passed = await executeRun(allRan, env);
    assert.equal(passed.state, "passed");
    assert.equal(passed.exitCode, 0);
    assert.deepEqual(passed.stages[0].liveTests, names);
    assert.deepEqual(passed.stages[0].tests, { runner: "cargo-libtest", passed: 2, failed: 0, ignored: 0 });
    const passedSummary = await summarize(allRan);
    assert.match(passedSummary, /^PASS /mu);
    assert.ok(passedSummary.includes(`live tests: ${liveWitness} ${liveSibling}`), passedSummary);

    const noneRan = await createRun({ root, stages: [liveRun(names, [])] }, env);
    const zero = await executeRun(noneRan, env);
    assert.equal(zero.state, "failed");
    assert.equal(zero.exitCode, 1);
    assert.equal(zero.stages[0].code, 0);
    assert.equal(zero.stages[0].error, `named live tests did not run: ${liveWitness}, ${liveSibling}`);
    const zeroSummary = await summarize(noneRan);
    assert.match(zeroSummary, /^FAIL /mu);
    assert.ok(zeroSummary.includes("engram-live: failed"), zeroSummary);
    assert.ok(zeroSummary.includes(`named live tests did not run: ${liveWitness}`), zeroSummary);

    const oneRan = await createRun({ root, stages: [liveRun(names, [liveSibling])] }, env);
    const short = await executeRun(oneRan, env);
    assert.equal(short.state, "failed");
    assert.equal(short.stages[0].error, `named live tests did not run: ${liveWitness}`);
  });
});

test("a whole-suite live stage is judged by its exit alone, as before", async (t) => {
  await repository(t, async (root, env) => {
    const runDir = await createRun({
      root,
      stages: [{ ...liveRun([], []), liveTests: undefined }],
    }, env);
    assert.equal("liveTests" in json(join(runDir, "results.json")).stages[0], false);
    const result = await executeRun(runDir, env);
    assert.equal(result.state, "passed");
    assert.equal("liveTests" in result.stages[0], false);
    assert.equal("tests" in result.stages[0], false);
    assert.equal((await summarize(runDir)).includes("live tests:"), false);
  });
});

test("stage cwd controls the real child directory and relative file lookup", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const ui = join(root, "ui");
    mkdirSync(ui, { recursive: true });
    writeFileSync(join(ui, "relative-fixture.txt"), "ui-relative\n");
    const source = `
      const assert = require('node:assert/strict');
      const fs = require('node:fs');
      const path = require('node:path');
      // The temp directory may be reached through an alias (macOS /var is a
      // link to /private/var), and the child sees the resolved spelling.
      assert.equal(fs.realpathSync.native(process.cwd()), fs.realpathSync.native(${JSON.stringify(ui)}));
      assert.equal(fs.readFileSync('relative-fixture.txt', 'utf8'), 'ui-relative\\n');
      assert.equal(path.basename(process.cwd()), 'ui');
    `;
    const runDir = await createRun({
      root,
      stages: [{ ...stage("ui-cwd", source), cwd: "ui" }],
    }, registrationFixtureEnv);
    const result = await executeRun(runDir, registrationFixtureEnv);
    assert.equal(result.state, "passed");
    assert.equal(realpathSync.native(result.stages[0].cwd), realpathSync.native(ui));
    assert.equal(result.stages[0].code, 0);
  });
});

test("launcher fixtures and source capture ignore inherited Git config, hooks, and retargeting", async (t) => {
  const hostileRoot = mkdtempSync(join(testTempDirectory(), "launcher-hostile-git-"));
  removeFixtureOnPass(t, hostileRoot);
  const hooks = join(hostileRoot, "hooks");
  mkdirSync(hooks);
  const hook = join(hooks, "pre-commit");
  writeFileSync(hook, "#!/bin/sh\necho invoked > inherited-hook-ran\n");
  chmodSync(hook, 0o755);
  const globalConfig = join(hostileRoot, "gitconfig");
  writeFileSync(globalConfig, `[core]\n\thooksPath = ${hooks.replaceAll("\\", "/")}\n`);
  const hostileGit = {
    GIT_CONFIG_GLOBAL: globalConfig,
    GIT_CONFIG_COUNT: "1",
    GIT_CONFIG_KEY_0: "core.hooksPath",
    GIT_CONFIG_VALUE_0: hooks.replaceAll("\\", "/"),
    GIT_DIR: join(hostileRoot, "retargeted.git"),
    GIT_WORK_TREE: hostileRoot,
    GIT_INDEX_FILE: join(hostileRoot, "retargeted.index"),
  };
  await repository(t, async (root, registrationFixtureEnv) => {
    assert.equal(existsSync(join(root, "inherited-hook-ran")), false);
    const runEnv = { ...registrationFixtureEnv, ...hostileGit };
    const runDir = await createRun({
      root,
      stages: [stage("clean")],
    }, runEnv);
    const result = await executeRun(runDir, runEnv);
    assert.equal(result.state, "passed", result.error);
    assert.equal(existsSync(join(root, "inherited-hook-ran")), false);
    assert.equal(existsSync(hostileGit.GIT_INDEX_FILE), false);
  }, { ...fixtureEnv, ...hostileGit });
});

test("clean pass retains logs and summarizes without passing-test lists", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const runDir = await createRun({
      root,
      stages: [stage("clean", "console.log('ok 1 - passing-marker')")],
    }, registrationFixtureEnv);
    // The fixture root comes from the temp directory, which may be spelled
    // through an alias (a Windows CI runner's 8.3 RUNNER~1, macOS /var for
    // /private/var), while the run directory comes from Git's canonical path:
    // compare canonical spellings.
    assert.match(
      relative(realpathSync.native(join(root, ".git", "review-runs")), realpathSync.native(runDir)),
      /^test-[^\\/]+$/u,
    );
    assert.equal(json(join(runDir, "results.json")).state, "running");
    const result = await executeRun(runDir, registrationFixtureEnv);
    assert.equal(result.state, "passed");
    assert.equal(result.exitCode, 0);
    assert.equal(result.failureInvestigation, undefined);
    assert.match(readFileSync(logPath(runDir, result.stages[0]), "utf8"), /passing-marker/u);
    const summary = await summarize(runDir);
    assert.match(summary, /PASS/u);
    assert.doesNotMatch(summary, /INVESTIGATION REQUIRED/u);
    assert.doesNotMatch(summary, /passing-marker/u);
    assert.ok(Buffer.byteLength(summary) < 12_288);
  });
});

test("nonzero exit is preserved and later stages remain unrun", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const marker = join(root, ".git", "should-not-run");
    const runDir = await createRun({ root, stages: [
      stage("failure", "console.error('error: deliberate fixture failure'); process.exit(23)"),
      stage("later", `require('node:fs').writeFileSync(${JSON.stringify(marker)}, 'ran')`),
    ] }, registrationFixtureEnv);
    const result = await executeRun(runDir, registrationFixtureEnv);
    assert.equal(result.state, "failed");
    assert.equal(result.exitCode, 23);
    assert.deepEqual(result.stages.map(({ state }) => state), ["failed", "unrun"]);
    assert.equal(result.failureInvestigation.status, "required");
    assert.equal(result.failureInvestigation.runDir, runDir);
    assert.match(result.failureInvestigation.action, /falsifiable hypotheses/u);
    assert.match(result.failureInvestigation.retryPolicy, /passing retry is not a diagnosis or closure/u);
    assert.equal(existsSync(marker), false);
    const summary = await summarize(runDir);
    assert.match(summary, /INVESTIGATION REQUIRED/u);
    assert.match(summary, /deliberate fixture failure/u);
    assert.ok(summary.indexOf("INVESTIGATION REQUIRED") < summary.indexOf("deliberate fixture failure"));
  });
});

test("warnings survive while passing Rust and TAP lines stay out of diagnostics", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const source = [
      "test success_test ... ok",
      "test result: ok. 1026 passed; 0 failed; 4 ignored",
      "# Subtest: reports an error and warning correctly",
      "ok 1 - reports an error and warning correctly",
      "warning: actual compiler caution",
      "test next_success ... ok",
      "test result: ok. 50 passed; 0 failed; 0 ignored",
    ].join("\n");
    const runDir = await createRun({
      root,
      stages: [stage("report", `console.log(${JSON.stringify(source)})`)],
    }, registrationFixtureEnv);
    const result = await executeRun(runDir, registrationFixtureEnv);
    assert.equal(result.state, "passed");
    assert.equal(result.stages[0].diagnostics.text, "warning: actual compiler caution\n");
    assert.doesNotMatch(await summarize(runDir), /1026 passed|50 passed|success_test|next_success|Subtest/u);
  });
});

test("passing Vitest rows cannot consume diagnostics before a genuine later failure", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const passing = Array.from({ length: 100 }, (_, index) =>
      ` \u001b[32m${index % 2 ? "✔" : "✓"}\u001b[39m fixture.test.ts > handles error and warning passing-marker-${index} 2ms`);
    const failure = [
      " FAIL fixture.test.ts > real failure",
      "Error: actual failure marker",
      "  at fixture.test.ts:5:7",
    ];
    const source = [...passing, ...failure, " ✓ fixture.test.ts > another passing-marker 1ms"].join("\n");
    const runDir = await createRun({ root, stages: [stage(
      "vitest-report",
      `console.log(${JSON.stringify(source)}); process.exitCode = 19`,
    )] }, registrationFixtureEnv);
    const result = await executeRun(runDir, registrationFixtureEnv);
    assert.equal(result.exitCode, 19);
    assert.equal(result.stages[0].diagnostics.text, `${failure.join("\n")}\n`);
    assert.equal(result.stages[0].diagnostics.truncated, false);
    assert.doesNotMatch(await summarize(runDir), /passing-marker/u);
    assert.match(readFileSync(result.stages[0].log, "utf8"), /passing-marker-99/u);
  });
});

test("passing rows do not erase bounded context from an active failure", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const failure = [
      "thread 'interleaved' panicked at fixture.rs:7:9:",
      "assertion `left == right` failed",
      "  left: 1",
      " right: 2",
    ];
    const passing = "test unrelated_success ... ok";
    const source = [failure[0], passing, ...failure.slice(1)].join("\n");
    const runDir = await createRun({ root, stages: [stage(
      "interleaved-failure",
      `console.log(${JSON.stringify(source)}); process.exitCode = 13`,
    )] }, registrationFixtureEnv);
    const result = await executeRun(runDir, registrationFixtureEnv);
    assert.equal(result.exitCode, 13);
    assert.equal(result.stages[0].diagnostics.text, `${failure.join("\n")}\n`);
    assert.doesNotMatch(await summarize(runDir), /unrelated_success/u);
    assert.match(readFileSync(result.stages[0].log, "utf8"), /unrelated_success/u);
  });
});

test("passing rows stay out of failure fallback tails and full logs remain intact", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const passing = Array.from({ length: 100 }, (_, index) =>
      ` ✓ fixture.test.ts > error warning passing-marker-${index} ${"x".repeat(40)}`);
    const source = [...passing, "plain unexplained failure marker"].join("\n");
    const runDir = await createRun({ root, stages: [stage(
      "fallback-report",
      `console.log(${JSON.stringify(source)}); process.exitCode = 7`,
    )] }, registrationFixtureEnv);
    const result = await executeRun(runDir, registrationFixtureEnv);
    const entry = result.stages[0];
    assert.equal(result.exitCode, 7);
    assert.equal(entry.diagnostics.text, "plain unexplained failure marker\n");
    assert.equal(entry.diagnostics.fallback, "no recognized diagnostic; bounded failure tail");
    assert.equal(entry.diagnostics.truncated, true);
    assert.doesNotMatch(await summarize(runDir), /passing-marker/u);
    assert.match(readFileSync(entry.log, "utf8"), /passing-marker-99/u);
  });
});

test("Node warning headers remain visible without passing names", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const warnings = [
      `(node:${process.pid}) [DEP0040] DeprecationWarning: fixture deprecation`,
      `(node:${process.pid}) ExperimentalWarning: fixture experiment`,
      `# (node:${process.pid}) [CUSTOM] MaxListenersExceededWarning: fixture listeners`,
    ];
    const output = [...warnings, "ok 1 - ExperimentalWarning passing name", " ✓ DeprecationWarning passing name"].join("\n");
    const runDir = await createRun({
      root,
      stages: [stage("node-warnings", `console.error(${JSON.stringify(output)})`)],
    }, registrationFixtureEnv);
    const result = await executeRun(runDir, registrationFixtureEnv);
    assert.equal(result.exitCode, 0);
    assert.equal(result.stages[0].diagnostics.text, `${warnings.join("\n")}\n`);
    assert.doesNotMatch(await summarize(runDir), /passing name/u);
  });
});

test("failure diagnostics take priority over earlier warning-heavy stages", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const warnings = "warning: earlier caution " + "w".repeat(3000);
    const runDir = await createRun({ root, stages: [
      ...[1, 2, 3].map((index) => stage(`noisy-${index}`, `console.error(${JSON.stringify(warnings)})`)),
      stage("broken", "console.error('error: essential failure detail'); process.exitCode = 17"),
    ] }, registrationFixtureEnv);
    const result = await executeRun(runDir, registrationFixtureEnv);
    assert.equal(result.exitCode, 17);
    assert.deepEqual(result.stages.map(({ state }) => state), ["passed", "passed", "passed", "failed"]);
    const summary = await summarize(runDir);
    assert.match(summary, /error: essential failure detail/u);
    assert.ok(summary.indexOf("essential failure detail") < summary.indexOf("earlier caution"));
    assert.match(summary, /summary diagnostics truncated/u);
    assert.ok(Buffer.byteLength(summary) < 12_288);
  });
});

test("long logical-line fragments cannot become diagnostic headers", async (t) => {
  await repository(t, async (root) => {
    const log = join(root, ".git", "long-line.log");
    for (const ending of ["error: false fragment", "ok 2 - false fragment"]) {
      const output = `ok 1 - ${"x".repeat(30_000)}${ending}\nerror: actual next line\n  genuine context\n`;
      writeFileSync(log, output);
      assert.deepEqual(await diagnostics(log, false), {
        text: "error: actual next line\n  genuine context\n",
        truncated: true,
      });
      assert.equal(readFileSync(log, "utf8"), output);
    }
  });
});

test("missing commands and prerequisite files fail before every stage", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    for (const request of [
      { stages: [stage("would-pass"), { name: "missing", command: join(root, "missing-executable"), args: [] }] },
      { stages: [stage("would-pass")], prerequisiteFiles: [join(root, "missing-file")] },
    ]) {
      const runDir = await createRun({ root, ...request }, registrationFixtureEnv);
      const result = await executeRun(runDir, registrationFixtureEnv);
      assert.equal(result.state, "failed");
      assert.deepEqual(result.stages.map(({ state }) => state), request.stages.map(() => "unrun"));
    }
  });
});

test("runtime spawn exceptions persist terminal failure", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const runDir = await createRun({ root, stages: [
      { name: "invalid-argument", command: process.execPath, args: ["\0"] },
      stage("later"),
    ] }, registrationFixtureEnv);
    const result = await executeRun(runDir, registrationFixtureEnv);
    assert.equal(result.state, "failed");
    assert.ok(result.error);
    assert.deepEqual(result.stages.map(({ state }) => state), ["failed", "unrun"]);
    assert.equal(json(join(runDir, "results.json")).state, "failed");
  });
});

test("large diagnostic output is bounded while the complete log survives", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const runDir = await createRun({ root, stages: [stage(
      "large",
      "require('node:fs').writeSync(2, 'error: ' + 'x'.repeat(2 * 1024 * 1024) + '\\nTAIL-MARKER\\n'); process.exitCode = 4",
    )] }, registrationFixtureEnv);
    const result = await executeRun(runDir, registrationFixtureEnv);
    const entry = result.stages[0];
    assert.equal(result.exitCode, 4);
    assert.equal(entry.diagnostics.truncated, true);
    assert.ok(Buffer.byteLength(entry.diagnostics.text) < 12_288);
    assert.ok(statSync(logPath(runDir, entry)).size > 2 * 1024 * 1024);
    assert.match(readFileSync(logPath(runDir, entry), "utf8"), /TAIL-MARKER/u);
    assert.ok(Buffer.byteLength(await summarize(runDir)) < 12_288);
  });
});

test("source drift before and during execution cannot pass", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const before = await createRun({ root, stages: [stage("unused")] }, registrationFixtureEnv);
    writeFileSync(join(root, "tracked.txt"), "changed before execution\n");
    const refused = await executeRun(before, registrationFixtureEnv);
    assert.equal(refused.stages[0].state, "unrun");
    assert.match(refused.error, /source_id changed before execution/u);
    assert.match(refused.error, /Git delta differs/u);
    assert.equal(json(join(before, "request.json")).sourceId.git_delta.dirty, false);
    assert.equal(refused.sourceIdBefore.git_delta.dirty, true);
    assert.equal(refused.sourceIdAfter, null);
    assert.match(refused.error, /sourceIdBefore\/sourceIdAfter/u);
    assert.match(
      await summarize(before),
      /^input: mismatch; source_id; boundary comparison only, not host check credit$/mu,
    );

    const incomparableRun = join(root, ".git", "review-runs", "test-opening-incomparable");
    mkdirSync(incomparableRun, { recursive: true });
    const legacySourceId = {
      commit: refused.sourceIdBefore.commit,
      tree: refused.sourceIdBefore.tree,
      submodules: [],
      changes: [],
    };
    writeFileSync(join(incomparableRun, "request.json"), JSON.stringify({
      ...json(join(before, "request.json")),
      runId: "test-opening-incomparable",
      sourceId: legacySourceId,
    }));
    writeFileSync(join(incomparableRun, "results.json"), JSON.stringify({
      ...refused,
      runId: "test-opening-incomparable",
      sourceIdAfter: null,
    }));
    assert.match(
      await summarize(incomparableRun),
      /^input: incomparable; source_id; boundary comparison only, not host check credit$/mu,
    );

    writeFileSync(join(root, "tracked.txt"), "baseline\n");
    const during = await createRun({ root, stages: [stage(
      "changes-source",
      "require('node:fs').writeFileSync('tracked.txt', 'changed during execution\\n')",
    )] }, registrationFixtureEnv);
    const result = await executeRun(during, registrationFixtureEnv);
    assert.equal(result.state, "failed");
    assert.match(result.error, /source_id changed during execution/u);
    assert.match(result.error, /Git delta differs/u);
    assert.equal(result.stages[0].state, "passed");
    assert.equal(result.sourceIdBefore.git_delta.dirty, false);
    assert.equal(result.sourceIdAfter.git_delta.dirty, true);
    assert.match(result.error, /sourceIdBefore\/sourceIdAfter/u);
    assert.match(
      await summarize(during),
      /^input: mismatch; source_id; boundary comparison only, not host check credit$/mu,
    );
  });
});

test("source admission checks the one-copy request and two-copy completion before publishing either", async (t) => {
  await repository(t, async (root, env) => {
    for (const artifact of ["request.json", "results.json"]) {
      const sourceId = { commit: "a".repeat(40), tree: "b".repeat(40), submodules: [],
        changes: [{ path: "x", status: "??", origin: null, blob: "c".repeat(40), mode: "100644" }] };
      sourceId.changes[0].path = "x".repeat(artifact === "request.json"
        ? RUN_RECORD_JSON_BYTES - Buffer.byteLength(JSON.stringify(sourceId)) - 50 : 600_000);
      assert.equal(sourceIdsEqual(sourceId, sourceId), true, "the complete owner value itself is supported");
      const runDir = await createRun({ root, input: "plain", stages: [stage("must-not-run")],
        commitInputStatus: () => ({ root, commit: sourceId.commit, tree: sourceId.tree,
          sourceId, status: "not_clean", entries: [{ path: sourceId.changes[0].path, status: "??" }] }),
      }, env);
      const result = json(join(runDir, "results.json"));
      assert.equal(result.state, "failed");
      assert.equal(result.sourceInputReason, "input-unverified");
      assert.match(result.sourceUnavailableReason, new RegExp(`${artifact.replace(".", "\\.")}: output_limit`, "u"));
      assert.equal(result.sourceIdAfter, null);
      assert.equal(json(join(runDir, "request.json")).sourceId, undefined);
      assert.equal(existsSync(join(runDir, "input.json")), false);
      assert.deepEqual(result.stages.map(({ state }) => state), ["unrun"]);
      assert.ok(statSync(join(runDir, "request.json")).size <= RUN_RECORD_JSON_BYTES);
      assert.ok(statSync(join(runDir, "results.json")).size <= RUN_RECORD_JSON_BYTES);
    }
  });
});

test("command expansion refuses before spawn and retains earlier completed stages", async (t) => {
  await repository(t, async (root, env) => {
    const marker = join(root, ".git", "must-not-spawn");
    const longCommand = `require('node:fs').writeFileSync(${JSON.stringify(marker)}, 'spawned');/*${"x".repeat(1_020_000)}*/`;
    const runDir = await createRun({ root, input: "commit", stages: [
      stage("earlier", "console.log('earlier completed')"), stage("oversized", longCommand),
    ] }, env);
    assert.equal(json(join(runDir, "results.json")).state, "running", "the one-copy request is admitted");
    const result = await executeRun(runDir, env);
    assert.equal(result.state, "failed");
    assert.equal(result.sourceInputReason, "input-unverified");
    assert.deepEqual(result.stages.map(({ state }) => state), ["passed", "unrun"]);
    assert.equal(result.stages[0].code, 0);
    assert.equal(result.stages[1].started, undefined);
    assert.equal(result.input.eligible, false);
    assert.match(result.input.unavailableReason, /output_limit/u);
    assert.equal(result.input.after, undefined);
    assert.equal(result.input.outcome, undefined);
    assert.equal(existsSync(marker), false);
    const persisted = json(join(runDir, "results.json"));
    assert.equal(persisted.state, "failed");
    assert.deepEqual(persisted.stages, result.stages);
    assert.ok(statSync(join(runDir, "results.json")).size <= RUN_RECORD_JSON_BYTES);
  });
});

test("accumulated warning facts remain durable when the next bounded outcome cannot fit", async (t) => {
  await repository(t, async (root, env) => {
    const marker = join(root, ".git", "completed-warning-stages");
    const stages = Array.from({ length: 20 }, (_, index) => stage(`warning-${index}`,
      `require('node:fs').appendFileSync(${JSON.stringify(marker)}, '${index}\\n');console.error('warning: '+'x'.repeat(2400))`));
    const runDir = await createRun({ root, input: "plain", stages,
      scope: { kind: "fixture", padding: "x".repeat(970_000) } }, env);
    const result = await executeRun(runDir, env);
    const completed = result.stages.filter(({ state }) => state === "passed");
    assert.ok(completed.length > 0 && completed.length < stages.length);
    assert.ok(result.stages.every(({ state }) => state === "passed" || state === "unrun"));
    assert.equal(readFileSync(marker, "utf8").trim().split("\n").length, completed.length);
    for (const entry of completed) {
      assert.equal(entry.code, 0);
      assert.ok(entry.ended);
      assert.equal(entry.diagnostics.text.length, 2400);
      assert.match(readFileSync(entry.log, "utf8"), /warning:/u);
    }
    assert.equal(result.state, "failed");
    assert.equal(result.sourceInputReason, "input-unverified");
    const persisted = json(join(runDir, "results.json"));
    assert.equal(persisted.state, "failed");
    assert.ok(persisted.ended);
    assert.deepEqual(persisted.stages, result.stages);
    assert.ok(statSync(join(runDir, "results.json")).size <= RUN_RECORD_JSON_BYTES);
  });
});

test("an oversized optional duration summary keeps the complete raw artifact and passing stage facts", async (t) => {
  await repository(t, async (root, env) => {
    writeFileSync(join(root, "large-duration.mjs"), [
      "import { writeFileSync } from 'node:fs';",
      "const target=process.argv.find(x=>x.startsWith('--outputFile.json='));",
      "const testResults=Array.from({length:200},(_,i)=>({name:process.cwd()+'/'+i+'界'.repeat(295),",
      "startTime:0,endTime:20000,assertionResults:[{fullName:'界'.repeat(300),status:'passed',duration:3000}]}));",
      "writeFileSync(target.slice('--outputFile.json='.length),JSON.stringify({testResults}));",
      "console.log('all duration fixture tests passed');",
    ].join("\n"));
    const runDir = await createRun({ root, input: "plain",
      scope: { kind: "fixture", padding: "x".repeat(600_000) },
      stages: [{ name: "duration", command: process.execPath, args: ["large-duration.mjs"],
        durationReport: "vitest-json" }] }, env);
    const result = await executeRun(runDir, env);
    const entry = result.stages[0];
    assert.equal(result.state, "passed");
    assert.equal(result.exitCode, 0);
    assert.equal(entry.state, "passed");
    assert.equal(entry.code, 0);
    assert.ok(entry.started && entry.ended);
    assert.equal(entry.durations.status, "unavailable");
    assert.match(entry.durations.reason, /results.json: output_limit/u);
    assert.equal(entry.durations.kind, "vitest-json");
    assert.equal(entry.durations.overBudget, undefined);
    assert.equal(json(entry.durations.artifact).testResults.length, 200);
    assert.equal(sourceIdsEqual(result.sourceIdBefore, result.sourceIdAfter), true);
    assert.ok(statSync(join(runDir, "results.json")).size <= RUN_RECORD_JSON_BYTES);
  });
});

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
    const runDir = await createRun({
      root,
      stages: [stage("break-results", [
        "const fs = require('node:fs');",
        "const path = require('node:path');",
        "const base = path.join('.git', 'review-runs');",
        "const [run] = fs.readdirSync(base);",
        "const results = path.join(base, run, 'results.json');",
        "fs.rmSync(results);",
        "fs.mkdirSync(results);",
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

test("launcher provisions isolated repository-local temp for committed full and focused runs without prior scratch", async (t) => {
  await repository(t, async (root, registrationFixtureEnv) => {
    const gitEnv = isolatedGitEnvironment(registrationFixtureEnv);
    const git = (args, cwd = root) => execFileSync("git", args, {
      cwd, env: gitEnv, encoding: "utf8", windowsHide: true,
    });
    const currentIgnore = readFileSync(join(root, ".gitignore"), "utf8");
    writeFileSync(join(root, ".gitignore"), `${currentIgnore}.tmp\n`);
    git(["add", ".gitignore"]);
    git(["commit", "--quiet", "--no-gpg-sign", "-m", "ignore tmp"]);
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
    git(["worktree", "add", "--quiet", "--detach", linkedCheckout, "HEAD"]);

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
    execFileSync("git", ["add", ".gitignore"], { cwd: root, env: gitEnv });
    execFileSync("git", ["commit", "--quiet", "--no-gpg-sign", "-m", "ignore tmp"], { cwd: root, env: gitEnv });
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
    execFileSync("git", ["add", ".gitignore"], { cwd: root, env: gitEnv });
    execFileSync("git", ["commit", "--quiet", "--no-gpg-sign", "-m", "ignore tmp"], { cwd: root, env: gitEnv });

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
